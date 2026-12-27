//! What a condition IS, declared once per kind.
//!
//! [`ConditionBus`](crate::ConditionBus) carries an instance: a subject and the
//! payload of whatever went wrong. Everything a frontend needs in order to
//! DRAW that instance — how bad it is, where it belongs, when it goes away and
//! what the user may do about it — is a property of the kind, and lives here in
//! the one table [`ConditionKind::profile`], so no frontend re-invents them.
//!
//! The reasoning is ADR 0035.

use std::time::Duration;

use crate::condition_bus::ConditionKind;

/// How loudly a condition is drawn. One value per kind, never per instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConditionSeverity {
    /// Not a degradation. Feedback about something that already resolved
    /// itself, and the only severity allowed to expire on a timer.
    Info,
    Warning,
    Error,
}

/// A Settings destination a remedy can open, and a surface a condition can be
/// placed in. Closed: a section that shows conditions has to be named here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsSection {
    Integrations,
    CrashHistory,
    Devices,
}

impl SettingsSection {
    /// What a remedy that opens this section says.
    pub const fn open_label(self) -> &'static str {
        match self {
            Self::Integrations => "Open integrations",
            Self::CrashHistory => "Show crash history",
            Self::Devices => "Open devices",
        }
    }
}

/// Where the condition is drawn. Declared here rather than chosen by each
/// frontend, so a second frontend inherits the boot banner instead of
/// re-deriving it. A frontend with no surface for the
/// declared placement falls back to `Toast` and says so in its log; it never
/// drops the disclosure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConditionPlacement {
    Toast,
    Banner,
    Modal,
    Section(SettingsSection),
    /// Under the text of the block that the condition's subject names.
    Row,
}

/// An operation a remedy can dispatch, as a closed vocabulary rather than an
/// op-name string, so an unknown op cannot be written into a profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpId {
    PairRetryReimport,
    /// Takes the refused type's name as `type`.
    DropRefusedTypeTable,
    /// Takes the emptied file's document as `doc`.
    AcceptRemoval,
    /// Takes the document as `doc`.
    RewriteFromStore,
    /// Takes the held file's document as `doc`.
    DiscardFileEdit,
    /// Takes the held file's document as `doc`.
    KeepFileCopy,
    /// Takes the held file's document as `doc`.
    PublishHere,
    /// Replaces an unreadable device key; only the user's own gesture fires it.
    CreateDeviceKey,
    LoadDeviceKey,
}

impl OpId {
    pub const fn entity(self) -> &'static str {
        match self {
            Self::PairRetryReimport | Self::CreateDeviceKey | Self::LoadDeviceKey => "device",
            Self::DropRefusedTypeTable => "type_table",
            Self::AcceptRemoval
            | Self::RewriteFromStore
            | Self::DiscardFileEdit
            | Self::KeepFileCopy
            | Self::PublishHere => "writeback",
        }
    }

    pub const fn op(self) -> &'static str {
        match self {
            Self::PairRetryReimport => "pair_retry_reimport",
            Self::DropRefusedTypeTable => "drop_refused_table",
            Self::AcceptRemoval => "accept_removal",
            Self::RewriteFromStore => "rewrite_from_store",
            Self::DiscardFileEdit => "discard_file_edit",
            Self::KeepFileCopy => "keep_file_copy",
            Self::PublishHere => "publish_here",
            Self::CreateDeviceKey => "create_device_key",
            Self::LoadDeviceKey => "load_device_key",
        }
    }
}

/// Something the user may do about a condition. The kind decides which of
/// these are legal, so an illegal remedy is unrepresentable rather than
/// rejected at runtime.
///
/// There is no `SetSetting`: it needs `PrefKey`, which lives in
/// `holon-frontend`, above this crate. A stringly-typed placeholder would
/// defeat the point of this enum.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemedySlot {
    Retry(OpId),
    OpenSettings(SettingsSection),
    /// Reveal the path the instance carries. Which path is instance data, so
    /// the slot names no path of its own.
    RevealPath,
    Dismiss,
}

/// The internal success that ends a condition.
///
/// Not [`OpId`]: these are not dispatcher operations. A snapshot save, a SQL
/// projection and a rehydration are internal moments with no `OperationIntent`
/// behind them, so typing them as ops would claim a dispatch path that does
/// not exist. Each success site calls
/// [`ConditionBus::clear`](crate::ConditionBus::clear) itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClearingEvent {
    SnapshotSave,
    SqlProjection,
    ShareMaterialize,
    WritebackRespawn,
    IntegrationConnect,
    IntegrationKeychainRead,
    IntegrationSwitchedOff,
    PairReimport,
    ProfileLoad,
    WrittenHashRecord,
    DerivedFieldEval,
    AcceptRemoval,
    RewriteFromStore,
    GoHome,
    MountFileSwap,
    PostWriteCommand,
}

