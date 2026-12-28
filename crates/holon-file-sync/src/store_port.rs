//! The store as the core sees it: one snapshot to decide on, and one change
//! that lands only while the store still holds what it was decided on.

use std::collections::BTreeMap;

use async_trait::async_trait;
use holon_api::BlockWriteField;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::block::Block;

use crate::types::ChangeNo;
use crate::types::LineId;
use crate::types::PageId;
use crate::types::Reason;
use crate::types::TextHash;

/// The document of the store that holds a block. A shared page has its own
/// document; no commit covers two of them.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StoreDoc {
    Global,
    /// The pages that Holon ships.
    Layout,
    Share(String),
}

/// Where a block stands: directly after `after`, or first below `parent`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Place {
    pub parent: EntityUri,
    pub after: Option<EntityUri>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StoredBlock {
    pub block: Block,
    pub place: Place,
}

/// A state of the store that a later start can ask about. Only the port reads
/// what is in it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StoreVersion(pub String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WantedLine {
    pub line: LineId,
    /// The record that [`Wants::known`] comes from has the line in its base or
    /// in the text of its open write.
    /// Only such a line can be [`LineNow::Deleted`].
    pub in_base: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Wants {
    pub pages: Vec<PageId>,
    pub lines: Vec<WantedLine>,
    /// The version of the record, or of the slot whose text is taken in, to be
    /// compared with the store.
    pub known: Option<StoreVersion>,
}

/// One snapshot. `pages` has one entry for each wanted page, in the order in
/// which they were asked for; `lines` has one for each wanted line.
#[derive(Debug, Clone, PartialEq)]
pub struct StoreView {
    pub pages: Vec<PageView>,
    pub lines: BTreeMap<LineId, LineNow>,
    pub version: StoreVersion,
    /// Each document that `version` names, with the number of the last change
    /// that the view holds of it, or of a later one. Never empty: a view that
    /// finds no page names the global document.
    pub holds: Vec<(StoreDoc, ChangeNo)>,
    /// The store has a page with a document of its own, also when `holds` does
    /// not name it.
    pub has_shares: bool,
    /// The store does not contain [`Wants::known`]: it is older, or it is
    /// another store.
    pub older_than_known: bool,
}

/// A page, or the mount of a shared page, directly below a block of another
/// page. Its content is not in the file of that page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageBelow {
    pub page: PageId,
    pub place: Place,
}

/// One page in a [`StoreView`]. Only `Absent` says that the store has no such
/// page. A block without the page mark that has a page above it is a line:
/// `Absent`; [`Wants::lines`] tells where it is. A block with no page above it
/// has no other file, so it is `Loaded` with or without the mark.
// Nearly every page is `Loaded`, so a box would save nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum PageView {
    Loaded {
        doc: StoreDoc,
        /// Where a shared page is mounted in the global document; `None` for a
        /// page of another document.
        mount: Option<Place>,
        /// The blocks above the page, from the top.
        above: Vec<Block>,
        /// The page first, then every block below it in document order. A page
        /// below it is no part of it.
        blocks: Vec<StoredBlock>,
        /// Every page directly below one of `blocks`, in document order.
        below: Vec<PageBelow>,
    },
    NotLoaded,
    OrderNotKnown,
    /// Nobody can read a value of `block`, which stands on this page or is a
    /// page directly below one of its lines.
    Damaged {
        block: EntityUri,
        why: String,
    },
    Absent,
}

/// Where a line is, and why it is not on its page. Only `Deleted`, `Elsewhere`
/// and a `NotReachable` line at the root let a line leave a file. The last
/// one only when the store has each word of the file's line.
#[derive(Debug, Clone, PartialEq)]
pub enum LineNow {
    /// On one of the wanted pages.
    Here(Box<StoredBlock>),
    Elsewhere {
        page: PageId,
        block: Box<StoredBlock>,
    },
    /// The line is [`WantedLine::in_base`], the store contains
    /// [`Wants::known`], every document that can hold the line is loaded, and
    /// it lives in none. A shared page that was mounted already in `known`
    /// cannot hold it.
    Deleted,
    /// Not in the store, and nothing proves that it was deleted.
    NotHeld,
    /// In the store, but below no page. At the root itself (no parent) it is in
    /// Holon's own storage: somebody moved it out of its file.
    NotReachable(Box<StoredBlock>),
    NotLoaded,
}

