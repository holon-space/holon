//! Degraded-state bus for surfacing degradation to frontends (snapshot
//! save/load failures, rehydration errors, dead integrations).
//!
//! Unrelated to the block write path. Frontends subscribe via
//! [`ConditionBus::subscribe`] and render banners; the subscription
//! carries the conditions already in effect plus a stream of later changes, so
//! a frontend that starts after a condition was raised still sees it.
//!
//! Producers emit and ignore lagged receivers — we prefer dropping
//! stale notifications over blocking the save worker.
//!
//! EVERY degradation is a sticky CONDITION: it is raised, stays in effect, and
//! is removed by [`ConditionBus::clear`] at a named all-clear moment.
//! There is no transient-event class, because a transient emit is silently lost
//! whenever it wins the race against the subscriber — and the emitters that
//! race hardest (boot DI, the detached `post_ready` org scan) are exactly the
//! ones whose failures matter most. Each variant of [`ConditionKind`]
//! documents its all-clear; a variant that cannot name one does not belong on
//! this bus.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::Arc;

use holon_api::live_data::LiveData;
use tokio::sync::broadcast;

/// The text a kept copy of a file holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeptCopy {
    /// What the file held when Holon replaced it at the user's exit of a hold.
    HeldText,
    /// The user's save that landed over Holon's text while Holon swapped an
    /// older save back into the file.
    LatestSave,
    /// What was in the file or beside it when Holon ended a write that had
    /// stayed open: a save of the user, or Holon's own text.
    OfAnOpenWrite,
}

/// Why a shared page file is held; it decides the exits the user is offered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeldFor {
    /// Holon holds no Base for the file.
    NoBase,
    /// The file declares blocks of another document.
    ForeignId,
    /// A write of the file was cut or has not ended.
    OpenWrite,
}

/// Whether another process still holds a database file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DatabaseHold {
    Held,
    Released,
}

/// Why a sync stopped before its end. See [`ConditionKind::SyncStopped`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncStop {
    UpdateTooLarge { bytes: u64, limit: u64 },
    NoAnswer { waited: std::time::Duration },
}

