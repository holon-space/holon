//! [`HomeAuthority`] over the block store: the ancestor walk that finds the
//! document of a block.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering as AtomicOrdering;

use anyhow::Result;
use async_trait::async_trait;
use holon_api::EntityUri;
use holon_api::live_data::home_by::HomeAuthority;
use holon_api::live_data::home_by::Placement;
use holon_filesystem::BlockReader;
use holon_filesystem::BlockRowMemo;
use holon_filesystem::MemoSeam;
use holon_filesystem::nearest_page_ancestor;

/// Everything that one question has already asked the authority. Its owner
/// drops it before anything is written, so no entry can go stale.
#[derive(Default)]
pub struct HomeBurstMemo {
    /// Authoritative rows, shared with every parent-chain walk.
    rows: BlockRowMemo,
    /// Resolved owning document per id — the shared ancestor suffix of every
    /// sibling walk in the burst.
    docs: BTreeMap<EntityUri, DocHome>,
}

impl HomeBurstMemo {
    /// A memo whose staleness seams are armed explicitly rather than from the
    /// environment. Test-only: production reads the environment, where both
    /// halves are off.
    pub fn with_seam(seam: MemoSeam) -> Self {
        Self {
            rows: BlockRowMemo::with_seam(seam),
            ..Default::default()
        }
    }

    fn dual_read(&self) -> bool {
        self.rows.seam().dual_read
    }
}

/// Fail loud when a memo hit disagrees with a read issued beside it. Reached
/// only under the test-only dual-read seam.
fn agree<T: PartialEq + std::fmt::Debug>(
    what: &str,
    key: &EntityUri,
    memo: &T,
    live: &T,
) -> Result<()> {
    if memo != live {
        anyhow::bail!(
            "burst memo served a stale {what} for {key}: memo says {memo:?}, the authority says \
             {live:?} — a write landed inside a burst the memo assumes is read-only"
        );
    }
    Ok(())
}

/// The document a block belongs to, or which kind of absence stands in its
/// place.
///
/// The two absences are NOT interchangeable, and one value for both is what let
/// an ordinary top-level block trigger the same vault-wide recovery as a
/// corrupt parent chain. Both remain keys like any other, so blocks sharing an
/// absence group together and retract correctly instead of vanishing.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DocHome {
    Resolved(EntityUri),
    /// No document owns the block: its chain reaches the root sentinel with no
    /// `Page` above it. It appears in no file, so no routing applies to it.
    Untracked,
    /// A document may own the block, but the walk could not reach one. The
    /// routing is MISSING, which is what the bulk recovery pass converges — and
    /// that pass costs a re-render of every tracked file, so the payload
    /// carries WHY all the way to the disclosure. Without it the log names a
    /// symptom every break shares and none of the three repairs they need.
    Unresolvable(UnresolvedHome),
}

/// Why no document could be named for a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum UnresolvedHome {
    /// The parent-chain walk broke.
    Walk(holon_filesystem::PageWalkBreak),
    /// The walk found no row for the id it started from, on a path that had
    /// just read that row: [`BlockHomeAuthority::locate`] reads it before it
    /// walks. A walk started from an ANCESTOR reports
    /// [`holon_filesystem::PageWalkBreak::ChainLeftTheStore`] instead, so what
    /// is left here is a burst that lost a row it held — a defect in the burst,
    /// not a condition in the vault.
    StartAbsent,
}

impl std::fmt::Display for UnresolvedHome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UnresolvedHome::Walk(break_) => write!(f, "{break_}"),
            UnresolvedHome::StartAbsent => {
                f.write_str("the authority no longer holds the row the walk started from")
            }
        }
    }
}

impl DocHome {
    /// The home the walk's answer names.
    pub fn from_walk(ancestor: holon_filesystem::PageAncestor) -> Self {
        match ancestor {
            holon_filesystem::PageAncestor::Page(page) => DocHome::Resolved(page.id),
            holon_filesystem::PageAncestor::NoOwner => DocHome::Untracked,
            holon_filesystem::PageAncestor::StartAbsent => {
                DocHome::Unresolvable(UnresolvedHome::StartAbsent)
            }
            holon_filesystem::PageAncestor::Broken(why) => {
                DocHome::Unresolvable(UnresolvedHome::Walk(why))
            }
        }
    }
}

pub struct BlockHomeAuthority {
    reader: Arc<dyn BlockReader>,
    /// Counts authoritative point reads, so a test can bound them.
    locate_reads: Arc<AtomicU64>,
}

impl BlockHomeAuthority {
    pub fn new(reader: Arc<dyn BlockReader>) -> Self {
        Self {
            reader,
            locate_reads: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Number of authoritative point reads issued so far.
    pub fn locate_reads(&self) -> u64 {
        self.locate_reads.load(AtomicOrdering::Relaxed)
    }

    pub fn reset_locate_reads(&self) {
        self.locate_reads.store(0, AtomicOrdering::Relaxed);
    }

    /// The document that owns `id`: the nearest `Page` at or above it. A page
    /// is its own document — the walk starts at the block itself, which is what
    /// makes a page-ness toggle observable as a document change on the toggled
    /// block.
    ///
    /// The walk shares the burst's row memo, so a caller that already fetched
    /// `id` does not pay for it twice and sibling walks split the cost of the
    /// ancestor suffix they have in common.
    #[tracing::instrument(skip_all, name = "home.resolve_doc")]
    async fn resolve_doc(&self, id: &EntityUri, memo: &mut HomeBurstMemo) -> Result<DocHome> {
        if let Some(hit) = memo.docs.get(id).cloned() {
            if memo.dual_read() {
                // Re-walk against a memo of its own: a walk sharing the burst's
                // rows would re-derive the same wrong answer from the same
                // wrong row and agree with itself.
                let live = self
                    .walk_doc(id, &mut BlockRowMemo::with_seam(MemoSeam::default()), None)
                    .await?;
                agree("resolve_doc", id, &hit, &live)?;
            }
            return Ok(hit);
        }
        let doc = self
            .walk_doc(id, &mut memo.rows, Some(&self.locate_reads))
            .await?;
        memo.docs.insert(id.clone(), doc.clone());
        Ok(doc)
    }

    async fn walk_doc(
        &self,
        id: &EntityUri,
        rows: &mut BlockRowMemo,
        reads: Option<&AtomicU64>,
    ) -> Result<DocHome> {
        Ok(DocHome::from_walk(
            nearest_page_ancestor(self.reader.as_ref(), id, rows, reads).await?,
        ))
    }
}

#[async_trait]
impl HomeAuthority<DocHome> for BlockHomeAuthority {
    type Memo = HomeBurstMemo;

    #[tracing::instrument(skip_all, name = "home.locate")]
    async fn locate(
        &self,
        id: &str,
        memo: &mut HomeBurstMemo,
    ) -> Result<Option<Placement<DocHome>>> {
        let uri = EntityUri::parse(id)?;
        let Some(block) = memo
            .rows
            .get(self.reader.as_ref(), &uri, Some(&self.locate_reads))
            .await?
        else {
            return Ok(None);
        };
        // `no_parent` is the tree's root sentinel.
        let parent = if block.parent_id == EntityUri::no_parent() {
            None
        } else {
            Some(block.parent_id.as_str().to_string())
        };
        // The walk below starts at the row just read, which the memo now
        // holds.
        let doc = self.resolve_doc(&uri, memo).await?;
        Ok(Some(Placement { doc, parent }))
    }
}