/// The named moment that clears a condition.
///
/// Every kind names one. A kind that cannot name one does not belong on the
/// bus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllClear {
    NextSuccessOf(ClearingEvent),
    /// The next ingest of the file the instance names that reports no problem.
    NextCleanIngest,
    /// The next write-back render of the file the instance names that holds
    /// every stored value.
    NextFaithfulRender,
    /// The ingest that leaves the block the instance names in one file: the
    /// owner's file released it and a copy was adopted, or the copies are gone.
    BlockInOneFile,
    /// The block the instance names leaves the file it names, or is deleted
    /// or moved in Holon.
    BlockLeavesFile,
    /// The requirement or its target changes, so that the task waits only for
    /// tasks that somebody can do, or is done or deleted itself.
    RequirementCanEnd,
    RemedyApplied,
    /// Info only. See [`ConditionProfile::new`].
    Elapsed(Duration),
    /// The operation that raised it returns, whatever its outcome.
    RaisingOperationEnds,
    /// Nothing clears it in this process. Legal, and disclosed as such — a
    /// condition that is true for the whole session should say so rather than
    /// vanish and look resolved.
    UntilRestart,
}

/// The glyphs a condition can be drawn with.
///
/// Severity decides the COLOUR, but not the mark: five different Warnings wear
/// ⚠, ↻, 🔑, ↩ and 🎟, and which one is a fact about the kind, exactly like its
/// label. Named constants rather than inline literals so the frontend's
/// icon-font coverage test can sweep [`CONDITION_ICONS`] instead of a
/// hand-maintained list that drifts when a profile is added.
pub mod icons {
    /// The general degradation mark. Most Warnings, and the Errors that are
    /// not refusals.
    pub const WARN: &str = "⚠";
    /// A refusal: the operation was blocked, nothing changed.
    pub const BLOCKED: &str = "⛔";
    /// A retry is what recovers this.
    pub const RETRY: &str = "↻";
    /// About a credential or a key.
    pub const KEY: &str = "🔑";
    /// About undo history.
    pub const UNDO: &str = "↩";
    /// About a share ticket.
    pub const TICKET: &str = "🎟";
    /// Not a degradation — feedback.
    pub const INFO: &str = "i";
}

/// Every distinct glyph a profile can carry. The frontend's icon-font coverage
/// test sweeps this, so a new profile's glyph is checked for renderability
/// without anyone remembering to add it anywhere.
pub const CONDITION_ICONS: &[&str] = &[
    icons::WARN,
    icons::BLOCKED,
    icons::RETRY,
    icons::KEY,
    icons::UNDO,
    icons::TICKET,
    icons::INFO,
];

/// Everything about a condition that does not vary by instance.
///
/// The fields are private so that [`ConditionProfile::new`] really is the only
/// way in: the two combinations it refuses cannot be written past with a struct
/// literal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConditionProfile {
    severity: ConditionSeverity,
    /// The fixed headline. Instance detail is carried by the condition, never
    /// by this string.
    label: &'static str,
    /// The mark drawn beside the label, from [`icons`]. Not derivable from
    /// severity — see that module.
    icon: &'static str,
    placement: ConditionPlacement,
    all_clear: AllClear,
    remedies: &'static [RemedySlot],
}

impl ConditionProfile {
    pub const fn severity(self) -> ConditionSeverity {
        self.severity
    }

    pub const fn label(self) -> &'static str {
        self.label
    }

    pub const fn icon(self) -> &'static str {
        self.icon
    }

    pub const fn placement(self) -> ConditionPlacement {
        self.placement
    }

    pub const fn all_clear(self) -> AllClear {
        self.all_clear
    }

    pub const fn remedies(self) -> &'static [RemedySlot] {
        self.remedies
    }

    /// The only constructor, and it refuses two combinations outright.
    ///
    /// Both rules protect the same thing: a condition that stops being shown
    /// while it is still true. `Elapsed` hides a live degradation on a timer,
    /// and `Dismiss` hides one on a click — acceptable for `Info`, which is
    /// feedback rather than degradation, and never for `Warning` or `Error`.
    ///
    /// Every profile below is a `const`, so a violation is a compile error
    /// rather than a panic the first time that condition is raised.
    pub const fn new(
        severity: ConditionSeverity,
        label: &'static str,
        icon: &'static str,
        placement: ConditionPlacement,
        all_clear: AllClear,
        remedies: &'static [RemedySlot],
    ) -> Self {
        let expires_on_its_own = matches!(all_clear, AllClear::Elapsed(_));
        if expires_on_its_own && !matches!(severity, ConditionSeverity::Info) {
            panic!(
                "AllClear::Elapsed is legal only for ConditionSeverity::Info: a Warning or Error \
                 that vanishes on a timer is a degradation the user stops being told about"
            );
        }
        let mut i = 0;
        while i < remedies.len() {
            if matches!(&remedies[i], RemedySlot::Dismiss)
                && !matches!(all_clear, AllClear::RemedyApplied)
                && !expires_on_its_own
            {
                panic!(
                    "RemedySlot::Dismiss is legal only where AllClear is RemedyApplied or \
                     Elapsed: dismissing a condition that is still true hides it instead \
                     of resolving it"
                );
            }
            i += 1;
        }
        Self {
            severity,
            label,
            icon,
            placement,
            all_clear,
            remedies,
        }
    }
}