/// Why a share is in a degraded state.
#[derive(Clone, Debug, PartialEq)]
pub enum ConditionKind {
    /// Writing `<subject>.loro` failed. The in-memory doc still
    /// holds the edit; the next commit will retry. String carries the
    /// underlying error.
    ///
    /// All-clear: the next successful save of the same share.
    SnapshotSaveFailed(String),
    /// Reading `<subject>.loro` failed at startup. The file has
    /// been renamed to `<path>.corrupt-<ts>` (carried in the string).
    /// The share is **not** registered — peer must re-accept to recover.
    ///
    /// All-clear: sticky until the share is registered again, which only a
    /// re-accept can do. Load runs once per process, so in practice this
    /// condition lives until restart — and it should: the share really is
    /// missing for the whole session.
    SnapshotLoadFailed(String),
    /// Rehydration encountered an error after `load` succeeded — most
    /// commonly an advertiser-start failure on a non-idempotent code
    /// path. String carries the underlying error.
    ///
    /// All-clear: sticky until the share rehydrates successfully. Rehydration
    /// runs once at startup and has no retry loop, so this holds until restart.
    RehydrationFailed(String),
    /// Projecting a shared doc's change into the SQL `block` table failed.
    /// Loro holds the change but SQL (which the UI reads) does not, so the
    /// two diverge until the next successful projection. The projection
    /// watermark is deliberately NOT advanced on failure, so the next
    /// commit retries the same diff. String carries the underlying error.
    ///
    /// All-clear: the next successful projection of the same share.
    SqlProjectionFailed(String),
    /// A shared doc tried to project a block whose id collides with a LIVE
    /// node in the recipient's global tree — i.e. it is trying to shadow a
    /// LOCAL block id (e.g. a malicious sharer naming a node `block:journals`).
    /// The projection is refused so it cannot clobber the recipient's own SQL
    /// row; the watermark is NOT advanced, so an honest later diff still
    /// projects. String carries the colliding block id.
    ///
    /// All-clear: the next successful projection of the same share — that is
    /// the moment an honest diff got through, so the refusal no longer holds.
    ForeignIdCollision(String),
    /// Vault files were REFUSED by their format adapter, so nothing of them is
    /// in the store. The app stays up and the OTHER files keep syncing, but a
    /// refused file is NOT ingested until it is fixed.
    ///
    /// One condition per FORMAT (`org`, `cooklang`, …), never per file: a vault
    /// can refuse thousands of files of one format. `subject` is the format.
    /// The bus keeps the per-file record behind it
    /// ([`ConditionBus::vault_ingest_refused`]), so the count follows every
    /// refusal and repair, and [`ConditionBus::refused_files`] lists each file
    /// with its reason.
    ///
    /// All-clear: the last refused file of that format ingests fully or is
    /// gone ([`ConditionBus::vault_ingest_recovered`]).
    VaultIngestFailed(IngestRefusals),
    /// One vault file holds no content (0 bytes, or whitespace only) while
    /// Holon holds a document for it. The removal of all its blocks is not
    /// applied, so the store shows content the file no longer has. Deleting on
    /// an empty file's word loses content, and writing the document back would
    /// undo the user's own edit, so the file waits for the user. `seen` is the
    /// sha256 of the file content the refusal was made on. `subject` is the
    /// file.
    ///
    /// All-clear: new content in the file, or the success of
    /// [`OpId::AcceptRemoval`](crate::condition_profile::OpId::AcceptRemoval)
    /// or [`OpId::RewriteFromStore`](crate::condition_profile::OpId::RewriteFromStore).
    VaultFileEmptied { seen: String },
    /// An `AcceptRemoval` of an emptied file did not remove the document's
    /// blocks. `cause` says why; when the store changed after the refusal, the
    /// store content went back to the file. `subject` is the file.
    ///
    /// All-clear: the next `AcceptRemoval` of that file that succeeds.
    RemovalNotAccepted { cause: String },
    /// A `RewriteFromStore` did not write the file. `cause` says why.
    /// `subject` is the file.
    ///
    /// All-clear: the next `RewriteFromStore` of that file that succeeds.
    RewriteFromStoreFailed { cause: String },
    /// Holon did not write a share mount file: the OS or its file system
    /// refuses the atomic exchange that keeps a user's save from being written
    /// over, and a write without it could lose that save. Edits stay in the
    /// store and reach peers; the file keeps its bytes. `cause` names the
    /// refusal. `subject` is the file.
    ///
    /// All-clear: the next write of that file by an exchange.
    MountSwapRefused { cause: String },
    /// The user's `command` after a file write failed, or runs for very long.
    /// `cause` says which, and names the exit code and the last line of its
    /// errors. `subject` is the vault folder.
    ///
    /// All-clear: the next run of the command that succeeds.
    PostWriteCommandFailed { command: String, cause: String },
    /// A crash left Holon's write of an ordinary file open, and each block in
    /// `blocks` was changed by that write and edited since. Holon cannot tell
    /// whether its write landed, so the boot read the file's text of those
    /// blocks against what the file held before the write. `subject` is the
    /// file.
    ///
    /// All-clear: none in this process; the user checks the named blocks.
    CrashWriteAmbiguous { blocks: Vec<String> },
    /// Holon did not read in the user's edit of the title line of `subject`,
    /// the file of the container page `block` of a block share: that title is
    /// this device's own and never reaches peers, so Holon wrote it back. The
    /// rest of the file was read in.
    ///
    /// All-clear: none in this process.
    ContainerTitleRefused { block: String },
    /// Holon holds the shared page file `subject`: it cannot tell the file's
    /// edits from the peers' operations (`reason`), so nothing of it is read
    /// in and Holon does not write it.
    ///
    /// All-clear: the user's exit ([`OpId::DiscardFileEdit`],
    /// [`OpId::KeepFileCopy`](crate::condition_profile::OpId::KeepFileCopy),
    /// and for [`HeldFor::ForeignId`]
    /// [`OpId::PublishHere`](crate::condition_profile::OpId::PublishHere)), or
    /// a later read of the file that holds nothing to hold.
    ///
    /// [`OpId::DiscardFileEdit`]: crate::condition_profile::OpId::DiscardFileEdit
    ShareFileHeld { reason: String, of: HeldFor },
    /// Holon kept a copy of a text of `subject`, outside the vault, at each
    /// path of `copies`; `of` says which text.
    ///
    /// All-clear: none in this process; the copies stay until the user
    /// removes them.
    FileCopyKept { copies: Vec<String>, of: KeptCopy },
    /// A block inside a shared subtree was edited, but its content could NOT be
    /// materialized to a dedicated on-disk org file (the mount is not yet a
    /// page-file, so the write-back layer cannot resolve a path). The edit is
    /// safe in Loro + SQL and syncs to peers, but disk org is stale until
    /// materialization is wired. Disclosed (not silently dropped) so the gap is
    /// visible. String carries the offending block id. `subject` names
    /// the share.
    ///
    /// All-clear: the first successful org materialization of that share's
    /// mount. Materialization is not built yet, so nothing can raise the
    /// all-clear and the condition holds for the session — accurately, since
    /// the disk projection stays stale for exactly that long.
    ///
    /// `file` is the document the shared content was inlined into — the thing
    /// a user can open. Typed rather than pre-formatted so the frontend
    /// decides how to present it.
    SharedSubtreeNotMaterialized { file: String },
    /// An edit named a block whose file's format Holon cannot write, so the
    /// operation dispatcher refused it and the store never took it. `format` is
    /// the refusing adapter's own name; `subject` is the file, so one
    /// condition stands per authoritative file.
    ///
    /// All-clear: none. The file is read-only for as long as its format is, so
    /// the condition is true for the session.
    EditRefusedReadOnlyFormat { format: String },
    /// An edit would have left a tagged block in a shape its validator refuses,
    /// so the operation dispatcher refused it and the store never took it.
    /// `subject` is the tagged block; `rule` is the shape's name for the rule
    /// the edit would break.
    ///
    /// All-clear: none, like every refusal notice. The refused edit is gone;
    /// the notice stands for the session.
    EditRefusedByShape { tag: String, rule: String },
    /// A typed edit never reached the store because the editor could not take
    /// the document's write lock. `subject` is the block being typed into, and
    /// `detail` is the lock's own account of why. The keystroke is lost: the
    /// editor holds text the store does not.
    ///
    /// All-clear: none. Nothing re-applies the lost keystroke, so the notice
    /// stands until the user retypes and the session restarts.
    LocalEditNotApplied { detail: String },
    /// `*::rebuild_views` is dropping and recreating every watch view. A
    /// subscriber's list may lag or jump while it runs. `subject` is
    /// [`WATCH_VIEWS_SUBJECT`].
    ///
    /// All-clear: the op returns, whatever its outcome.
    WatchViewsRebuilding,
    /// Edits reach Loro + SQL but stop reaching disk. Two emitters: the org
    /// write-back stream died and its supervisor gave up (`subject` is the
    /// sentinel `"org-writeback"`), or one document's write-back fold stalled
    /// (`subject` is its file). The string says which and why.
    ///
    /// All-clear: for a stalled file, its next write; for the stream, a
    /// successful respawn, which nothing emits yet.
    WritebackDegraded(String),
    /// Write-back refused one file, or wrote it without some stored values.
    /// The store keeps every value. `detail` names each block and what the
    /// file lacks; `subject` is the file.
    ///
    /// All-clear: the next render of that file that holds every value.
    WritebackLossy { detail: String },
    /// An MCP integration provider did not come up at boot — its sidecar
    /// command is missing/dead, or its `${VAR}` credentials are unresolved. The
    /// integration's `cc_*` cache tables are never created, so every page that
    /// queries them renders blank; disclosed so that blankness is attributable
    /// instead of looking like a healthy empty result. `subject` carries
    /// the integration name (this is not tied to a shared doc).
    ///
    /// All-clear: the provider connecting.
    IntegrationConnectFailed { integration: String, error: String },
    /// An MCP integration's connect has been running longer than the slow
    /// threshold. It is not cancelled: a first-run sidecar can legitimately
    /// take that long. `subject` carries the integration name.
    ///
    /// All-clear: the connect finishing, whatever its outcome.
    IntegrationConnectSlow {
        integration: String,
        elapsed_secs: u64,
    },
    /// An MCP integration connected, but one of the enumerations the connect
    /// runs could not be read — a `resources/templates/list` that errored or
    /// that hit a peer-budget bound. The integration serves its tools; what is
    /// missing is the entities those templates would have declared, so the
    /// pages backed by them render blank exactly like a healthy empty result.
    /// Disclosed with the reason so that blankness is attributable.
    /// `subject` carries the integration name.
    ///
    /// All-clear: a restart, since the connect does not retry the enumeration.
    IntegrationDiscoveryIncomplete { integration: String, error: String },
    /// An MCP integration's peer pushed more resource-change signals than one
    /// connection may hold — more URIs waiting for a re-sync than
    /// `MAX_PENDING_SYNC_URIS`, or a URI past `MAX_NOTIFICATION_URI_BYTES`.
    /// No signal was dropped: the per-resource re-syncs it named were replaced
    /// by one full re-sync, so the rows are current but their freshness is
    /// coarse, and a peer that keeps doing it is worth knowing about.
    /// `subject` carries the integration name.
    ///
    /// All-clear: a restart. There is no event that says a peer stopped.
    IntegrationChangeSignalsCollapsed { integration: String, reason: String },
    /// A bound ENDED one of a connected MCP integration's transport legs — a
    /// sidecar message past the connection's response-body allowance, which
    /// the stdio reader refuses rather than hold. Every operation that
    /// integration serves goes with the leg and nothing reconnects in process,
    /// so its pages render blank for the rest of the session. `subject`
    /// carries the integration name.
    ///
    /// All-clear: a restart. The connection is not re-established in process.
    IntegrationConnectionEnded { integration: String, reason: String },
    /// An MCP integration's `${VAR}` resolution is blocked on the OS keychain,
    /// which is usually waiting for the user to answer an access prompt.
    /// `subject` carries the integration name.
    ///
    /// All-clear: the keychain read returning.
    IntegrationWaitingOnKeychain { integration: String },
    /// An MCP integration provider needs an OAuth grant before it can connect.
    /// Same blank-page consequence as `IntegrationConnectFailed`, but the fix
    /// is a user action, so it carries the authorization URL.
    /// `subject` carries the integration name.
    ///
    /// All-clear: the integration being switched off. No grant can complete in
    /// this build (no handler for the OAuth callback), so switching off is the
    /// only remedy.
    IntegrationNeedsAuth {
        integration: String,
        auth_url: String,
    },
    /// An INSTALLED sidecar for a provider this build ships could not be
    /// honored, so the bundled sidecar was used instead. The integration works;
    /// what is degraded is the user's expectation that the file they installed
    /// is what runs. Disclosed with both paths and the incompatibility so the
    /// remedy (delete the file, or re-author it against this build's
    /// `schema_version`) needs no guessing. `subject` carries the
    /// integration name.
    ///
    /// All-clear: none within a session — the choice is made once at boot. The
    /// condition ends when the installed file is fixed and the app restarts.
    IntegrationSidecarSuperseded {
        integration: String,
        installed_path: String,
        bundled_source: String,
        incompatibility: String,
    },
    /// An installed sidecar for a provider this build ships enabled NOTHING,
    /// because enablement is the integration state's decision and that state
    /// does not say `enabled`. A setup that treated the file itself as the
    /// switch arrives in this shape: the user believes the integration is on
    /// and every page it feeds is blank. Carries the state file to write; the
    /// full content to put in it goes to the log, which has room for it.
    /// `subject` carries the integration name.
    ///
    /// All-clear: none within a session — enablement is read once at boot. The
    /// condition ends when the state file is written and the app restarts.
    IntegrationNotEnabled {
        integration: String,
        installed_path: String,
        state_path: String,
        /// The command that switches it on, composed by the loader so the UI
        /// renders one instruction that works instead of inventing its own.
        remedy: String,
    },
    /// A state file names a connection nothing provides — the build ships no
    /// sidecar for it and no usable file introduces one. A leftover state file
    /// after a rename or a deletion is the usual cause. `subject`
    /// carries the file stem.
    ///
    /// All-clear: none — a connection of that name has to start existing.
    IntegrationSidecarNotBundled {
        provider: String,
        installed_path: String,
    },
    /// This session keeps every secret in RAM and loses it on exit
    /// (`HOLON_SECRETS_BACKEND=memory`, a fixture mode). A credential field the
    /// user fills in saves nothing, which is the one thing about it they must
    /// not have to infer. `subject` is the fixed subject `secrets`.
    ///
    /// All-clear: none within a session — the backend is chosen once at boot.
    /// The condition ends when the process restarts without that variable.
    ///
    /// `seed_path` is the fixture file this session was pre-loaded from, when
    /// it was. It travels beside the sentence rather than inside it because the
    /// toast caps the sentence and a path cut in half names nothing.
    SecretsHeldInMemory {
        why: String,
        seed_path: Option<String>,
    },
    /// The undo history from the previous session was discarded at boot:
    /// undo deliberately does NOT survive a restart, because the
    /// CRDT's text-undo manager is rebuilt empty and a journal entry standing
    /// for typing it no longer holds could not be honoured. Cleared rather
    /// than half-kept, and disclosed rather than silently absent — a person
    /// who typed before the restart would otherwise press cmd-z and get
    /// nothing with no explanation.
    ///
    /// All-clear: none — it is a one-shot notice about this boot.
    UndoHistoryClearedAtBoot { entries: usize },
    /// The engine could not use the database at boot, so it was renamed to
    /// `backup`, unchanged. A `DatabaseOwnedStateKept` or
    /// `DatabaseOwnedStateLost` says what took its place.
    ///
    /// All-clear: none — the backup stays where it is for the whole session.
    DatabaseMovedAside { reason: String, backup: String },
    /// A copy of the moved-aside `backup` took its place, rebuilt: the vault
    /// and the integrations refill what was dropped, and `kept` names each
    /// kept table with its rows. `cleared` names the state dropped although
    /// only the database held it.
    ///
    /// All-clear: none — it is a one-shot notice about this boot.
    DatabaseOwnedStateKept {
        backup: String,
        kept: Vec<String>,
        cleared: Vec<String>,
    },
    /// The copy of the moved-aside `backup` could not be rebuilt (`why`), so
    /// a fresh database took its place: each kind of state in `kinds` may be
    /// lost here, and is in `backup` if the database held it.
    ///
    /// All-clear: none — the backup stays where it is for the whole session.
    DatabaseOwnedStateLost {
        backup: String,
        kinds: Vec<String>,
        why: String,
    },
    /// The database's write-ahead log was damaged at boot, so it was renamed
    /// to `backup` and the intact main file opened as it was. Commits that
    /// were only in the log are in `backup`.
    ///
    /// All-clear: none — the backup stays where it is for the whole session.
    DatabaseLogMovedAside { reason: String, backup: String },
    /// The database's shared-WAL coordination file was damaged at boot, so it
    /// was renamed to `backup`. It holds no rows; nothing was lost.
    ///
    /// All-clear: none — the backup stays where it is for the whole session.
    DatabaseCoordinationFileMovedAside { reason: String, backup: String },
    /// The database at boot held materialized views this binary cannot use
    /// (`reason`), so `views` and the derived-value cache were dropped and
    /// built again from the tables. Every table row was kept.
    ///
    /// All-clear: none — it is a one-shot notice about this boot.
    DatabaseViewsDropped { reason: String, views: Vec<String> },
    /// Another process held the database file's lock, so this boot waited
    /// `waited_ms` for it before it got the file.
    ///
    /// All-clear: none — it is a one-shot notice about this boot.
    DatabaseLockWaited { waited_ms: u64 },
    /// Another process held the database file at `path` when a CRDT-mode boot
    /// opened it, so this session projects into an in-memory database. The
    /// CRDT store keeps every edit; the database is only its projection.
    /// `hold` follows the file: it turns [`DatabaseHold::Released`] when the
    /// file is free again, which this session cannot use without a restart.
    ///
    /// All-clear: none — the session stays on the in-memory projection.
    DatabaseHeld { path: String, hold: DatabaseHold },
    /// Probing the held database file at `path` failed with `error`, so the
    /// session can no longer tell when the file is free. It replaces
    /// [`Self::DatabaseHeld`].
    ///
    /// All-clear: none — a restart retries.
    DatabaseWatchStopped { path: String, error: String },
    /// A file NAMES a connection but cannot be used, so the connection does
    /// not exist: a stale `schema_version`, a file that will not parse, a
    /// reference to another connection's secret, or two files claiming one
    /// name. Distinct from the case above, where nothing named it at all —
    /// here the remedy is to fix the file the message points at, not to add a
    /// provider. `subject` carries the file stem.
    ///
    /// All-clear: none — the file has to change.
    IntegrationSidecarUnusable {
        provider: String,
        installed_path: String,
        why: String,
    },
    /// This device was paired to an owner AFTER it had been used on its own, so
    /// the store it now shows is the owner's plus the `blocks` it wrote here,
    /// re-imported under their own ids. Informational rather than a fault, and
    /// deliberately not a choice: content written on this device is kept.
    /// `conflict_copies` of those blocks held an id the
    /// owner also had, with different content, and are kept as a child of the
    /// owner's block. `types` and `rows` (a count by entity) were added too.
    /// The owner's declaration stays for each of `replaced_types`, and the
    /// owner's row for each of `kept_rows`; this device's are in the archive
    /// only. `archive` holds the pre-pair document and is the handle
    /// on anything the re-import could not carry. `subject` carries the
    /// pairing entity name.
    ///
    /// All-clear: none — a pair happens once and what it says stays true.
    PairingReimportedLocalContent {
        blocks: usize,
        conflict_copies: usize,
        types: Vec<String>,
        rows: std::collections::BTreeMap<String, usize>,
        replaced_types: Vec<String>,
        kept_rows: Vec<String>,
        archive: String,
    },
    /// This device left a page someone shared with it: deleting the page here
    /// removed only this device's placement of it and its copy of the share.
    /// The owner's page, and every other recipient's, is unchanged. `subject`
    /// is the page; `title` its title when this device left.
    ///
    /// All-clear: none — a one-shot notice about what the delete did.
    LeftSharedPage { title: String },
    /// This device deleted a page (or block) it had shared, and the delete
    /// revoked the share: every recipient loses it. `subject` is what the
    /// share was known by; `title` its title when it was deleted.
    ///
    /// All-clear: none — a one-shot notice about what the delete did.
    DeletedSharedPage { title: String },
    /// This device stopped sharing a page, and its share does not say who
    /// shared the page first. The page stays on this device. `subject` is the
    /// page; `title` its title when the share ended.
    ///
    /// All-clear: none — a one-shot notice about what the end of the share did.
    KeptPageOfUnknownSharer { title: String },
    /// `orphans` block(s) this device wrote before it was paired are NOT in the
    /// store it now shows: their parent is in neither the owner's store nor the
    /// archive, so the re-import has nowhere to put them. The app boots without
    /// them rather than not at all — retrying that re-import at every boot
    /// would refuse identically until the parent appears.
    ///
    /// `archive` is where those blocks still are, and is the only copy. The
    /// pairing marker is kept beside it, so the next boot and the
    /// `device.pair_retry_reimport` action both re-attempt the same work.
    ///
    /// All-clear: a re-import that completes, which is the moment the archive's
    /// content reaches the store.
    PairingReimportDeferred { orphans: usize, archive: String },
    /// This start could not finish the join with another device. The store is
    /// as it was before, and the copy waits for the next start.
    ///
    /// All-clear: the next start, which tries again.
    JoinNotFinished { error: String },
    /// A peer joined this share by proving the ticket's BEARER capability:
    /// possession of the ticket string is the whole credential, so whoever the
    /// ticket was forwarded to could have joined instead. That is the stopgap
    /// ADR 0028 R5 accepts until enrollment binds a device key — disclosed
    /// here so the user can see that this share's trust rests on a secret that
    /// travelled, not on a paired identity. `peer` is the QUIC-authenticated
    /// node key (public); the capability secret is never carried.
    ///
    /// All-clear: never automatic — it is a fact about how the share was
    /// joined, and it ends only when the share is unshared or the peer
    /// revoked.
    BearerTicketEnrollment { peer: String },
    /// This device refused a peer's update: the update depends on history
    /// this device no longer holds, so the peer's edits do not reach it.
    /// `peer` is the peer's node key; `error` is the import error.
    ///
    /// All-clear: never automatic — the refused edits stay on the peer until
    /// it pairs again.
    PeerUpdateRefused { peer: String, error: String },
    /// A peer spoke a sync protocol this device does not speak, so the sync
    /// was refused before any data was exchanged. `peer` is its node key.
    ///
    /// All-clear: never automatic — it ends when both devices run the same
    /// Holon version.
    SyncProtocolMismatch { peer: String },
    /// A sync with `peer`, given as its node key, stopped before its end.
    ///
    /// All-clear: never automatic — nothing tells this device that a later
    /// sync carried what this one did not.
    SyncStopped { peer: String, reason: SyncStop },
    /// This device minted its owner identity key on its first share, and the
    /// one-time recovery code that key produced could not be shown to anyone —
    /// no surface exists yet that can display it (ADR 0028 D1 defers the mint
    /// to first use, and the code is show-once by construction).
    ///
    /// The consequence is bounded and worth stating exactly: the shared DATA is
    /// not at risk, and neither is any peer's access. What is lost with the
    /// keychain entry is this device's ability to sign and verify its own
    /// roster sidecars — after which its shares fail CLOSED (they are not
    /// advertised) rather than open.
    ///
    /// The code itself is never carried here, logged, or rendered; this
    /// condition says only that one existed and went unshown. `subject`
    /// is the sentinel [`OWNER_IDENTITY_SUBJECT`], because the key is
    /// device-wide rather than per-share.
    ///
    /// All-clear: none — it is a fact about a mint that already happened. It
    /// ends when a recovery-code surface exists and the user has seen a
    /// freshly rotated code.
    OwnerRecoveryCodeNotShown,
    /// A share's secret read or write is blocked on the OS keychain, which is
    /// usually waiting for the user to answer an access prompt; the share
    /// operation waits with it. `subject` is the credential request
    /// `{service}/{account}#{kind}#{n}`: `kind` is load, store, forget or
    /// owner-key, and `n` counts the requests of the session.
    ///
    /// All-clear: the keychain call returning.
    ShareWaitingOnKeychain,
    /// A shared doc loaded from disk or a peer holds the mount of another
    /// share, which v1 forbids (ADR 0028 A7): it was saved before
    /// `share_subtree` refused nesting, or came from an older peer. Holon does
    /// not repair it. `subject` is the outer shared tree; `mount` is the inner
    /// mount's block id.
    ///
    /// All-clear: none. The state lives in the stored doc until the user
    /// unshares it, so the condition holds for the session.
    NestedShareLoaded { mount: String },
    /// The global doc holds more than one live mount of one shared tree: two
    /// devices accepted the same ticket before they synced. Holon uses the
    /// mount with the smallest tree id on every device and does not delete
    /// the others. `subject` is the shared tree; a change in the set of
    /// mounts raises it again.
    ///
    /// All-clear: the next mount lookup that finds one live mount.
    DuplicateMount {
        canonical: String,
        duplicates: Vec<String>,
    },
    /// An entity profile failed to load and is not applied. `subject` is the
    /// profile source block, or the path of a file in the vault's type home
    /// (`holon_profiles::VAULT_PROFILE_HOME`); `error` names the profile, the
    /// variant or computed field, the expression and the column. A type-home
    /// file and a block declaring one invariant both stay unapplied under ONE
    /// condition whose `subject` joins their ids with " and ".
    ///
    /// All-clear: the next successful load of the same block. A deleted block's
    /// condition stands until restart.
    ProfileRefused { error: String },
    /// A type's profile is refused, so the type renders with the default
    /// profile; its schema and rows are unaffected. `subject` is the type.
    ///
    /// All-clear: none — type profiles are built once at boot, so the
    /// condition holds until a restart with a fixed profile.
    TypeProfileRefused(holon_api::entity::MalformedTypeProfile),
    /// One block id is on disk in two or more org files. `subject` is the
    /// block id; `owner_file` belongs to the page that owns the block and stays
    /// authoritative, `copy_files` hold the block too. Holon deletes none: it
    /// is half of a move whose source is not saved yet, or a text of its own
    /// that only the user can judge.
    ///
    /// All-clear: [`BlockInOneFile`](crate::condition_profile::AllClear).
    BlockInTwoFiles {
        owner_file: String,
        copy_files: Vec<String>,
    },
    /// [`BlockInTwoFiles`](Self::BlockInTwoFiles) where the owner's file let
    /// the block go, but a copy and Holon's version were both edited apart, so
    /// no copy was adopted. The user's next deletion of one of them decides.
    ///
    /// All-clear: [`BlockInOneFile`](crate::condition_profile::AllClear).
    BlockEditedInTwoFiles {
        owner_file: String,
        copy_files: Vec<String>,
    },
    /// `subject`, a block id, was deleted in Holon while `file` held a copy of
    /// it; `file` brought it back as its own block.
    ///
    /// All-clear: the block leaves `file`, or is deleted or moved in Holon.
    DeletedBlockKeptInFile { file: String },
    /// `subject`, a block id, was deleted from `file`, the file that owns it,
    /// and Holon wrote it back: each of `copy_files` holds a copy of the
    /// heading it is under, and a block another file holds is never deleted.
    ///
    /// All-clear: [`BlockInOneFile`](crate::condition_profile::AllClear) of
    /// that heading.
    DeletionUndoneBlockInOtherFile {
        file: String,
        copy_files: Vec<String>,
    },
    /// `subject`, a block id, was deleted from `file` and put back by Holon
    /// (see [`DeletionUndoneBlockInOtherFile`](Self::DeletionUndoneBlockInOtherFile)),
    /// and it was edited since: the deletion no longer stands, and the block
    /// stays.
    ///
    /// All-clear: none in this process.
    DeletionEndedByEdit { file: String },
    /// `subject`, a block id, was deleted from `file` while a change made to
    /// it in Holon, or to a block below it, was not in the file yet. Or it was
    /// deleted from a copy in `file`, and Holon then moved the copied block to
    /// the page of `file`. Holon put it back, so nothing of it is lost.
    ///
    /// All-clear: none in this process.
    DeletedBlockChangedInHolon { file: String },
    /// `subject`, a vault folder, already resolves to the page `existing_id`,
    /// and its folder companion declares `companion_id` for the same position.
    /// The existing page stands: adopting the companion's id would leave that
    /// page position with two pages.
    ///
    /// All-clear: none in this process — the companion file has to change.
    CompanionPageIdOverruled {
        existing_id: String,
        companion_id: String,
    },
    /// `subject`, a block id, was edited in `file` after Holon `change`d it.
    /// Holon's change stands; the block as the file holds it, `file_text`
    /// (text, properties, tags, state), is not ingested, and the next
    /// write-back replaces it. `conflict_copy` is a file beside `file` that
    /// holds `file` as it was before that write-back.
    ///
    /// All-clear: none in this process.
    FileEditOverruled {
        file: String,
        file_text: String,
        change: HolonChange,
        conflict_copy: String,
    },
    /// `subject`, a block or a page, has one version in `file` and another in
    /// Holon, and the user chose `file`: by the deletion of the other copy of
    /// the block, or by the rename of the other file of the page's name.
    /// Holon's version, `holon_text` (as the file would hold it), is replaced
    /// where they differ (`conflicts`).
    /// `conflict_copy` is a file beside `file` that holds `holon_text`.
    ///
    /// All-clear: none in this process.
    HolonEditOverruled {
        file: String,
        holon_text: String,
        conflicts: Vec<String>,
        conflict_copy: String,
    },
    /// `subject`, a vault root, is not synced: the file sync failed before it
    /// watched the vault. `cause` names the failure and what no longer syncs.
    ///
    /// All-clear: none in this process; a restart starts the controller again.
    VaultSyncNotStarted { cause: String },
    /// `subject`, a record Holon keeps in the vault, could not be read. It was
    /// kept as it was at `kept_as`, and Holon started without what it could
    /// not read.
    ///
    /// All-clear: none in this process.
    VaultStateUnreadable { kept_as: String, reason: String },
    /// `subject`, a vault root, is synced, but `step` of its start failed
    /// (`cause`), so what that step does was not done this run.
    ///
    /// All-clear: none in this process; a restart runs the step again.
    VaultStartIncomplete { step: String, cause: String },
    /// `subject`, a vault root, is synced, but `done` of its `total` read-only
    /// files (recipes) are ingested so far; the rest appear as they are read.
    ///
    /// All-clear: the backlog ends, whatever its outcome.
    VaultBacklogIngesting { done: usize, total: usize },
    /// `subject`, a vault root, holds `files` Holon wrote without recording
    /// which bytes it wrote (`cause`), so the next start reads them again.
    ///
    /// All-clear:
    /// [`WrittenHashRecord`](crate::condition_profile::ClearingEvent).
    WrittenFilesUnrecorded { files: Vec<String>, cause: String },
    /// `subject`, a Loro update log, ended in a record a crash cut short
    /// (`reason`); its last `bytes` were dropped at load. That record was
    /// never reported saved, so neither SQL nor the org files reflect it.
    ///
    /// All-clear: none in this process.
    LoroUpdateLogTailDropped { bytes: u64, reason: String },
    /// `subject`, a Loro snapshot, could not be decoded (`cause`). It and its
    /// update log were moved to `moved` and Holon started on an empty store
    /// that the org files fill again.
    ///
    /// All-clear: none in this process.
    LoroSnapshotSetAside { moved: Vec<String>, cause: String },
    /// The view engine stopped at its first error (`reason`, which names the
    /// cause). Its views keep the last version before the error.
    ///
    /// All-clear: none in this process; the engine is rebuilt at start.
    ViewEngineStopped(String),
    /// Rendered rows stopped following the operation catalog (`reason`), so an
    /// operation registered from now on is dispatchable but offered on no row.
    ///
    /// All-clear: none in this process.
    OperationCatalogStopped(String),
    /// The SQL database has run one `command` (its kind, such as
    /// `Transaction`) for `running_secs` without finishing, so every read and
    /// write waits behind it. `report` is the log's account of it: the
    /// redacted SQL, the queue behind it, the commands before it.
    ///
    /// All-clear: the command finishes.
    DatabaseStuck {
        command: String,
        running_secs: u64,
        report: String,
    },
    /// The watch over one SQL actor failed (`cause`, which names what no
    /// longer works): a stuck command on it is no longer disclosed, or every
    /// command on it fails.
    ///
    /// All-clear: none in this process.
    DatabaseWatchFailed { cause: String },
    /// Derived field `field` of block `block_id` (the two make `subject`) has
    /// no value: its computation failed or gave what JSON cannot hold
    /// (`reason`). The block holds no stored value for it, and a row that
    /// shows it carries `Null`.
    ///
    /// All-clear: [`DerivedFieldEval`](crate::condition_profile::ClearingEvent)
    /// of the same field and block.
    DerivedFieldNotComputed {
        block_id: String,
        field: String,
        reason: String,
    },
    /// Typed field `field` of block `block_id` (the two make `subject`) is
    /// stored as `stored`, which that field's type cannot hold (`reason`), so
    /// it reads as the field's default.
    ///
    /// All-clear: the Loro projection's next read of the block finds a valid
    /// value (or no block); where SQL is the write authority, the next boot's
    /// audit does.
    BlockFieldUnreadable {
        block_id: String,
        field: String,
        stored: String,
        reason: String,
    },
    /// Task `subject` requires blocks that do not exist (`targets`), so it
    /// waits until one of them is made or the requirement goes away.
    ///
    /// All-clear:
    /// [`AllClear::RequirementCanEnd`](crate::AllClear::RequirementCanEnd).
    RequiredTargetMissing { targets: Vec<String> },
    /// Task `subject` requires blocks that are no tasks (`targets`), so nobody
    /// can do them.
    ///
    /// All-clear:
    /// [`AllClear::RequirementCanEnd`](crate::AllClear::RequirementCanEnd).
    RequiredTargetWithoutState { targets: Vec<String> },
    /// Task `subject` and the other `members` wait for each other.
    ///
    /// All-clear:
    /// [`AllClear::RequirementCanEnd`](crate::AllClear::RequirementCanEnd).
    RequirementCircle { members: Vec<String> },
    /// The boot audit of the stored `block_type` values of table `subject`
    /// could not read them (`error`), so a block whose type Holon cannot read
    /// may show untyped without its `BlockFieldUnreadable`.
    ///
    /// All-clear: none in this process; the next boot audits again.
    StoredBlockTypesUnaudited { error: String },
    /// The previous run of Holon panicked at `subject` (a `file:line:column`)
    /// on `thread` with `message`, as its panic record says, after the
    /// `earlier` runs that no frontend has shown either. One condition stands
    /// for all of them, so a crash loop fits where the user looks. Raised
    /// once, at start.
    ///
    /// All-clear: none in this process.
    PreviousRunPanicked {
        message: String,
        thread: String,
        earlier: EarlierPanics,
    },
    /// A thread or task of this process panicked at `subject` (a
    /// `file:line:column`) with `message`; what it was doing stopped.
    ///
    /// All-clear: none in this process.
    TaskPanicked { message: String, thread: String },
    /// Holon cannot keep a panic record in the directory `subject` names
    /// (`reason`), so a crash is not disclosed at the next start.
    ///
    /// All-clear: none in this process.
    PanicRecordUnwritable { reason: String },
    /// The entry `subject` among the panic records cannot be read
    /// (`reason`); the records beside it are still shown.
    ///
    /// All-clear: none in this process.
    PanicRecordUnreadable { reason: String },
    /// A panic of this process cannot reach this bus (`reason`); its record
    /// still discloses it at the next start. Subject:
    /// [`PANIC_CONDITIONS_SUBJECT`].
    ///
    /// All-clear: none in this process.
    PanicConditionsUnavailable { reason: String },
    /// This session does not serve type `subject` from its stored `table`
    /// (`why`): its stored rows are kept untouched in the `quarantined`
    /// tables Holon recorded, which no read of the type or of `table` finds,
    /// and its writes fail naming this condition.
    ///
    /// All-clear: [`RemedyApplied`](crate::condition_profile::AllClear) — the
    /// user drops the quarantined tables and their rows.
    TypeTableRefused {
        table: String,
        why: String,
        quarantined: Vec<QuarantinedTable>,
    },
    /// A join gave type `subject` other fields. `rows` rows of this device
    /// that only its database had are kept, unread, in stored `table`.
    ///
    /// All-clear: none — a one-shot notice about what the join did.
    TypeRowsSetAside { table: String, rows: usize },
    /// Stored `table` (of the type or table `subject`) gained the `added`
    /// columns its declaration names; its `rows` read them as NULL or their
    /// default. `undeclared` stored columns are kept as they are.
    ///
    /// All-clear: none in this process.
    TableColumnsAdded {
        table: String,
        added: Vec<String>,
        undeclared: Vec<String>,
        rows: u64,
    },
    /// Stored table `subject` differed from its declaration (`diff`) and is
    /// one the org files and the Loro store refill, so it was dropped with its
    /// `rows` and recreated empty from the declaration.
    ///
    /// All-clear: none in this process.
    TableRebuilt { diff: String, rows: u64 },
    /// Stored table `subject` differed from its declaration (`diff`), so its
    /// `rows` were copied into the declared shape; values of the stored
    /// columns the declaration does not name are gone.
    ///
    /// All-clear: none in this process.
    TableReshaped { diff: String, rows: u64 },
    /// Schema module `subject` could not set up its tables or views
    /// (`error`).
    ///
    /// All-clear: none in this process.
    SchemaModuleFailed { error: String },
    /// The clock scheduler did not start (`error`), so the `clock` relation
    /// does not follow the wall clock: what reads today's date keeps the value
    /// it had, and a query or connection that needs a finer grain is refused.
    /// Subject: [`CLOCK_SUBJECT`].
    ///
    /// All-clear: none in this process.
    ClockNotRunning { error: String },
    /// An integration's sidecar declares datatypes whose `home` cannot carry
    /// them (CV-E), so the whole integration is refused at load: nothing of it
    /// is built, registered or synced. `subject` is the integration; `types`
    /// lists every refused datatype.
    ///
    /// All-clear: none in this process; the sidecar has to change.
    IntegrationTypeRefused { types: Vec<RefusedType> },
    /// `holon.toml` (`path`) is a symlink to a file that does not exist, so
    /// Holon runs on its defaults and saves no setting: a save would replace
    /// the user's link. `cause` names the link and its target. Subject:
    /// [`CONFIG_SUBJECT`].
    ///
    /// All-clear: none in this process; the link has to change.
    ConfigFileUnusable { path: String, cause: String },
    /// The storage directory `subject` held the device key in the `files`,
    /// which were removed unread: this device has a new network identity, so
    /// paired devices and shares must pair it again.
    ///
    /// All-clear: none in this process.
    DeviceKeyFileRemoved { files: Vec<String> },
    /// The device key `files` in the storage directory `subject` could not be
    /// removed (each names its error kind); they stay, unread.
    ///
    /// All-clear: none in this process.
    DeviceKeyFileNotRemoved { files: Vec<String> },
    /// The device-key entry `account` in `service` holds `len` bytes, which is
    /// not a key, so sharing and pairing are off. Subject:
    /// [`DEVICE_KEY_SUBJECT`].
    ///
    /// All-clear: [`RemedyApplied`](crate::condition_profile::AllClear) — the
    /// user confirms a new device key.
    DeviceKeyCorrupt {
        service: String,
        account: String,
        len: usize,
    },
    /// The keychain could not be read, so sharing and pairing are off.
    /// `cause` names service, account and step. Subject:
    /// [`DEVICE_KEY_SUBJECT`].
    ///
    /// All-clear: [`RemedyApplied`](crate::condition_profile::AllClear) — a
    /// read of the device key that succeeds.
    DeviceKeyUnavailable { cause: String },
    /// A new device key replaced an unreadable entry, which is kept in
    /// `service` under `aside`. Subject: [`DEVICE_KEY_SUBJECT`].
    ///
    /// All-clear: none in this process.
    DeviceKeyReplaced { service: String, aside: String },
    /// Go Home has no page to show: the `:home:` property on the Main Panel
    /// layout block is missing, set twice, or names a block that does not
    /// exist. `cause` says which. Subject: [`HOME_SUBJECT`].
    ///
    /// All-clear: the next Go Home that finds the Home page.
    HomeNotSet { cause: String },
}