/// One value the core decided on.
#[derive(Debug, Clone, PartialEq)]
pub enum Expect {
    Field {
        block: EntityUri,
        field: BlockWriteField,
        /// `None`: the block does not have the field. The form is the one of
        /// [`BlockWrite::SetField`].
        value: Option<Value>,
    },
    Place {
        block: EntityUri,
        place: Place,
    },
    /// No live block of this document has this id.
    Absent(EntityUri),
    /// The first block and everything below it, exactly.
    Subtree {
        blocks: Vec<StoredBlock>,
        /// The pages directly below one of `blocks`, without their content.
        pages: Vec<PageBelow>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum BlockWrite {
    /// `block.parent_id` is `place.parent`.
    Create {
        block: Box<StoredBlock>,
        /// Set for a line that comes from another document.
        moved_from: Option<MovedFrom>,
    },
    SetField {
        block: EntityUri,
        field: BlockWriteField,
        /// `None` removes the field. A list (tags, `requires`,
        /// `advice_suppressed`, `contributes_to`) is a [`Value::Array`] of
        /// strings, a flag (`collapsed`, `widget_only`) a [`Value::Boolean`].
        value: Option<Value>,
    },
    Move {
        block: EntityUri,
        place: Place,
    },
    /// Removes the block and everything below it. A page below it is moved
    /// away before, in the same change.
    Delete(EntityUri),
}

/// The store keeps this with the new line and shows it in no file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovedFrom {
    pub old: LineId,
    pub doc: StoreDoc,
    /// The texts that were copied: the line and each line below it.
    pub copied: BTreeMap<LineId, TextHash>,
}

/// The writes go to one document in one commit. An expected value may lie in
/// another document: the mount of a shared page is in the global one.
#[derive(Debug, Clone, PartialEq)]
pub struct StoreChange {
    pub doc: StoreDoc,
    pub expects: Vec<(StoreDoc, Expect)>,
    pub writes: Vec<BlockWrite>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Applied {
    /// Every write is in the store, in one commit. The change has this number
    /// or a lower one. A change that changes nothing can keep the number.
    /// [`StorePort::save`] says when it is on the disk.
    Done(ChangeNo),
    /// These blocks do not have their expected value, or a write needs them as
    /// its target, parent or neighbour and they are not there. Nothing was
    /// written. It can also name a block of which another field changed.
    Stale(Vec<EntityUri>),
    /// This change can not land in any state of the store. Nothing was written.
    Never(StoreRefusal),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StoreRefusal {
    #[error("{0} would stand below itself")]
    Cycle(EntityUri),
    #[error("the place of {block} is in another document than the change")]
    AcrossDocuments { block: EntityUri },
    #[error("the store holds no document {0:?}")]
    NoSuchDocument(StoreDoc),
    #[error("the page {page} is below {deleted}, which would go")]
    PageBelow { deleted: EntityUri, page: PageId },
    /// The document of a shared block holds that block alone at its top.
    #[error("{0} would stand beside a shared block")]
    BesideSharedBlock(EntityUri),
    /// The page of a shared block: the store makes its row from the mount.
    #[error("{0} is the page of a shared block, and no write changes it")]
    ContainerRow(EntityUri),
    /// `top`: the page with which the share begins on this device. It goes by
    /// leaving the share.
    #[error("the page {page} is shared, and only its deletion in Holon takes it from everybody")]
    SharedPage { page: PageId, top: PageId },
    /// `field` is the name of a field or of a property.
    #[error("the store cannot hold this value of {field} in {block}: {why}")]
    NoValue {
        block: EntityUri,
        field: String,
        why: String,
    },
}

/// The end of the call is not known: the change is in the store or it is not.
/// The core reads the store again.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the end of the store call is not known: {0}")]
pub struct EndNotKnown(pub String);

/// What an old line holds after it moved to another document.
#[derive(Debug, Clone, PartialEq)]
pub struct OldLine {
    pub old: LineId,
    /// Also when it is deleted. Its `parent_id` says nothing: a store can lose
    /// the place of a deleted line. `None`: the document is not on this device,
    /// or it does not know the line.
    pub line: Option<Block>,
    /// All that is below the line, also when it is deleted.
    pub below: Vec<StoredBlock>,
    pub alive: bool,
}

/// Decides while no other writer can reach the store. `None`: no change. It
/// must not wait for anything.
pub type DecideUnderLock = Box<dyn FnOnce(&StoreView) -> Option<StoreChange> + Send>;

#[async_trait]
pub trait StorePort: Send + Sync {
    async fn view(&self, wants: &Wants) -> Result<StoreView, EndNotKnown>;

    /// All expected values are compared, and all writes are proven possible,
    /// before the first write.
    async fn apply(&self, change: StoreChange) -> Result<Applied, EndNotKnown>;

    /// Reads, decides and applies in one piece, so that typing without a pause
    /// cannot hold back an outside edit. `None`: `decide` gave no change.
    async fn apply_decided(
        &self,
        wants: &Wants,
        decide: DecideUnderLock,
    ) -> Result<Option<Applied>, EndNotKnown>;

    /// Returns when the document is on the disk, with the number of its last
    /// saved change. The saves of one document land in the order of their
    /// starts, and each holds every change from before its start. A save that
    /// ended with an error can have landed.
    async fn save(&self, doc: &StoreDoc) -> Result<ChangeNo, Reason>;

    /// One entry for each of `moved`, in their order.
    async fn old_lines(&self, moved: &[MovedFrom]) -> Result<Vec<OldLine>, EndNotKnown>;
}