const SNAPSHOT_SAVE_FAILED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Snapshot save failed",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::NextSuccessOf(ClearingEvent::SnapshotSave),
    &[],
);

const SNAPSHOT_LOAD_FAILED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "Shared snapshot could not be read",
    icons::BLOCKED,
    ConditionPlacement::Modal,
    AllClear::UntilRestart,
    &[],
);

const NESTED_SHARE_LOADED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Share inside a share",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const DUPLICATE_MOUNT: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Share mounted twice",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::RemedyApplied,
    &[],
);

const REHYDRATION_FAILED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Rehydration failed",
    icons::RETRY,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const SQL_PROJECTION_FAILED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Shared edit not shown",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::NextSuccessOf(ClearingEvent::SqlProjection),
    &[],
);

const FOREIGN_ID_COLLISION: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "Blocked shared write (id collision)",
    icons::BLOCKED,
    ConditionPlacement::Toast,
    AllClear::NextSuccessOf(ClearingEvent::SqlProjection),
    &[],
);

const VAULT_INGEST_FAILED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "File sync degraded (bad vault file)",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::NextCleanIngest,
    &[],
);

const VAULT_FILE_EMPTIED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Vault file is empty — the document shown is stale",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::NextCleanIngest,
    &[],
);

const REMOVAL_NOT_ACCEPTED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Removal not accepted",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::NextSuccessOf(ClearingEvent::AcceptRemoval),
    &[],
);

const REWRITE_FROM_STORE_FAILED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "File not rewritten from Holon",
    icons::BLOCKED,
    ConditionPlacement::Toast,
    AllClear::NextSuccessOf(ClearingEvent::RewriteFromStore),
    &[],
);

const MOUNT_SWAP_REFUSED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "Shared page file not written",
    icons::BLOCKED,
    ConditionPlacement::Toast,
    AllClear::NextSuccessOf(ClearingEvent::MountFileSwap),
    &[],
);

const POST_WRITE_COMMAND_FAILED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Command after a file write failed",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::NextSuccessOf(ClearingEvent::PostWriteCommand),
    &[],
);

const CRASH_WRITE_AMBIGUOUS: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Check blocks an interrupted write touched",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const CONTAINER_TITLE_REFUSED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Title of a shared block's page not changed",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const SHARE_FILE_HELD: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Shared page file held",
    icons::BLOCKED,
    ConditionPlacement::Toast,
    AllClear::RemedyApplied,
    &[
        RemedySlot::Retry(OpId::DiscardFileEdit),
        RemedySlot::Retry(OpId::KeepFileCopy),
    ],
);

const SHARE_FILE_HELD_FOREIGN_ID: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Shared page file holds blocks of another page",
    icons::BLOCKED,
    ConditionPlacement::Toast,
    AllClear::RemedyApplied,
    &[
        RemedySlot::Retry(OpId::PublishHere),
        RemedySlot::Retry(OpId::DiscardFileEdit),
        RemedySlot::Retry(OpId::KeepFileCopy),
    ],
);

const FILE_COPY_KEPT: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "A copy of a file's text was kept",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const SHARED_SUBTREE_NOT_MATERIALIZED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Shared subtree not materialized",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::NextSuccessOf(ClearingEvent::ShareMaterialize),
    &[],
);

const EDIT_REFUSED_READ_ONLY_FORMAT: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "Edit refused — read-only file",
    icons::BLOCKED,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const EDIT_REFUSED_BY_SHAPE: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "Edit refused — it would break a tagged block",
    icons::BLOCKED,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const LOCAL_EDIT_NOT_APPLIED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "Your edit was not saved",
    icons::BLOCKED,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const WRITEBACK_LOSSY: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Some values of this file could not be written to it",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::NextFaithfulRender,
    &[],
);

const WRITEBACK_DEGRADED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "Edits are not reaching disk",
    icons::BLOCKED,
    ConditionPlacement::Toast,
    AllClear::NextSuccessOf(ClearingEvent::WritebackRespawn),
    &[],
);

const INTEGRATION_CONNECT_FAILED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "Integration unavailable",
    icons::BLOCKED,
    ConditionPlacement::Toast,
    AllClear::NextSuccessOf(ClearingEvent::IntegrationConnect),
    &[],
);

const INTEGRATION_CONNECT_SLOW: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Integration still connecting",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::NextSuccessOf(ClearingEvent::IntegrationConnect),
    &[],
);