/// Subject of the device-wide conditions on this bus, which have no share to
/// name. Used by [`ConditionKind::OwnerRecoveryCodeNotShown`].
pub const OWNER_IDENTITY_SUBJECT: &str = "owner-identity";

pub const WATCH_VIEWS_SUBJECT: &str = "watch-views";

/// Subject of [`ConditionKind::PanicConditionsUnavailable`].
pub const PANIC_CONDITIONS_SUBJECT: &str = "panic-conditions";

/// Subject of [`ConditionKind::ClockNotRunning`].
pub const CLOCK_SUBJECT: &str = "clock";

/// Subject of [`ConditionKind::ConfigFileUnusable`].
pub const CONFIG_SUBJECT: &str = "config";

/// Subject of [`ConditionKind::HomeNotSet`].
pub const HOME_SUBJECT: &str = "home";

/// Subject of [`ConditionKind::ViewEngineStopped`].
pub const VIEW_ENGINE_SUBJECT: &str = "view-engine";

/// Subject of [`ConditionKind::OperationCatalogStopped`].
pub const OPERATION_CATALOG_SUBJECT: &str = "operation-catalog";

/// Subject prefix of [`ConditionKind::DatabaseStuck`] and
/// [`ConditionKind::DatabaseWatchFailed`]; the subject names one SQL actor.
pub const DATABASE_SUBJECT: &str = "database";

