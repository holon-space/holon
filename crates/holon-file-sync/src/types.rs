//! The names and values that all parts of the core share.

use std::sync::Arc;
use std::time::Duration;

use holon_api::EntityUri;

/// The block that is a page.
pub type PageId = EntityUri;
/// A block below a page.
pub type LineId = EntityUri;

/// The real path of a file inside the vault, with `/` between its parts.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileKey(String);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0:?} is no path inside the vault")]
pub struct NotInVault(pub String);

impl FileKey {
    pub fn parse(path: &str) -> Result<Self, NotInVault> {
        let inside = path
            .split('/')
            .all(|part| !matches!(part, "" | "." | "..") && !part.contains('\0'));
        if inside {
            Ok(Self(path.to_string()))
        } else {
            Err(NotInVault(path.to_string()))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The folder of the file; empty for a file directly in the vault.
    pub fn folder(&self) -> &str {
        self.0.rsplit_once('/').map_or("", |(folder, _)| folder)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TextHash(pub [u8; 32]);

impl TextHash {
    pub fn of(text: &str) -> Self {
        Self(*blake3::hash(text.as_bytes()).as_bytes())
    }
}

/// What the disk says about a file without its text. Equal stamps do not prove
/// equal texts: a program can write a text of the same length in the same
/// moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Stamp {
    pub modified_ns: i128,
    pub size: u64,
    pub inode: u64,
}

/// A text with the stamp of the open file that it was read from.
#[derive(Debug, Clone)]
pub struct Shown {
    pub text: Arc<str>,
    pub stamp: Stamp,
    /// The text was read less than one step of the clock of its disk after its
    /// save, so a later text can have the same stamp.
    pub young: bool,
}

/// The same save of the same text, whenever it was read.
impl PartialEq for Shown {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text && self.stamp == other.stamp
    }
}

impl Eq for Shown {}

impl Shown {
    /// A file with this stamp still has this text. `None`: no stamp proves it.
    pub fn proof(&self) -> Option<Stamp> {
        let is_sure = planted_faults::fault!(
            "holon-file-sync::a-text-that-was-read-just-after-its-save-counts-as-known",
            !self.young,
            true
        );
        is_sure.then_some(self.stamp)
    }

    /// `read` was at this path before. It stays when this text is older: the
    /// time of the save gives the order.
    pub fn ends(&self, read: &Shown) -> bool {
        self.text == read.text || self.is_later_than(read)
    }

    pub fn is_later_than(&self, read: &Shown) -> bool {
        read.stamp == self.stamp || read.stamp.modified_ns < self.stamp.modified_ns
    }

    /// A look read this text in the middle of the save of `whole`. When the two
    /// name different pages, only the id was cut and no word is lost.
    pub(crate) fn is_first_part_of(&self, whole: &Shown) -> bool {
        planted_faults::fault!(
            "holon-file-sync::the-first-part-of-a-save-that-was-read-makes-a-page",
            whole.text.starts_with(&*self.text),
            false
        )
    }
}

/// Milliseconds since 1970, UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WallTime(pub i64);

/// The clock that stops while the device sleeps, from the start of the process.
pub type Awake = Duration;

/// The number of a change in one document of the store. A higher number is a
/// later change; the numbers begin again with each start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChangeNo(pub u64);

/// Why something did not work, in words for the user.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Reason(pub String);

/// Nobody could read what is there, so a page that went can still be there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnreadPlace {
    File(FileKey),
    /// Its path in the vault; empty: the folder of the vault.
    Folder(String),
    /// A git or jj operation seems to run: this is its lock file, with the path
    /// that [`crate::file_port::Listing::switch_runs`] has.
    LockFile(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Until each file of the first listing had its first look.
    Start,
    Running,
    /// Nothing new is taken in; what is owed to the disk still goes out.
    Stopping,
}