const INTEGRATION_DISCOVERY_INCOMPLETE: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Integration connected without part of what it publishes",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const INTEGRATION_CHANGE_SIGNALS_COLLAPSED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Integration sends more change signals than Holon holds",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const INTEGRATION_CONNECTION_ENDED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "Integration unavailable",
    icons::BLOCKED,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const INTEGRATION_WAITING_ON_KEYCHAIN: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Integration waiting on the keychain",
    icons::KEY,
    ConditionPlacement::Toast,
    AllClear::NextSuccessOf(ClearingEvent::IntegrationKeychainRead),
    &[],
);

const INTEGRATION_NEEDS_AUTH: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "Integration needs authorization",
    icons::BLOCKED,
    ConditionPlacement::Toast,
    AllClear::NextSuccessOf(ClearingEvent::IntegrationSwitchedOff),
    &[],
);

const INTEGRATION_SIDECAR_SUPERSEDED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Installed integration file ignored — using the bundled one",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const INTEGRATION_NOT_ENABLED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Integration is not switched on",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const INTEGRATION_SIDECAR_NOT_BUNDLED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "No connection by this name",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const INTEGRATION_SIDECAR_UNUSABLE: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Connection file cannot be used",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const SECRETS_HELD_IN_MEMORY: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Secrets are not being saved",
    icons::KEY,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const UNDO_HISTORY_CLEARED_AT_BOOT: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Undo history did not survive the restart",
    icons::UNDO,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const DATABASE_MOVED_ASIDE: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "The database could not be used and was moved aside",
    icons::WARN,
    ConditionPlacement::Banner,
    AllClear::UntilRestart,
    &[],
);

const DATABASE_OWNED_STATE_KEPT: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Info,
    "The database was rebuilt from a copy of the moved file",
    icons::INFO,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const DATABASE_OWNED_STATE_LOST: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "State only the database held may be lost",
    icons::WARN,
    ConditionPlacement::Banner,
    AllClear::UntilRestart,
    &[],
);

const DATABASE_LOG_MOVED_ASIDE: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "The database's write-ahead log was damaged and was moved aside",
    icons::WARN,
    ConditionPlacement::Banner,
    AllClear::UntilRestart,
    &[],
);

const DATABASE_COORDINATION_FILE_MOVED_ASIDE: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Info,
    "The database's coordination file was damaged and was moved aside",
    icons::INFO,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const DATABASE_VIEWS_DROPPED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Info,
    "The database's views were built again",
    icons::INFO,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const DATABASE_LOCK_WAITED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "The boot waited for the database",
    icons::WARN,
    ConditionPlacement::Banner,
    AllClear::UntilRestart,
    &[],
);

const DATABASE_HELD: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Holon runs on a temporary database",
    icons::WARN,
    ConditionPlacement::Banner,
    AllClear::UntilRestart,
    &[],
);

const DATABASE_WATCH_STOPPED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "Holon stopped watching the database",
    icons::WARN,
    ConditionPlacement::Banner,
    AllClear::UntilRestart,
    &[],
);

const LEFT_SHARED_PAGE: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Info,
    "You left a shared page",
    icons::INFO,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const DELETED_SHARED_PAGE: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Info,
    "You deleted a page you shared",
    icons::INFO,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const KEPT_PAGE_OF_UNKNOWN_SHARER: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Info,
    "You stopped sharing a page",
    icons::INFO,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const PAIRING_REIMPORTED_LOCAL_CONTENT: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Info,
    "Content kept from this device",
    icons::INFO,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const PAIRING_REIMPORT_DEFERRED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Some blocks could not be re-imported",
    icons::WARN,
    ConditionPlacement::Banner,
    AllClear::NextSuccessOf(ClearingEvent::PairReimport),
    &[RemedySlot::Retry(OpId::PairRetryReimport)],
);

const JOIN_NOT_FINISHED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "The join with your other device is not finished",
    icons::WARN,
    ConditionPlacement::Banner,
    AllClear::UntilRestart,
    &[],
);

const BEARER_TICKET_ENROLLMENT: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Peer joined with a share ticket",
    icons::TICKET,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const PEER_UPDATE_REFUSED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "A peer's edits were refused",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const SYNC_PROTOCOL_MISMATCH: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "A peer runs another sync protocol",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const SYNC_STOPPED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "A sync stopped before its end",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const SHARE_WAITING_ON_KEYCHAIN: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Share waiting on the keychain",
    icons::KEY,
    ConditionPlacement::Toast,
    AllClear::RaisingOperationEnds,
    &[],
);

const OWNER_RECOVERY_CODE_NOT_SHOWN: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Sharing key has no recovery code",
    icons::KEY,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const VAULT_BACKLOG_INGESTING: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Reading the read-only files",
    icons::RETRY,
    ConditionPlacement::Toast,
    AllClear::RaisingOperationEnds,
    &[],
);