/// Subject of the device-key conditions.
pub const DEVICE_KEY_SUBJECT: &str = "device";

impl ConditionKind {
    /// Kind constants, so an all-clear site names the condition it lifts
    /// through the compiler instead of retyping the string.
    pub const FOREIGN_ID_COLLISION: &'static str = "foreign-id-collision";
    pub const INTEGRATION_CONNECT_FAILED: &'static str = "integration-connect-failed";
    pub const INTEGRATION_CONNECT_SLOW: &'static str = "integration-connect-slow";
    pub const INTEGRATION_DISCOVERY_INCOMPLETE: &'static str = "integration-discovery-incomplete";
    pub const INTEGRATION_CHANGE_SIGNALS_COLLAPSED: &'static str =
        "integration-change-signals-collapsed";
    pub const INTEGRATION_CONNECTION_ENDED: &'static str = "integration-connection-ended";
    pub const INTEGRATION_WAITING_ON_KEYCHAIN: &'static str = "integration-waiting-on-keychain";
    pub const INTEGRATION_NEEDS_AUTH: &'static str = "integration-needs-auth";
    pub const INTEGRATION_NOT_ENABLED: &'static str = "integration-not-enabled";
    pub const INTEGRATION_SIDECAR_NOT_BUNDLED: &'static str = "integration-sidecar-not-bundled";
    pub const INTEGRATION_SIDECAR_UNUSABLE: &'static str = "integration-sidecar-unusable";
    pub const INTEGRATION_SIDECAR_SUPERSEDED: &'static str = "integration-sidecar-superseded";
    pub const PAIRING_REIMPORTED_LOCAL_CONTENT: &'static str = "pairing-reimported-local-content";
    pub const LEFT_SHARED_PAGE: &'static str = "left-shared-page";
    pub const DELETED_SHARED_PAGE: &'static str = "deleted-shared-page";
    pub const KEPT_PAGE_OF_UNKNOWN_SHARER: &'static str = "kept-page-of-unknown-sharer";
    pub const PAIRING_REIMPORT_DEFERRED: &'static str = "pairing-reimport-deferred";
    pub const JOIN_NOT_FINISHED: &'static str = "join-not-finished";
    pub const REHYDRATION_FAILED: &'static str = "rehydration-failed";
    pub const SECRETS_HELD_IN_MEMORY: &'static str = "secrets-held-in-memory";
    pub const UNDO_HISTORY_CLEARED_AT_BOOT: &'static str = "undo-history-cleared-at-boot";
    pub const DATABASE_MOVED_ASIDE: &'static str = "database-moved-aside";
    pub const DATABASE_OWNED_STATE_KEPT: &'static str = "database-owned-state-kept";
    pub const DATABASE_OWNED_STATE_LOST: &'static str = "database-owned-state-lost";
    pub const DATABASE_LOG_MOVED_ASIDE: &'static str = "database-log-moved-aside";
    pub const DATABASE_COORDINATION_FILE_MOVED_ASIDE: &'static str =
        "database-coordination-file-moved-aside";
    pub const DATABASE_VIEWS_DROPPED: &'static str = "database-views-dropped";
    pub const DATABASE_LOCK_WAITED: &'static str = "database-lock-waited";
    pub const DATABASE_HELD: &'static str = "database-held";
    pub const DATABASE_WATCH_STOPPED: &'static str = "database-watch-stopped";
    pub const SHARED_SUBTREE_NOT_MATERIALIZED: &'static str = "shared-subtree-not-materialized";
    pub const SNAPSHOT_LOAD_FAILED: &'static str = "snapshot-load-failed";
    pub const SNAPSHOT_SAVE_FAILED: &'static str = "snapshot-save-failed";
    pub const SQL_PROJECTION_FAILED: &'static str = "sql-projection-failed";
    pub const VAULT_INGEST_FAILED: &'static str = "vault-ingest-failed";
    pub const VAULT_FILE_EMPTIED: &'static str = "vault-file-emptied";
    pub const REMOVAL_NOT_ACCEPTED: &'static str = "removal-not-accepted";
    pub const REWRITE_FROM_STORE_FAILED: &'static str = "rewrite-from-store-failed";
    pub const MOUNT_SWAP_REFUSED: &'static str = "mount-swap-refused";
    pub const POST_WRITE_COMMAND_FAILED: &'static str = "post-write-command-failed";
    pub const CRASH_WRITE_AMBIGUOUS: &'static str = "crash-write-ambiguous";
    pub const CONTAINER_TITLE_REFUSED: &'static str = "container-title-refused";
    pub const SHARE_FILE_HELD: &'static str = "share-file-held";
    pub const FILE_COPY_KEPT: &'static str = "file-copy-kept";
    pub const WRITEBACK_DEGRADED: &'static str = "writeback-degraded";
    pub const WRITEBACK_LOSSY: &'static str = "writeback-lossy";
    pub const EDIT_REFUSED_READ_ONLY_FORMAT: &'static str = "edit-refused-read-only-format";
    pub const EDIT_REFUSED_BY_SHAPE: &'static str = "edit-refused-by-shape";
    pub const LOCAL_EDIT_NOT_APPLIED: &'static str = "local-edit-not-applied";
    pub const BEARER_TICKET_ENROLLMENT: &'static str = "bearer-ticket-enrollment";
    pub const PEER_UPDATE_REFUSED: &'static str = "peer-update-refused";
    pub const SYNC_PROTOCOL_MISMATCH: &'static str = "sync-protocol-mismatch";
    pub const SYNC_STOPPED: &'static str = "sync-stopped";
    pub const OWNER_RECOVERY_CODE_NOT_SHOWN: &'static str = "owner-recovery-code-not-shown";
    pub const SHARE_WAITING_ON_KEYCHAIN: &'static str = "share-waiting-on-keychain";
    pub const NESTED_SHARE_LOADED: &'static str = "nested-share-loaded";
    pub const DUPLICATE_MOUNT: &'static str = "duplicate-mount";
    pub const WATCH_VIEWS_REBUILDING: &'static str = "watch-views-rebuilding";
    pub const VAULT_BACKLOG_INGESTING: &'static str = "vault-backlog-ingesting";
    pub const PROFILE_REFUSED: &'static str = "profile-refused";
    pub const TYPE_PROFILE_REFUSED: &'static str = "type-profile-refused";
    pub const INTEGRATION_TYPE_REFUSED: &'static str = "integration-type-refused";
    pub const BLOCK_IN_TWO_FILES: &'static str = "block-in-two-files";
    pub const BLOCK_EDITED_IN_TWO_FILES: &'static str = "block-edited-in-two-files";
    pub const DELETED_BLOCK_KEPT_IN_FILE: &'static str = "deleted-block-kept-in-file";
    pub const DELETION_UNDONE_BLOCK_IN_OTHER_FILE: &'static str =
        "deletion-undone-block-in-other-file";
    pub const DELETION_ENDED_BY_EDIT: &'static str = "deletion-ended-by-edit";
    pub const DELETED_BLOCK_CHANGED_IN_HOLON: &'static str = "deleted-block-changed-in-holon";
    pub const COMPANION_PAGE_ID_OVERRULED: &'static str = "companion-page-id-overruled";
    pub const FILE_EDIT_OVERRULED: &'static str = "file-edit-overruled";
    pub const HOLON_EDIT_OVERRULED: &'static str = "holon-edit-overruled";
    pub const VAULT_SYNC_NOT_STARTED: &'static str = "vault-sync-not-started";
    pub const VAULT_STATE_UNREADABLE: &'static str = "vault-state-unreadable";
    pub const VAULT_START_INCOMPLETE: &'static str = "vault-start-incomplete";
    pub const WRITTEN_FILES_UNRECORDED: &'static str = "written-files-unrecorded";
    pub const LORO_UPDATE_LOG_TAIL_DROPPED: &'static str = "loro-update-log-tail-dropped";
    pub const LORO_SNAPSHOT_SET_ASIDE: &'static str = "loro-snapshot-set-aside";
    pub const VIEW_ENGINE_STOPPED: &'static str = "view-engine-stopped";
    pub const OPERATION_CATALOG_STOPPED: &'static str = "operation-catalog-stopped";
    pub const DATABASE_STUCK: &'static str = "database-stuck";
    pub const DATABASE_WATCH_FAILED: &'static str = "database-watch-failed";
    pub const DERIVED_FIELD_NOT_COMPUTED: &'static str = "derived-field-not-computed";
    pub const BLOCK_FIELD_UNREADABLE: &'static str = "block-field-unreadable";
    pub const REQUIRED_TARGET_MISSING: &'static str = "required-target-missing";
    pub const REQUIRED_TARGET_WITHOUT_STATE: &'static str = "required-target-without-state";
    pub const REQUIREMENT_CIRCLE: &'static str = "requirement-circle";
    pub const STORED_BLOCK_TYPES_UNAUDITED: &'static str = "stored-block-types-unaudited";
    pub const PREVIOUS_RUN_PANICKED: &'static str = "previous-run-panicked";
    pub const TASK_PANICKED: &'static str = "task-panicked";
    pub const PANIC_RECORD_UNWRITABLE: &'static str = "panic-record-unwritable";
    pub const PANIC_RECORD_UNREADABLE: &'static str = "panic-record-unreadable";
    pub const PANIC_CONDITIONS_UNAVAILABLE: &'static str = "panic-conditions-unavailable";
    pub const TYPE_TABLE_REFUSED: &'static str = "type-table-refused";
    pub const TYPE_ROWS_SET_ASIDE: &'static str = "type-rows-set-aside";
    pub const TABLE_COLUMNS_ADDED: &'static str = "table-columns-added";
    pub const TABLE_REBUILT: &'static str = "table-rebuilt";
    pub const TABLE_RESHAPED: &'static str = "table-reshaped";
    pub const SCHEMA_MODULE_FAILED: &'static str = "schema-module-failed";
    pub const CLOCK_NOT_RUNNING: &'static str = "clock-not-running";
    pub const CONFIG_FILE_UNUSABLE: &'static str = "config-file-unusable";
    pub const DEVICE_KEY_FILE_REMOVED: &'static str = "device-key-file-removed";
    pub const DEVICE_KEY_FILE_NOT_REMOVED: &'static str = "device-key-file-not-removed";
    pub const DEVICE_KEY_CORRUPT: &'static str = "device-key-corrupt";
    pub const DEVICE_KEY_UNAVAILABLE: &'static str = "device-key-unavailable";
    pub const DEVICE_KEY_REPLACED: &'static str = "device-key-replaced";
    pub const HOME_NOT_SET: &'static str = "home-not-set";

