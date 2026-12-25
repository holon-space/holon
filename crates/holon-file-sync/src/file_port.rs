//! The vault as the core sees it. The port says what happened; it compares no
//! texts and does not decide what to do with them.

use std::sync::Arc;

use async_trait::async_trait;
use holon_api::RenderLoss;

use crate::types::FileKey;
use crate::types::PageId;
use crate::types::Reason;
use crate::types::Shown;
use crate::types::Stamp;
use crate::types::TextHash;
use crate::types::WallTime;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiskSeen {
    Text(Shown),
    /// The file ends in the middle of a letter; the text goes up to the last
    /// whole one.
    CutInLetter(Shown),
    Gone(GoneProof),
    /// The folder of the vault is not there, or `.holon/` in it. A folder
    /// below the vault that is not there makes its files `Gone`.
    FolderNotPresent,
    Unreadable(Reason),
}

/// The vault was there, and a listing had no such name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoneProof {
    /// The nearest folder above the file that was there; empty for the folder
    /// of the vault. Its listing had no entry on the way to the file.
    pub folder: String,
}

/// The place of a file that came off a page. It holds the folder too, so the
/// name alone finds the file. A name is never used again.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SlotName(pub String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileChange {
    /// Only when nothing is at the path.
    New {
        path: FileKey,
        text: Arc<str>,
    },
    /// Only when a file is at the path. `expect` is what the core decided on.
    /// The port does not compare it.
    Exchange {
        path: FileKey,
        expect: Shown,
        text: Arc<str>,
    },
    Remove {
        path: FileKey,
        expect: Shown,
    },
    /// The file gets the name `to`, only when nothing is there, and never over
    /// another file. The pages below it lie in the folder of its own name:
    /// that folder moves first, when no folder has the new name. Another
    /// spelling of its own name is no other file.
    Move {
        path: FileKey,
        expect: Shown,
        to: FileKey,
    },
}

impl FileChange {
    pub fn path(&self) -> &FileKey {
        match self {
            Self::New { path, .. }
            | Self::Exchange { path, .. }
            | Self::Remove { path, .. }
            | Self::Move { path, .. } => path,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileEnd {
    /// `came_off`: what the file held at the exchange; it is in the slot now.
    /// `None` for a [`FileChange::Move`] that is one step on the disk.
    /// `now`: what was read back (for a move at the new path); `None` when a
    /// program can still write into the page, so that only a later look counts.
    Changed {
        came_off: Option<Shown>,
        now: Option<DiskSeen>,
    },
    /// [`FileChange::New`] or [`FileChange::Move`] found a file at the path
    /// that has to be free, or
    /// [`FileChange::Exchange`] found none. Nothing was changed.
    NotNew,
    /// Not one step was done on the disk.
    NotStarted(Failure),
    NotKnown(Reason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The next try can work: a full disk, a file in use.
    Now(Reason),
    /// No try will work until the user changes something: a read-only path, a
    /// name that is too long.
    Never(Reason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotSeen {
    Stamp(Stamp),
    /// Another name leads to the same file, so a removal would not be the end
    /// of it.
    SecondName(Stamp),
    /// Only while `.holon/` is there, before and after the look; else
    /// `Unreadable`.
    Empty,
    Unreadable(Reason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotEnd {
    /// Nothing is in the slot.
    Removed,
    /// The slot holds another text than the decided one. It stays.
    Changed(Stamp),
    Failed(Reason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    Vault,
    /// Only the files directly in these folders.
    Folders(Vec<String>),
}

/// Paths with a part that begins with a dot are no vault content and are in no
/// listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    pub files: Vec<Listed>,
    /// The time of each folder was the same before its own listing and after
    /// the listing of the last folder, and it was older than one step of the
    /// clock of this disk when its listing began.
    pub still: bool,
    /// Folders that could not be listed. Such a listing proves no file gone:
    /// the file can be in one of them now.
    pub unreadable: Vec<UnreadableFolder>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadableFolder {
    pub folder: String,
    pub reason: Reason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub file: FileKey,
    pub stamp: Stamp,
    pub kind: ListedKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListedKind {
    Page,
    /// A copy that Holon kept.
    KeptCopy,
    /// The conflict file of a program that syncs folders.
    SyncConflict,
    /// The name stands for a file that is not on this disk now.
    Placeholder,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ListError {
    #[error("the folder of the vault is not there, or the folder .holon in it")]
    FolderNotPresent,
    #[error("{0}")]
    Unreadable(Reason),
}

/// The text of a side that lost, saved before the act that takes it away.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptCopy {
    /// The file that the copy lies beside. `None`: the page has no file.
    pub beside: Option<FileKey>,
    pub page: PageId,
    pub text: Arc<str>,
    /// The values that the store has and `text` does not hold. None for the
    /// text of a file.
    pub lost: Vec<RenderLoss>,
}

#[async_trait]
pub trait FilePort: Send + Sync {
    /// Text and stamp from one open file. `Gone` only after a listing of its
    /// folder. A path is there only in the spelling that the listing shows:
    /// each other one (letter case, Unicode form) is `Gone` (ONESPELLING1987).
    async fn read(&self, file: &FileKey) -> DiskSeen;

    async fn list(&self, scope: &Scope) -> Result<Listing, ListError>;

    /// Puts the text into the file and gives back what came off. A save of
    /// another program is never replaced unseen.
    async fn change(&self, change: &FileChange, slot: &SlotName) -> FileEnd;

    /// A new name on the same disk as the page.
    async fn free_slot(&self, file: &FileKey) -> Result<SlotName, Failure>;

    /// `Empty` is a proof: the folder `.holon` was there before and after the
    /// look. Else `Unreadable`.
    async fn look_at_slot(&self, slot: &SlotName) -> SlotSeen;

    /// `Gone` only when the folder `.holon` was there before and after the
    /// read. Else `Unreadable`.
    async fn read_slot(&self, slot: &SlotName) -> DiskSeen;

    /// Reads the slot one more time and removes it only when it still holds
    /// the decided text. `Failed` when the folder `.holon` is not there before
    /// or after: an absent slot is then no proof of a removal.
    async fn remove_slot(&self, slot: &SlotName, decided: &(Stamp, TextHash)) -> SlotEnd;

    /// Returns when the copy is on the disk, with its path. The same text for
    /// the same page makes no second copy.
    async fn keep(&self, copy: &KeptCopy, at: WallTime) -> Result<FileKey, Reason>;
}