const WATCH_VIEWS_REBUILDING: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Rebuilding views",
    icons::RETRY,
    ConditionPlacement::Toast,
    AllClear::RaisingOperationEnds,
    &[],
);

const PROFILE_REFUSED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "Profile refused",
    icons::BLOCKED,
    ConditionPlacement::Toast,
    AllClear::NextSuccessOf(ClearingEvent::ProfileLoad),
    &[],
);

const TYPE_PROFILE_REFUSED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "Type profile refused",
    icons::BLOCKED,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);
const INTEGRATION_TYPE_REFUSED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "Integration refused",
    icons::BLOCKED,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const BLOCK_IN_TWO_FILES: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Block is in more than one file",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::BlockInOneFile,
    &[],
);

const BLOCK_EDITED_IN_TWO_FILES: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Block was edited in two files",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::BlockInOneFile,
    &[],
);

const DELETED_BLOCK_KEPT_IN_FILE: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Deleted block is still in a file",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::BlockLeavesFile,
    &[],
);

const DELETION_UNDONE_BLOCK_IN_OTHER_FILE: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "A deletion was undone",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::BlockInOneFile,
    &[],
);

const DELETION_ENDED_BY_EDIT: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Info,
    "An edit ended a deletion",
    icons::INFO,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const DELETED_BLOCK_CHANGED_IN_HOLON: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "A deleted block was put back",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const COMPANION_PAGE_ID_OVERRULED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "A folder's page `#+ID` was not applied",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const FILE_EDIT_OVERRULED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "A file edit was not applied",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const HOLON_EDIT_OVERRULED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "A Holon edit was not kept",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const VAULT_SYNC_NOT_STARTED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "Files are not synced",
    icons::BLOCKED,
    ConditionPlacement::Modal,
    AllClear::UntilRestart,
    &[],
);

const VAULT_STATE_UNREADABLE: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "A Holon record in the vault could not be read",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const VAULT_START_INCOMPLETE: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "Holon did not finish starting the file sync",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const WRITTEN_FILES_UNRECORDED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Holon could not record what it wrote",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::NextSuccessOf(ClearingEvent::WrittenHashRecord),
    &[],
);

const LORO_UPDATE_LOG_TAIL_DROPPED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "A save cut short by a crash was dropped",
    icons::WARN,
    ConditionPlacement::Banner,
    AllClear::UntilRestart,
    &[],
);

const LORO_SNAPSHOT_SET_ASIDE: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "An unreadable store was set aside",
    icons::WARN,
    ConditionPlacement::Banner,
    AllClear::UntilRestart,
    &[],
);

const VIEW_ENGINE_STOPPED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "Holon's view engine stopped",
    icons::BLOCKED,
    ConditionPlacement::Banner,
    AllClear::UntilRestart,
    &[],
);

const OPERATION_CATALOG_STOPPED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "New operations no longer reach rows",
    icons::BLOCKED,
    ConditionPlacement::Banner,
    AllClear::UntilRestart,
    &[],
);

const DATABASE_STUCK: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "Holon's database is stuck",
    icons::BLOCKED,
    ConditionPlacement::Banner,
    AllClear::RaisingOperationEnds,
    &[],
);

const DATABASE_WATCH_FAILED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "Holon's database watch failed",
    icons::BLOCKED,
    ConditionPlacement::Banner,
    AllClear::UntilRestart,
    &[],
);

const DERIVED_FIELD_NOT_COMPUTED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "A derived value could not be computed",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::NextSuccessOf(ClearingEvent::DerivedFieldEval),
    &[],
);

const BLOCK_FIELD_UNREADABLE: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "A block field holds a value Holon cannot read",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::RemedyApplied,
    &[],
);

const REQUIRED_TARGET_MISSING: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Waits for a task that does not exist",
    icons::WARN,
    ConditionPlacement::Row,
    AllClear::RequirementCanEnd,
    &[],
);

const REQUIRED_TARGET_WITHOUT_STATE: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Waits for a block that is not a task",
    icons::WARN,
    ConditionPlacement::Row,
    AllClear::RequirementCanEnd,
    &[],
);

const REQUIREMENT_CIRCLE: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Waits in a circle: these tasks wait for each other",
    icons::WARN,
    ConditionPlacement::Row,
    AllClear::RequirementCanEnd,
    &[],
);

const STORED_BLOCK_TYPES_UNAUDITED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Holon could not check the stored block types",
    icons::WARN,
    ConditionPlacement::Banner,
    AllClear::UntilRestart,
    &[],
);

const PREVIOUS_RUN_PANICKED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "Holon stopped last time because of an internal error",
    icons::WARN,
    ConditionPlacement::Banner,
    AllClear::UntilRestart,
    &[RemedySlot::OpenSettings(SettingsSection::CrashHistory)],
);