    /// The condition's stable identity, paired with the subject to form a
    /// [`ConditionKey`]. Total: every degradation is a sticky
    /// condition, so a new variant cannot opt out of replay by accident — it
    /// can only fail to compile until it names its kind (and, per this enum's
    /// doc contract, its all-clear).
    pub fn condition_kind(&self) -> &'static str {
        match self {
            Self::IntegrationConnectFailed { .. } => Self::INTEGRATION_CONNECT_FAILED,
            Self::IntegrationConnectSlow { .. } => Self::INTEGRATION_CONNECT_SLOW,
            Self::IntegrationDiscoveryIncomplete { .. } => Self::INTEGRATION_DISCOVERY_INCOMPLETE,
            Self::IntegrationChangeSignalsCollapsed { .. } => {
                Self::INTEGRATION_CHANGE_SIGNALS_COLLAPSED
            }
            Self::IntegrationConnectionEnded { .. } => Self::INTEGRATION_CONNECTION_ENDED,
            Self::IntegrationWaitingOnKeychain { .. } => Self::INTEGRATION_WAITING_ON_KEYCHAIN,
            Self::IntegrationNeedsAuth { .. } => Self::INTEGRATION_NEEDS_AUTH,
            Self::IntegrationSidecarSuperseded { .. } => Self::INTEGRATION_SIDECAR_SUPERSEDED,
            Self::IntegrationNotEnabled { .. } => Self::INTEGRATION_NOT_ENABLED,
            Self::IntegrationSidecarNotBundled { .. } => Self::INTEGRATION_SIDECAR_NOT_BUNDLED,
            Self::IntegrationSidecarUnusable { .. } => Self::INTEGRATION_SIDECAR_UNUSABLE,
            Self::SecretsHeldInMemory { .. } => Self::SECRETS_HELD_IN_MEMORY,
            Self::UndoHistoryClearedAtBoot { .. } => Self::UNDO_HISTORY_CLEARED_AT_BOOT,
            Self::DatabaseMovedAside { .. } => Self::DATABASE_MOVED_ASIDE,
            Self::DatabaseOwnedStateKept { .. } => Self::DATABASE_OWNED_STATE_KEPT,
            Self::DatabaseOwnedStateLost { .. } => Self::DATABASE_OWNED_STATE_LOST,
            Self::DatabaseLogMovedAside { .. } => Self::DATABASE_LOG_MOVED_ASIDE,
            Self::DatabaseCoordinationFileMovedAside { .. } => {
                Self::DATABASE_COORDINATION_FILE_MOVED_ASIDE
            }
            Self::DatabaseViewsDropped { .. } => Self::DATABASE_VIEWS_DROPPED,
            Self::DatabaseLockWaited { .. } => Self::DATABASE_LOCK_WAITED,
            Self::DatabaseHeld { .. } => Self::DATABASE_HELD,
            Self::DatabaseWatchStopped { .. } => Self::DATABASE_WATCH_STOPPED,
            Self::SnapshotSaveFailed(_) => Self::SNAPSHOT_SAVE_FAILED,
            Self::SnapshotLoadFailed(_) => Self::SNAPSHOT_LOAD_FAILED,
            Self::RehydrationFailed(_) => Self::REHYDRATION_FAILED,
            Self::SqlProjectionFailed(_) => Self::SQL_PROJECTION_FAILED,
            Self::ForeignIdCollision(_) => Self::FOREIGN_ID_COLLISION,
            Self::VaultIngestFailed(_) => Self::VAULT_INGEST_FAILED,
            Self::VaultFileEmptied { .. } => Self::VAULT_FILE_EMPTIED,
            Self::RemovalNotAccepted { .. } => Self::REMOVAL_NOT_ACCEPTED,
            Self::RewriteFromStoreFailed { .. } => Self::REWRITE_FROM_STORE_FAILED,
            Self::MountSwapRefused { .. } => Self::MOUNT_SWAP_REFUSED,
            Self::PostWriteCommandFailed { .. } => Self::POST_WRITE_COMMAND_FAILED,
            Self::CrashWriteAmbiguous { .. } => Self::CRASH_WRITE_AMBIGUOUS,
            Self::ContainerTitleRefused { .. } => Self::CONTAINER_TITLE_REFUSED,
            Self::ShareFileHeld { .. } => Self::SHARE_FILE_HELD,
            Self::FileCopyKept { .. } => Self::FILE_COPY_KEPT,
            Self::SharedSubtreeNotMaterialized { .. } => Self::SHARED_SUBTREE_NOT_MATERIALIZED,
            Self::WritebackDegraded(_) => Self::WRITEBACK_DEGRADED,
            Self::WritebackLossy { .. } => Self::WRITEBACK_LOSSY,
            Self::PairingReimportedLocalContent { .. } => Self::PAIRING_REIMPORTED_LOCAL_CONTENT,
            Self::LeftSharedPage { .. } => Self::LEFT_SHARED_PAGE,
            Self::DeletedSharedPage { .. } => Self::DELETED_SHARED_PAGE,
            Self::KeptPageOfUnknownSharer { .. } => Self::KEPT_PAGE_OF_UNKNOWN_SHARER,
            Self::PairingReimportDeferred { .. } => Self::PAIRING_REIMPORT_DEFERRED,
            Self::JoinNotFinished { .. } => Self::JOIN_NOT_FINISHED,
            Self::EditRefusedReadOnlyFormat { .. } => Self::EDIT_REFUSED_READ_ONLY_FORMAT,
            Self::EditRefusedByShape { .. } => Self::EDIT_REFUSED_BY_SHAPE,
            Self::LocalEditNotApplied { .. } => Self::LOCAL_EDIT_NOT_APPLIED,
            Self::BearerTicketEnrollment { .. } => Self::BEARER_TICKET_ENROLLMENT,
            Self::PeerUpdateRefused { .. } => Self::PEER_UPDATE_REFUSED,
            Self::SyncProtocolMismatch { .. } => Self::SYNC_PROTOCOL_MISMATCH,
            Self::SyncStopped { .. } => Self::SYNC_STOPPED,
            Self::OwnerRecoveryCodeNotShown => Self::OWNER_RECOVERY_CODE_NOT_SHOWN,
            Self::ShareWaitingOnKeychain => Self::SHARE_WAITING_ON_KEYCHAIN,
            Self::NestedShareLoaded { .. } => Self::NESTED_SHARE_LOADED,
            Self::DuplicateMount { .. } => Self::DUPLICATE_MOUNT,
            Self::WatchViewsRebuilding => Self::WATCH_VIEWS_REBUILDING,
            Self::VaultBacklogIngesting { .. } => Self::VAULT_BACKLOG_INGESTING,
            Self::ProfileRefused { .. } => Self::PROFILE_REFUSED,
            Self::TypeProfileRefused(_) => Self::TYPE_PROFILE_REFUSED,
            Self::IntegrationTypeRefused { .. } => Self::INTEGRATION_TYPE_REFUSED,
            Self::BlockInTwoFiles { .. } => Self::BLOCK_IN_TWO_FILES,
            Self::BlockEditedInTwoFiles { .. } => Self::BLOCK_EDITED_IN_TWO_FILES,
            Self::DeletedBlockKeptInFile { .. } => Self::DELETED_BLOCK_KEPT_IN_FILE,
            Self::DeletionUndoneBlockInOtherFile { .. } => {
                Self::DELETION_UNDONE_BLOCK_IN_OTHER_FILE
            }
            Self::DeletionEndedByEdit { .. } => Self::DELETION_ENDED_BY_EDIT,
            Self::DeletedBlockChangedInHolon { .. } => Self::DELETED_BLOCK_CHANGED_IN_HOLON,
            Self::CompanionPageIdOverruled { .. } => Self::COMPANION_PAGE_ID_OVERRULED,
            Self::FileEditOverruled { .. } => Self::FILE_EDIT_OVERRULED,
            Self::HolonEditOverruled { .. } => Self::HOLON_EDIT_OVERRULED,
            Self::VaultSyncNotStarted { .. } => Self::VAULT_SYNC_NOT_STARTED,
            Self::VaultStateUnreadable { .. } => Self::VAULT_STATE_UNREADABLE,
            Self::VaultStartIncomplete { .. } => Self::VAULT_START_INCOMPLETE,
            Self::WrittenFilesUnrecorded { .. } => Self::WRITTEN_FILES_UNRECORDED,
            Self::LoroUpdateLogTailDropped { .. } => Self::LORO_UPDATE_LOG_TAIL_DROPPED,
            Self::LoroSnapshotSetAside { .. } => Self::LORO_SNAPSHOT_SET_ASIDE,
            Self::ViewEngineStopped(_) => Self::VIEW_ENGINE_STOPPED,
            Self::OperationCatalogStopped(_) => Self::OPERATION_CATALOG_STOPPED,
            Self::DatabaseStuck { .. } => Self::DATABASE_STUCK,
            Self::DatabaseWatchFailed { .. } => Self::DATABASE_WATCH_FAILED,
            Self::DerivedFieldNotComputed { .. } => Self::DERIVED_FIELD_NOT_COMPUTED,
            Self::BlockFieldUnreadable { .. } => Self::BLOCK_FIELD_UNREADABLE,
            Self::RequiredTargetMissing { .. } => Self::REQUIRED_TARGET_MISSING,
            Self::RequiredTargetWithoutState { .. } => Self::REQUIRED_TARGET_WITHOUT_STATE,
            Self::RequirementCircle { .. } => Self::REQUIREMENT_CIRCLE,
            Self::StoredBlockTypesUnaudited { .. } => Self::STORED_BLOCK_TYPES_UNAUDITED,
            Self::PreviousRunPanicked { .. } => Self::PREVIOUS_RUN_PANICKED,
            Self::TaskPanicked { .. } => Self::TASK_PANICKED,
            Self::PanicRecordUnwritable { .. } => Self::PANIC_RECORD_UNWRITABLE,
            Self::PanicRecordUnreadable { .. } => Self::PANIC_RECORD_UNREADABLE,
            Self::PanicConditionsUnavailable { .. } => Self::PANIC_CONDITIONS_UNAVAILABLE,
            Self::TypeTableRefused { .. } => Self::TYPE_TABLE_REFUSED,
            Self::TypeRowsSetAside { .. } => Self::TYPE_ROWS_SET_ASIDE,
            Self::TableColumnsAdded { .. } => Self::TABLE_COLUMNS_ADDED,
            Self::TableRebuilt { .. } => Self::TABLE_REBUILT,
            Self::TableReshaped { .. } => Self::TABLE_RESHAPED,
            Self::SchemaModuleFailed { .. } => Self::SCHEMA_MODULE_FAILED,
            Self::ClockNotRunning { .. } => Self::CLOCK_NOT_RUNNING,
            Self::ConfigFileUnusable { .. } => Self::CONFIG_FILE_UNUSABLE,
            Self::DeviceKeyFileRemoved { .. } => Self::DEVICE_KEY_FILE_REMOVED,
            Self::DeviceKeyFileNotRemoved { .. } => Self::DEVICE_KEY_FILE_NOT_REMOVED,
            Self::DeviceKeyCorrupt { .. } => Self::DEVICE_KEY_CORRUPT,
            Self::DeviceKeyUnavailable { .. } => Self::DEVICE_KEY_UNAVAILABLE,
            Self::DeviceKeyReplaced { .. } => Self::DEVICE_KEY_REPLACED,
            Self::HomeNotSet { .. } => Self::HOME_NOT_SET,
        }
    }
}

