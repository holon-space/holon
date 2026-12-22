//! What the core needs from a file format and from the text merge. All of it is
//! pure: the same input gives the same result.

use std::collections::BTreeSet;
use std::sync::Arc;

use holon_api::Rendered;

use crate::store_port::StoredBlock;
use crate::types::FileKey;
use crate::types::LineId;
use crate::types::PageId;
use crate::types::Reason;

/// The version of parser and renderer. Another version reads the same file in
/// another way, so a file at rest is compared again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatVersion(pub String);

/// The page of a file.
#[derive(Debug, Clone, PartialEq)]
pub struct Parsed {
    /// The page id that the text names.
    pub page: Option<PageId>,
    /// The page first, then every line in the order of the file, each with its
    /// place. Properties that only tell the position are left out.
    pub blocks: Vec<StoredBlock>,
    /// The blocks that have no id in the text. Their id in `blocks` is made
    /// from the place in the file and is good for this value only.
    pub without_id: BTreeSet<LineId>,
}

/// What follows from the text of a file and is no line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Follows {
    /// The file declares rows of a typed table.
    pub rows: bool,
    pub images: bool,
}

pub trait Format: Send + Sync {
    fn version(&self) -> FormatVersion;

    /// False for a format that Holon only reads.
    fn writes(&self, file: &FileKey) -> bool;

    fn parse(&self, file: &FileKey, text: &str) -> Result<Parsed, Reason>;

    /// The whole text of the file. `blocks` as in [`Parsed`], each with its id.
    /// The losses name each value that the text does not hold.
    fn render(&self, file: &FileKey, blocks: &[StoredBlock]) -> Result<Rendered, Reason>;

    fn follows(&self, file: &FileKey, text: &str) -> Follows;

    /// True for a property that only `parse` writes. Those of one line describe
    /// the form of one text together; none is a value that the user sets.
    fn is_layout(&self, property: &str) -> bool;

    /// The path of the file of a page: the titles of the pages above it from
    /// the top, then its own.
    fn page_file(&self, titles: &[&str]) -> Result<FileKey, Reason>;

    /// Two paths that are the same file on some disk have the same key.
    fn collision_key(&self, file: &FileKey) -> String;

    /// The page as Holon ships it. A page that still looks like this has no
    /// file.
    fn shipped(&self, page: &PageId) -> Option<Arc<str>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeEnd {
    Merged(String),
    /// The edits are too large, and nothing was merged.
    TooLarge,
}

pub trait Merge: Send + Sync {
    /// Called only when both sides differ from `base` and from each other.
    fn merge(&self, base: &str, file: &str, store: &str) -> MergeEnd;
}