const TASK_PANICKED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "Part of Holon stopped because of an internal error",
    icons::BLOCKED,
    ConditionPlacement::Banner,
    AllClear::UntilRestart,
    &[],
);

const PANIC_RECORD_UNWRITABLE: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Holon cannot record internal errors for its next start",
    icons::WARN,
    ConditionPlacement::Banner,
    AllClear::UntilRestart,
    &[],
);

const PANIC_RECORD_UNREADABLE: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Holon cannot read one of its records of internal errors",
    icons::WARN,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const PANIC_CONDITIONS_UNAVAILABLE: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Holon cannot show internal errors while it runs",
    icons::WARN,
    ConditionPlacement::Banner,
    AllClear::UntilRestart,
    &[],
);

const TYPE_TABLE_REFUSED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "A type's stored table does not match its declaration",
    icons::BLOCKED,
    ConditionPlacement::Banner,
    AllClear::RemedyApplied,
    &[RemedySlot::Retry(OpId::DropRefusedTypeTable)],
);

const TYPE_ROWS_SET_ASIDE: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Entries of a type are kept, but not shown",
    icons::WARN,
    ConditionPlacement::Banner,
    AllClear::UntilRestart,
    &[],
);

const TABLE_COLUMNS_ADDED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Info,
    "A stored table gained new columns",
    icons::INFO,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const TABLE_REBUILT: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Info,
    "A stored table was rebuilt from your notes",
    icons::INFO,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const TABLE_RESHAPED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Info,
    "A stored table was brought to its new shape",
    icons::INFO,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const SCHEMA_MODULE_FAILED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "Part of the database could not be set up",
    icons::BLOCKED,
    ConditionPlacement::Banner,
    AllClear::UntilRestart,
    &[],
);

const CLOCK_NOT_RUNNING: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "Holon's clock is not running",
    icons::BLOCKED,
    ConditionPlacement::Banner,
    AllClear::UntilRestart,
    &[],
);

const CONFIG_FILE_UNUSABLE: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Settings are not being saved",
    icons::WARN,
    ConditionPlacement::Banner,
    AllClear::UntilRestart,
    &[],
);

const DEVICE_KEY_FILE_REMOVED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "This device has a new identity and must be paired again",
    icons::WARN,
    ConditionPlacement::Banner,
    AllClear::UntilRestart,
    &[],
);

const DEVICE_KEY_FILE_NOT_REMOVED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "An old device key file could not be removed",
    icons::BLOCKED,
    ConditionPlacement::Banner,
    AllClear::UntilRestart,
    &[],
);

const DEVICE_KEY_CORRUPT: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Error,
    "Sharing is off: the device key cannot be read",
    icons::KEY,
    ConditionPlacement::Banner,
    AllClear::RemedyApplied,
    &[RemedySlot::Retry(OpId::CreateDeviceKey)],
);

const DEVICE_KEY_UNAVAILABLE: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Sharing is off: the keychain is not available",
    icons::KEY,
    ConditionPlacement::Banner,
    AllClear::RemedyApplied,
    &[RemedySlot::Retry(OpId::LoadDeviceKey)],
);

const DEVICE_KEY_REPLACED: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Info,
    "This device has a new device key",
    icons::KEY,
    ConditionPlacement::Toast,
    AllClear::UntilRestart,
    &[],
);

const HOME_NOT_SET: ConditionProfile = ConditionProfile::new(
    ConditionSeverity::Warning,
    "Home is not set",
    icons::WARN,
    ConditionPlacement::Banner,
    AllClear::NextSuccessOf(ClearingEvent::GoHome),
    &[],
);