/// One sidecar datatype a home cannot carry, as
/// [`ConditionKind::IntegrationTypeRefused`] lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefusedType {
    pub type_name: String,
    /// `None` when the refused site is the type's own home.
    pub field: Option<String>,
    pub home: String,
    pub reason: String,
}

/// One vault file a format adapter refused, and the adapter's error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefusedFile {
    pub path: String,
    pub reason: String,
}

/// The refused files of one format, as its
/// [`ConditionKind::VaultIngestFailed`] shows them. Only the bus builds one,
/// from its per-file record, so `count` always matches that record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IngestRefusals {
    format: String,
    count: NonZeroUsize,
    examples: Vec<RefusedFile>,
}

impl IngestRefusals {
    /// How many files a condition shows by name.
    pub const EXAMPLES: usize = 3;

    pub fn format(&self) -> &str {
        &self.format
    }

    pub fn count(&self) -> NonZeroUsize {
        self.count
    }

    /// The first [`EXAMPLES`](Self::EXAMPLES) refused files, by path.
    pub fn examples(&self) -> &[RefusedFile] {
        &self.examples
    }
}

/// What Holon did to a block whose edit in an org file it overrules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HolonChange {
    Deleted,
    Moved,
    /// Changed `fields` to other values than the file did. Every other change
    /// of the file is applied.
    Edited {
        fields: Vec<String>,
    },
}

