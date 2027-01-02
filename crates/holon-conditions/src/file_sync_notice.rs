//! What the file sync tells the user about a page, a line or a file.

use crate::condition_detail::ConditionDetail;
use crate::condition_profile::AllClear;
use crate::condition_profile::ConditionPlacement;
use crate::condition_profile::ConditionProfile;
use crate::condition_profile::ConditionSeverity;
use crate::condition_profile::OpId;
use crate::condition_profile::RemedySlot;
use crate::condition_profile::icons;

/// The subject of the notices that are about no single file or page.
pub const VAULT_SUBJECT: &str = "vault";

/// All standing notices of one [`FileSyncKind`] about one subject.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileSyncNotice {
    pub kind: FileSyncKind,
    pub detail: ConditionDetail,
    pub question: Option<FileSyncQuestion>,
}

/// The user's answer is the operation of one of `choices` with the condition's
/// subject and `saw`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileSyncQuestion {
    pub choices: Vec<FileSyncChoice>,
    /// Names what the condition showed when the user answered.
    pub saw: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileSyncChoice {
    AcceptRemoval,
    RewriteFromStore,
    /// The user read the notice.
    Close,
}

impl FileSyncChoice {
    pub const ALL: [Self; 3] = [Self::AcceptRemoval, Self::RewriteFromStore, Self::Close];

    pub const fn label(self) -> &'static str {
        match self {
            Self::AcceptRemoval => "Accept the removal",
            Self::RewriteFromStore => "Write the file again from Holon",
            Self::Close => "Close the notice",
        }
    }

    pub const fn op(self) -> OpId {
        match self {
            Self::AcceptRemoval => OpId::AcceptRemoval,
            Self::RewriteFromStore => OpId::RewriteFromStore,
            Self::Close => OpId::CloseNotice,
        }
    }
}

macro_rules! file_sync_kinds {
    ($($kind:ident $name:literal $profile:ident $label:literal,)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum FileSyncKind {
            $($kind,)*
        }

        impl FileSyncKind {
            pub const ALL: &'static [Self] = &[$(Self::$kind,)*];

            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$kind => $name,)*
                }
            }

            pub const fn profile(self) -> ConditionProfile {
                match self {
                    $(Self::$kind => const { $profile($label) },)*
                }
            }
        }
    };
}

file_sync_kinds! {
    CannotRead "file-sync-cannot-read" blocked "Holon cannot read this",
    NotOnThisDisk "file-sync-not-on-this-disk" waits "A file is not on this device",
    Refused "file-sync-refused" blocked "A file and its page are not in step",
    SecondFile "file-sync-second-file" waits "Two files show one page",
    KeptCopy "file-sync-kept-copy" read_once "Holon kept a copy",
    GoneAtStart "file-sync-gone-at-start" told "Files or pages went before a start",
    FolderEmptied "file-sync-folder-emptied" read_once "A folder lost all its pages",
    SharedStays "file-sync-shared-stays" read_once "Holon makes the file of a shared page again",
    PutBack "file-sync-put-back" read_once "A deleted line is back",
    Overruled "file-sync-overruled" read_once "Holon chose between two changes",
    OldTitle "file-sync-old-title" read_once "A page has a new title",
    LinesStay "file-sync-lines-stay" read_once "Lines are back on the page",
    NoFile "file-sync-no-file" waits "A page has no file",
    NotInFormat "file-sync-not-in-format" waits "The file does not hold all values",
    ShareInFileOf "file-sync-share-in-file-of" waits "A shared page stands in another file",
    VaultNotThere "file-sync-vault-not-there" blocked "The vault folder is not there",
    GoneTogether "file-sync-gone-together" blocked "All files of the vault went",
    WriteWaits "file-sync-write-waits" blocked "A sync has to wait",
    CanBeItsFile "file-sync-can-be-its-file" waits "A page waits for a file",
    OtherPageInFolderFile "file-sync-other-page-in-folder-file" waits "A folder file names another page",
    SyncConflictFile "file-sync-sync-conflict-file" waits "A sync program made a second file",
    OrderNotKnown "file-sync-order-not-known" waits "The order of lines is not known",
    RecordNotSaved "file-sync-record-not-saved" blocked "Holon cannot save its file records",
    TextWaitsInSlot "file-sync-text-waits-in-slot" blocked "A text of yours waits outside its file",
    OldFileInUse "file-sync-old-file-in-use" waits "A program still uses an old file",
    NotReachable "file-sync-not-reachable" waits "A line is below no page",
    CannotStart "file-sync-cannot-start" blocked "The file sync cannot start yet",
    Stopped "file-sync-stopped" blocked "The file sync has stopped",
    NotWatched "file-sync-not-watched" waits "Changes of your files come later",
}

impl FileSyncKind {
    /// The notice lives until the user closes it. Each other one ends with its
    /// cause.
    pub fn user_closes(self) -> bool {
        self.profile().remedies().contains(&RemedySlot::Dismiss)
    }
}

const fn blocked(label: &'static str) -> ConditionProfile {
    cause_stands(ConditionSeverity::Error, label, icons::BLOCKED)
}

const fn waits(label: &'static str) -> ConditionProfile {
    cause_stands(ConditionSeverity::Warning, label, icons::WARN)
}

const fn told(label: &'static str) -> ConditionProfile {
    cause_stands(ConditionSeverity::Info, label, icons::INFO)
}

const fn cause_stands(
    severity: ConditionSeverity,
    label: &'static str,
    icon: &'static str,
) -> ConditionProfile {
    ConditionProfile::new(
        severity,
        label,
        icon,
        ConditionPlacement::Toast,
        AllClear::CauseEnds,
        &[],
    )
}

const fn read_once(label: &'static str) -> ConditionProfile {
    ConditionProfile::new(
        ConditionSeverity::Warning,
        label,
        icons::WARN,
        ConditionPlacement::Toast,
        AllClear::RemedyApplied,
        &[RemedySlot::Dismiss],
    )
}