impl ConditionKind {
    /// This kind's profile. Total, like
    /// [`condition_kind`](ConditionKind::condition_kind): a new variant cannot
    /// compile until it declares how it is drawn and what ends it.
    pub const fn profile(&self) -> ConditionProfile {
        match self {
            Self::SnapshotSaveFailed(_) => SNAPSHOT_SAVE_FAILED,
            Self::SnapshotLoadFailed(_) => SNAPSHOT_LOAD_FAILED,
            Self::RehydrationFailed(_) => REHYDRATION_FAILED,
            Self::SqlProjectionFailed(_) => SQL_PROJECTION_FAILED,
            Self::ForeignIdCollision(_) => FOREIGN_ID_COLLISION,
            Self::VaultIngestFailed(_) => VAULT_INGEST_FAILED,
            Self::VaultFileEmptied { .. } => VAULT_FILE_EMPTIED,
            Self::RemovalNotAccepted { .. } => REMOVAL_NOT_ACCEPTED,
            Self::RewriteFromStoreFailed { .. } => REWRITE_FROM_STORE_FAILED,
            Self::MountSwapRefused { .. } => MOUNT_SWAP_REFUSED,
            Self::PostWriteCommandFailed { .. } => POST_WRITE_COMMAND_FAILED,
            Self::CrashWriteAmbiguous { .. } => CRASH_WRITE_AMBIGUOUS,
            Self::ContainerTitleRefused { .. } => CONTAINER_TITLE_REFUSED,
            Self::ShareFileHeld {
                of: crate::HeldFor::NoBase | crate::HeldFor::OpenWrite,
                ..
            } => SHARE_FILE_HELD,
            Self::ShareFileHeld {
                of: crate::HeldFor::ForeignId,
                ..
            } => SHARE_FILE_HELD_FOREIGN_ID,
            Self::FileCopyKept { .. } => FILE_COPY_KEPT,
            Self::SharedSubtreeNotMaterialized { .. } => SHARED_SUBTREE_NOT_MATERIALIZED,
            Self::EditRefusedReadOnlyFormat { .. } => EDIT_REFUSED_READ_ONLY_FORMAT,
            Self::EditRefusedByShape { .. } => EDIT_REFUSED_BY_SHAPE,
            Self::LocalEditNotApplied { .. } => LOCAL_EDIT_NOT_APPLIED,
            Self::WritebackDegraded(_) => WRITEBACK_DEGRADED,
            Self::WritebackLossy { .. } => WRITEBACK_LOSSY,
            Self::IntegrationConnectFailed { .. } => INTEGRATION_CONNECT_FAILED,
            Self::IntegrationConnectSlow { .. } => INTEGRATION_CONNECT_SLOW,
            Self::IntegrationDiscoveryIncomplete { .. } => INTEGRATION_DISCOVERY_INCOMPLETE,
            Self::IntegrationChangeSignalsCollapsed { .. } => INTEGRATION_CHANGE_SIGNALS_COLLAPSED,
            Self::IntegrationConnectionEnded { .. } => INTEGRATION_CONNECTION_ENDED,
            Self::IntegrationWaitingOnKeychain { .. } => INTEGRATION_WAITING_ON_KEYCHAIN,
            Self::IntegrationNeedsAuth { .. } => INTEGRATION_NEEDS_AUTH,
            Self::IntegrationSidecarSuperseded { .. } => INTEGRATION_SIDECAR_SUPERSEDED,
            Self::IntegrationNotEnabled { .. } => INTEGRATION_NOT_ENABLED,
            Self::IntegrationSidecarNotBundled { .. } => INTEGRATION_SIDECAR_NOT_BUNDLED,
            Self::IntegrationSidecarUnusable { .. } => INTEGRATION_SIDECAR_UNUSABLE,
            Self::SecretsHeldInMemory { .. } => SECRETS_HELD_IN_MEMORY,
            Self::UndoHistoryClearedAtBoot { .. } => UNDO_HISTORY_CLEARED_AT_BOOT,
            Self::DatabaseMovedAside { .. } => DATABASE_MOVED_ASIDE,
            Self::DatabaseOwnedStateKept { .. } => DATABASE_OWNED_STATE_KEPT,
            Self::DatabaseOwnedStateLost { .. } => DATABASE_OWNED_STATE_LOST,
            Self::DatabaseLogMovedAside { .. } => DATABASE_LOG_MOVED_ASIDE,
            Self::DatabaseCoordinationFileMovedAside { .. } => {
                DATABASE_COORDINATION_FILE_MOVED_ASIDE
            }
            Self::DatabaseViewsDropped { .. } => DATABASE_VIEWS_DROPPED,
            Self::DatabaseLockWaited { .. } => DATABASE_LOCK_WAITED,
            Self::DatabaseHeld { .. } => DATABASE_HELD,
            Self::DatabaseWatchStopped { .. } => DATABASE_WATCH_STOPPED,
            Self::PairingReimportedLocalContent { .. } => PAIRING_REIMPORTED_LOCAL_CONTENT,
            Self::LeftSharedPage { .. } => LEFT_SHARED_PAGE,
            Self::DeletedSharedPage { .. } => DELETED_SHARED_PAGE,
            Self::KeptPageOfUnknownSharer { .. } => KEPT_PAGE_OF_UNKNOWN_SHARER,
            Self::PairingReimportDeferred { .. } => PAIRING_REIMPORT_DEFERRED,
            Self::JoinNotFinished { .. } => JOIN_NOT_FINISHED,
            Self::BearerTicketEnrollment { .. } => BEARER_TICKET_ENROLLMENT,
            Self::PeerUpdateRefused { .. } => PEER_UPDATE_REFUSED,
            Self::SyncProtocolMismatch { .. } => SYNC_PROTOCOL_MISMATCH,
            Self::SyncStopped { .. } => SYNC_STOPPED,
            Self::OwnerRecoveryCodeNotShown => OWNER_RECOVERY_CODE_NOT_SHOWN,
            Self::ShareWaitingOnKeychain => SHARE_WAITING_ON_KEYCHAIN,
            Self::NestedShareLoaded { .. } => NESTED_SHARE_LOADED,
            Self::DuplicateMount { .. } => DUPLICATE_MOUNT,
            Self::WatchViewsRebuilding => WATCH_VIEWS_REBUILDING,
            Self::VaultBacklogIngesting { .. } => VAULT_BACKLOG_INGESTING,
            Self::ProfileRefused { .. } => PROFILE_REFUSED,
            Self::TypeProfileRefused(_) => TYPE_PROFILE_REFUSED,
            Self::IntegrationTypeRefused { .. } => INTEGRATION_TYPE_REFUSED,
            Self::BlockInTwoFiles { .. } => BLOCK_IN_TWO_FILES,
            Self::BlockEditedInTwoFiles { .. } => BLOCK_EDITED_IN_TWO_FILES,
            Self::DeletedBlockKeptInFile { .. } => DELETED_BLOCK_KEPT_IN_FILE,
            Self::DeletionUndoneBlockInOtherFile { .. } => DELETION_UNDONE_BLOCK_IN_OTHER_FILE,
            Self::DeletionEndedByEdit { .. } => DELETION_ENDED_BY_EDIT,
            Self::DeletedBlockChangedInHolon { .. } => DELETED_BLOCK_CHANGED_IN_HOLON,
            Self::CompanionPageIdOverruled { .. } => COMPANION_PAGE_ID_OVERRULED,
            Self::FileEditOverruled { .. } => FILE_EDIT_OVERRULED,
            Self::HolonEditOverruled { .. } => HOLON_EDIT_OVERRULED,
            Self::VaultSyncNotStarted { .. } => VAULT_SYNC_NOT_STARTED,
            Self::VaultStateUnreadable { .. } => VAULT_STATE_UNREADABLE,
            Self::VaultStartIncomplete { .. } => VAULT_START_INCOMPLETE,
            Self::WrittenFilesUnrecorded { .. } => WRITTEN_FILES_UNRECORDED,
            Self::LoroUpdateLogTailDropped { .. } => LORO_UPDATE_LOG_TAIL_DROPPED,
            Self::LoroSnapshotSetAside { .. } => LORO_SNAPSHOT_SET_ASIDE,
            Self::ViewEngineStopped(_) => VIEW_ENGINE_STOPPED,
            Self::OperationCatalogStopped(_) => OPERATION_CATALOG_STOPPED,
            Self::DatabaseStuck { .. } => DATABASE_STUCK,
            Self::DatabaseWatchFailed { .. } => DATABASE_WATCH_FAILED,
            Self::DerivedFieldNotComputed { .. } => DERIVED_FIELD_NOT_COMPUTED,
            Self::BlockFieldUnreadable { .. } => BLOCK_FIELD_UNREADABLE,
            Self::RequiredTargetMissing { .. } => REQUIRED_TARGET_MISSING,
            Self::RequiredTargetWithoutState { .. } => REQUIRED_TARGET_WITHOUT_STATE,
            Self::RequirementCircle { .. } => REQUIREMENT_CIRCLE,
            Self::StoredBlockTypesUnaudited { .. } => STORED_BLOCK_TYPES_UNAUDITED,
            Self::PreviousRunPanicked { .. } => PREVIOUS_RUN_PANICKED,
            Self::TaskPanicked { .. } => TASK_PANICKED,
            Self::PanicRecordUnwritable { .. } => PANIC_RECORD_UNWRITABLE,
            Self::PanicRecordUnreadable { .. } => PANIC_RECORD_UNREADABLE,
            Self::PanicConditionsUnavailable { .. } => PANIC_CONDITIONS_UNAVAILABLE,
            Self::TypeTableRefused { .. } => TYPE_TABLE_REFUSED,
            Self::TypeRowsSetAside { .. } => TYPE_ROWS_SET_ASIDE,
            Self::TableColumnsAdded { .. } => TABLE_COLUMNS_ADDED,
            Self::TableRebuilt { .. } => TABLE_REBUILT,
            Self::TableReshaped { .. } => TABLE_RESHAPED,
            Self::SchemaModuleFailed { .. } => SCHEMA_MODULE_FAILED,
            Self::ClockNotRunning { .. } => CLOCK_NOT_RUNNING,
            Self::ConfigFileUnusable { .. } => CONFIG_FILE_UNUSABLE,
            Self::DeviceKeyFileRemoved { .. } => DEVICE_KEY_FILE_REMOVED,
            Self::DeviceKeyFileNotRemoved { .. } => DEVICE_KEY_FILE_NOT_REMOVED,
            Self::DeviceKeyCorrupt { .. } => DEVICE_KEY_CORRUPT,
            Self::DeviceKeyUnavailable { .. } => DEVICE_KEY_UNAVAILABLE,
            Self::DeviceKeyReplaced { .. } => DEVICE_KEY_REPLACED,
            Self::HomeNotSet { .. } => HOME_NOT_SET,
        }
    }
}