impl std::fmt::Display for HolonChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Deleted => "deleted",
            Self::Moved => "moved",
            Self::Edited { .. } => "edited",
        })
    }
}

/// The runs before the last one that panicked too, and whose records no
/// frontend has shown.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EarlierPanics {
    /// Newest first.
    pub panics: Vec<EarlierPanic>,
    pub dropped: Option<DroppedPanics>,
}

/// Where one earlier run panicked, and with what message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EarlierPanic {
    /// `file:line:column`.
    pub location: String,
    pub message: String,
}

impl EarlierPanics {
    pub fn runs(&self) -> usize {
        self.panics.len() + self.dropped.as_ref().map_or(0, DroppedPanics::count)
    }
}

/// Panicked runs whose records were dropped to bound how many are kept: how
/// many, and when the first and the last of those whose end time could be
/// read ended.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DroppedPanics {
    count: usize,
    first_ended: Option<chrono::DateTime<chrono::Utc>>,
    last_ended: Option<chrono::DateTime<chrono::Utc>>,
    /// Of `count`, the runs whose end time could not be read.
    #[serde(default)]
    undated: usize,
}

impl DroppedPanics {
    /// One run, which ended at `ended` when that could be read.
    pub fn one(ended: Option<chrono::DateTime<chrono::Utc>>) -> Self {
        Self {
            count: 1,
            first_ended: ended,
            last_ended: ended,
            undated: usize::from(ended.is_none()),
        }
    }

    pub fn and(self, other: Self) -> Self {
        let earliest = |a: Option<_>, b: Option<_>| match (a, b) {
            (Some(a), Some(b)) => Some(std::cmp::min(a, b)),
            (a, b) => a.or(b),
        };
        let latest = |a: Option<_>, b: Option<_>| match (a, b) {
            (Some(a), Some(b)) => Some(std::cmp::max(a, b)),
            (a, b) => a.or(b),
        };
        Self {
            count: self.count + other.count,
            first_ended: earliest(self.first_ended, other.first_ended),
            last_ended: latest(self.last_ended, other.last_ended),
            undated: self.undated + other.undated,
        }
    }

    pub fn count(&self) -> usize {
        self.count
    }

    /// When the first and the last of the dated runs ended.
    pub fn ended_between(
        &self,
    ) -> Option<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)> {
        self.first_ended.zip(self.last_ended)
    }

    pub fn undated(&self) -> usize {
        self.undated
    }
}

/// A stored table holding rows of a type Holon does not serve, with how many.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuarantinedTable {
    pub name: String,
    pub rows: u64,
}

/// Which component computes a derived field. Each seat raises and clears only
/// its own [`ConditionKind::DerivedFieldNotComputed`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DerivedFieldSeat {
    /// The derived-field sidecar reconciler.
    Sidecar,
    /// The profile resolver's computed fields.
    Resolver,
}

impl DerivedFieldSeat {
    fn name(self) -> &'static str {
        match self {
            Self::Sidecar => "sidecar",
            Self::Resolver => "resolver",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Condition {
    pub subject: String,
    pub reason: ConditionKind,
}

impl Condition {
    /// Derived field `field` of block `block_id` has no value because of
    /// `reason`.
    pub fn derived_field_not_computed(
        seat: DerivedFieldSeat,
        block_id: &str,
        field: &str,
        reason: String,
    ) -> Self {
        Self {
            subject: ConditionKey::derived_field_not_computed(seat, block_id, field).subject,
            reason: ConditionKind::DerivedFieldNotComputed {
                block_id: block_id.to_string(),
                field: field.to_string(),
                reason,
            },
        }
    }

    /// Typed field `field` of block `block_id` is stored as `stored`, which
    /// it cannot hold because of `reason`.
    pub fn block_field_unreadable(
        block_id: &str,
        field: &str,
        stored: String,
        reason: String,
    ) -> Self {
        Self {
            subject: ConditionKey::block_field_unreadable(block_id, field).subject,
            reason: ConditionKind::BlockFieldUnreadable {
                block_id: block_id.to_string(),
                field: field.to_string(),
                stored,
                reason,
            },
        }
    }

    /// The sticky identity of this degradation.
    pub fn condition_key(&self) -> ConditionKey {
        ConditionKey {
            subject: self.subject.clone(),
            kind: self.reason.condition_kind(),
        }
    }
}

/// Identity of a sticky degraded condition. `subject` is what the condition is
/// about — for integrations, the integration name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConditionKey {
    pub subject: String,
    pub kind: &'static str,
}

impl ConditionKey {
    /// The key of [`ConditionKind::DerivedFieldNotComputed`] for `field` of
    /// `block_id`.
    pub fn derived_field_not_computed(seat: DerivedFieldSeat, block_id: &str, field: &str) -> Self {
        Self {
            subject: format!("{block_id}/{field}@{}", seat.name()),
            kind: ConditionKind::DERIVED_FIELD_NOT_COMPUTED,
        }
    }

    /// The key of [`ConditionKind::BlockFieldUnreadable`] for `field` of
    /// `block_id`.
    pub fn block_field_unreadable(block_id: &str, field: &str) -> Self {
        Self {
            subject: format!("{block_id}/{field}"),
            kind: ConditionKind::BLOCK_FIELD_UNREADABLE,
        }
    }

    /// The key this condition occupies in the bus's mirror.
    ///
    /// Subject FIRST, so the mirror's key order groups a subject's conditions
    /// together: `entries_signal_vec` emits in key order, which is how the
    /// per-subject view of the `conditions` row source comes out contiguous
    /// without a second, accumulating mirror.
    pub fn mirror_key(&self) -> String {
        format!("{}\u{1F}{}", self.subject, self.kind)
    }
}

/// A change to the degraded state.
#[derive(Clone, Debug)]
pub enum ConditionChange {
    Raised(Condition),
    Cleared(ConditionKey),
}

impl ConditionChange {
    /// The raised event, or `None` when this change is a clear.
    pub fn raised(self) -> Option<Condition> {
        match self {
            Self::Raised(event) => Some(event),
            Self::Cleared(_) => None,
        }
    }
}

/// What a subscriber gets: the degraded conditions that are currently in
/// effect, plus the stream of subsequent changes.
pub struct ConditionSubscription {
    pub current: Vec<Condition>,
    pub changes: broadcast::Receiver<ConditionChange>,
}

/// Degraded-state bus: a sticky map of the currently-raised conditions plus a
/// broadcast of changes to it.
///
/// Stickiness removes the ordering contract between emitters and subscribers —
/// a condition raised during boot DI still reaches a window that launches
/// afterwards.
///
/// Senders never block. Slow subscribers get `RecvError::Lagged` on
/// their next `recv()` and must catch up, as
/// [`ConditionFollower`](crate::condition_follower::ConditionFollower) does —
/// they do not stall producers.
pub struct ConditionBus {
    tx: broadcast::Sender<ConditionChange>,
    /// The conditions in effect, as the sanctioned holder rather than a
    /// private `Vec`. Being a [`LiveData`] is what lets a collection widget
    /// render the set directly (the `conditions` row source) instead of every
    /// frontend keeping its own mirror of it. Nothing in it touches storage, so
    /// the bus is the authority in every configuration.
    conditions: holon_api::live_data::AuthoredLiveData<Condition>,
    /// When each condition in effect was first raised.
    ///
    /// The holder is keyed by subject-then-kind, so ITS order is alphabetical,
    /// not chronological. Replay order is what a reader sees as toast stack
    /// order, and a stack that reshuffles itself by subject name when a window
    /// opens is not the order anything happened in — so the raise order is
    /// kept here and [`subscribe`](Self::subscribe) sorts by it.
    ///
    /// Re-raising an existing condition KEEPS its original position: a
    /// repeated failure must not make its toast jump the queue.
    raised_at: std::sync::Mutex<HashMap<String, u64>>,
    next_raise: std::sync::atomic::AtomicU64,
    /// Format -> refused path -> reason. The `VaultIngestFailed` condition of
    /// each format is derived from its entry, under this lock.
    refused_files: std::sync::Mutex<BTreeMap<String, BTreeMap<String, String>>>,
}

impl ConditionBus {
    /// Channel capacity. Chosen to absorb a short burst of failures
    /// (e.g., transient filesystem permission error on several shares
    /// at once) without any slow subscriber losing them.
    const CAPACITY: usize = 64;

    pub fn new() -> Self {
        let (tx, _rx) = broadcast::channel(Self::CAPACITY);
        Self {
            tx,
            conditions: LiveData::in_memory(),
            raised_at: std::sync::Mutex::new(HashMap::new()),
            next_raise: std::sync::atomic::AtomicU64::new(0),
            refused_files: std::sync::Mutex::new(BTreeMap::new()),
        }
    }

    /// Record that `format`'s adapter refused `file`, and raise or update that
    /// format's [`ConditionKind::VaultIngestFailed`]. A file refused again
    /// replaces its reason.
    pub fn vault_ingest_refused(&self, format: &str, file: RefusedFile) {
        let mut refused = self.refused_files.lock().unwrap();
        let other_format = refused
            .iter()
            .find(|(f, files)| f.as_str() != format && files.contains_key(&file.path));
        assert!(
            other_format.is_none(),
            "{} is refused as {format} while it stands refused as {:?}: a file has one format",
            file.path,
            other_format.map(|(f, _)| f)
        );
        let files = refused.entry(format.to_string()).or_default();
        files.insert(file.path, file.reason);
        self.emit(Self::ingest_refusal_condition(format, files));
    }

    /// `file` is no longer refused: it ingested fully, or it is gone. Takes it
    /// out of its format's group, and clears the condition with the last one.
    /// A file that was never refused changes nothing.
    pub fn vault_ingest_recovered(&self, file: &str) {
        let mut refused = self.refused_files.lock().unwrap();
        let Some(format) = refused
            .iter_mut()
            .find_map(|(format, files)| files.remove(file).map(|_| format.clone()))
        else {
            return;
        };
        let files = &refused[&format];
        if files.is_empty() {
            refused.remove(&format);
            self.clear(&ConditionKey {
                subject: format,
                kind: ConditionKind::VAULT_INGEST_FAILED,
            });
        } else {
            self.emit(Self::ingest_refusal_condition(&format, files));
        }
    }

    /// Every file `format` refuses, by path, with its reason.
    pub fn refused_files(&self, format: &str) -> Vec<RefusedFile> {
        self.refused_files
            .lock()
            .unwrap()
            .get(format)
            .into_iter()
            .flatten()
            .map(|(path, reason)| RefusedFile {
                path: path.clone(),
                reason: reason.clone(),
            })
            .collect()
    }

    fn ingest_refusal_condition(format: &str, files: &BTreeMap<String, String>) -> Condition {
        Condition {
            subject: format.to_string(),
            reason: ConditionKind::VaultIngestFailed(IngestRefusals {
                format: format.to_string(),
                count: NonZeroUsize::new(files.len())
                    .expect("a format's group is removed with its last file"),
                examples: files
                    .iter()
                    .take(IngestRefusals::EXAMPLES)
                    .map(|(path, reason)| RefusedFile {
                        path: path.clone(),
                        reason: reason.clone(),
                    })
                    .collect(),
            }),
        }
    }

    /// The conditions in effect, as the live holder. This is what the
    /// `conditions` row source is registered over, so a rendered collection
    /// and a bus subscriber read the same set by construction.
    pub fn conditions(&self) -> Arc<LiveData<Condition>> {
        self.conditions.shared()
    }

    /// Raise a condition: recorded as current state (replacing any prior entry
    /// with the same key) and broadcast.
    pub fn emit(&self, event: Condition) {
        let key = event.condition_key();
        let mirror_key = key.mirror_key();
        {
            // `raised_at` before the holder, the same order `subscribe` takes
            // them in, so the two can never deadlock against each other — and
            // so a subscriber's snapshot cannot catch a condition that is in
            // the holder but not yet in the order.
            let mut raised_at = self.raised_at.lock().unwrap();
            raised_at.entry(mirror_key.clone()).or_insert_with(|| {
                self.next_raise
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            });
            self.conditions.insert(mirror_key, Arc::new(event.clone()));
        }
        let _ = self.tx.send(ConditionChange::Raised(event));
    }

    /// Clear a condition. Broadcasts only if the condition was actually in
    /// effect, so consumers never see a phantom clear.
    pub fn clear(&self, key: &ConditionKey) {
        let mirror_key = key.mirror_key();
        let removed = {
            let mut raised_at = self.raised_at.lock().unwrap();
            raised_at.remove(&mirror_key);
            self.conditions.remove(&mirror_key)
        };
        if removed {
            let _ = self.tx.send(ConditionChange::Cleared(key.clone()));
        }
    }

    /// Live subscriber count. A bus that conditions are raised on with zero
    /// subscribers discloses to nobody — the frontend wiring is then mute even
    /// though every producer looks correctly wired, so this is the observable
    /// that makes "someone is listening" assertable.
    pub fn subscriber_count(&self) -> usize {
        self.tx.receiver_count()
    }

    /// The conditions in effect, in the order they were RAISED.
    ///
    /// The same snapshot [`subscribe`](Self::subscribe) replays, without
    /// opening a broadcast receiver — for a reader that wants to look once
    /// (the MCP `conditions_list` tool) rather than follow along.
    pub fn current(&self) -> Vec<Condition> {
        let raised_at = self.raised_at.lock().unwrap();
        Self::in_raise_order(&self.conditions, &raised_at)
    }

    fn in_raise_order(
        conditions: &LiveData<Condition>,
        raised_at: &HashMap<String, u64>,
    ) -> Vec<Condition> {
        let mut current: Vec<(u64, Condition)> = conditions
            .read()
            .iter()
            .map(|(key, condition)| {
                let seq = raised_at.get(key).copied().unwrap_or(u64::MAX);
                (seq, (**condition).clone())
            })
            .collect();
        // The holder is keyed subject-first, so its own order is alphabetical;
        // replaying in that order would reshuffle a reader's toast stack by
        // subject name.
        current.sort_by_key(|(seq, _)| *seq);
        current.into_iter().map(|(_, c)| c).collect()
    }

    pub fn subscribe(&self) -> ConditionSubscription {
        // Hold `raised_at` across the snapshot AND `tx.subscribe()` so the two
        // are atomic against `emit`, which takes the same lock first:
        // subscribing first can at worst deliver a condition twice (consumers
        // upsert by key), whereas snapshotting first could lose one entirely.
        let raised_at = self.raised_at.lock().unwrap();
        let changes = self.tx.subscribe();
        let current = Self::in_raise_order(&self.conditions, &raised_at);
        drop(raised_at);
        ConditionSubscription { current, changes }
    }
}

impl Default for ConditionBus {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
