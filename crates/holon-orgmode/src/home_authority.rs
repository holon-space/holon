//! Production [`HomeAuthority`] over the block-store seams.
//!
//! `home_by`'s accumulator is derived from authority reads rather than from
//! feed values, because the feed lags. This adapter supplies those reads from
//! the same seams the write-back layer already uses: [`BlockReader`] for the
//! ancestor walk that resolves a block's owning document, and [`BlockOrdering`]
//! for sibling order. Nothing here reads `sort_key` — order is expressed as
//! ordered id lists, so ADR 0005 stands.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering as AtomicOrdering;

use anyhow::Result;
use async_trait::async_trait;
use holon_api::EntityUri;
use holon_api::block::Block;
use holon_api::live_data::home_by::HomeAuthority;
use holon_api::live_data::home_by::Placement;
use holon_core::block_ordering::BlockOrdering;
use holon_filesystem::BlockReader;
use holon_filesystem::BlockRowMemo;
use holon_filesystem::MemoSeam;
use holon_filesystem::nearest_page_ancestor;
use tracing::Instrument;

/// Everything one `home_by` fold burst has already asked the authority.
///
/// The fold writes to nothing these reads touch, so no entry can go stale
/// while the burst runs; the combinator owns this value on its own stack and
/// drops it at the burst boundary, which is what makes that argument
/// structural instead of a rule someone has to remember.
///
/// `doc_block_topology` is deliberately absent: it is the oracle the
/// write-back completeness gate audits the fold WITH, and an oracle served
/// from the thing it audits proves nothing.
#[derive(Default)]
pub struct HomeBurstMemo {
    /// Authoritative rows, shared with every parent-chain walk.
    rows: BlockRowMemo,
    /// `parent -> ordered children`. Also serves the `subtree_of` BFS.
    children: BTreeMap<EntityUri, Vec<EntityUri>>,
    prev_sibling: BTreeMap<EntityUri, Option<EntityUri>>,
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
    /// [`BlockHomeAuthority::locate_batch`]'s own top-down pass named no home
    /// for a block it resolved the parentage of — a defect in that pass, not in
    /// the block's parentage.
    BatchPassGap,
}

impl std::fmt::Display for UnresolvedHome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UnresolvedHome::Walk(break_) => write!(f, "{break_}"),
            UnresolvedHome::StartAbsent => {
                f.write_str("the authority no longer holds the row the walk started from")
            }
            UnresolvedHome::BatchPassGap => {
                f.write_str("the batch home pass covered no home for it")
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
    ordering: Arc<dyn BlockOrdering>,
    /// Counts authoritative point reads, so a benchmark can attribute the
    /// O(subtree) fan-out cost of a cross-document reparent.
    locate_reads: Arc<AtomicU64>,
    provenance: Option<ProvenanceLookup>,
}

/// Names the interactions that wrote a block, so this authority's reads can be
/// billed to them. Supplied by the composition root off the block feed; a
/// container without one (tests, the no-feed wiring) simply bills nothing.
pub type ProvenanceLookup = Arc<dyn Fn(&str) -> Vec<holon_api::BatchTraceContext> + Send + Sync>;

/// Open one authority-read span, billed to whoever wrote the block it reads.
///
/// Attribution has to REPLACE the ambient parent, which on the write-back
/// resolver task is the process boot — hence `parent: None`. With nothing to
/// bill, the span keeps its ambient parent instead: a missing parent is worse
/// than a boring one.
macro_rules! billed_span {
    ($self:expr, $name:literal, $id:expr) => {{
        let contexts =
            holon_api::BatchTraceContext::resolve_all(&$self.origins_for($id));
        if contexts.is_empty() {
            tracing::info_span!($name)
        } else {
            let span = tracing::info_span!(parent: None, $name);
            holon_api::BatchTraceContext::attribute(&span, &contexts, $name);
            span
        }
    }};
}

impl BlockHomeAuthority {
    pub fn new(reader: Arc<dyn BlockReader>, ordering: Arc<dyn BlockOrdering>) -> Self {
        Self {
            reader,
            ordering,
            locate_reads: Arc::new(AtomicU64::new(0)),
            provenance: None,
        }
    }

    /// Bill this authority's reads to the interactions the feed recorded for
    /// the blocks it is asked about.
    pub fn with_provenance(mut self, lookup: ProvenanceLookup) -> Self {
        self.provenance = Some(lookup);
        self
    }

    fn origins_for(&self, ids: &[&str]) -> Vec<holon_api::BatchTraceContext> {
        let Some(lookup) = self.provenance.as_ref() else {
            return Vec::new();
        };
        ids.iter().flat_map(|id| lookup(id)).collect()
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

    /// The home of an ANCESTOR id the batch snapshot did not hold.
    ///
    /// [`Self::resolve_doc`] answers `StartAbsent` whenever the store holds no
    /// row for the id it is handed. Here that id is a parent the batch never
    /// read, so the honest reading is that the chain left the STORE — an
    /// ordinary vault condition the recovery pass exists for — and not that a
    /// burst lost a row it was holding.
    async fn resolve_ancestor_doc(
        &self,
        id: &EntityUri,
        memo: &mut HomeBurstMemo,
    ) -> Result<DocHome> {
        let doc = match self.resolve_doc(id, memo).await? {
            DocHome::Unresolvable(UnresolvedHome::StartAbsent) => DocHome::Unresolvable(
                UnresolvedHome::Walk(holon_filesystem::PageWalkBreak::ChainLeftTheStore),
            ),
            other => other,
        };
        // `resolve_doc` memoized its own reading; the burst must not keep an
        // answer this call just corrected.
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

    /// The ordering seam's own answer. No longer on the serving path — it is
    /// the INDEPENDENT oracle the dual-read audits the derived answer against,
    /// which is what keeps that audit from agreeing with itself.
    async fn read_prev_sibling(&self, id: &EntityUri) -> Result<Option<EntityUri>> {
        self.ordering
            .prev_sibling(id)
            .await
            .map_err(|e| anyhow::anyhow!("prev_sibling({id}) failed: {e}"))
    }

    async fn read_children(&self, parent: &EntityUri) -> Result<Vec<EntityUri>> {
        self.ordering
            .children(parent)
            .await
            .map_err(|e| anyhow::anyhow!("children({parent}) failed: {e}"))
    }

    async fn children_uris(
        &self,
        parent: &EntityUri,
        memo: &mut HomeBurstMemo,
    ) -> Result<Vec<EntityUri>> {
        if let Some(hit) = memo.children.get(parent).cloned() {
            if memo.dual_read() {
                let live = self.row_tree_children(parent, memo).await?;
                agree("children", parent, &hit, &live)?;
            }
            return Ok(hit);
        }
        let live = self.row_tree_children(parent, memo).await?;
        memo.children.insert(parent.clone(), live.clone());
        Ok(live)
    }

    /// `parent`'s children as the ROWS name them, in the ordering seam's order.
    ///
    /// `locate` reads parents from the rows, and the fold needs `children_of`
    /// to answer the same tree. The ordering seam differs at a block-share
    /// mount: it lists the shared root in the mount's place and answers the
    /// mount with the root's children, while the rows hang the root under the
    /// mount row.
    async fn row_tree_children(
        &self,
        parent: &EntityUri,
        memo: &mut HomeBurstMemo,
    ) -> Result<Vec<EntityUri>> {
        let mount = match parent.is_block() {
            true => self
                .row(parent, memo)
                .await?
                .filter(|row| row.is_share_mount()),
            false => None,
        };
        let listed = match &mount {
            Some(m) => self.read_children(parent).await.map_err(|e| {
                let stid = m
                    .shared_tree_id()
                    .unwrap_or_else(|| "<mount row without shared-tree-id>".into());
                e.context(format!(
                    "block-share mount {parent} (shared tree {stid}, file \
                     `Shared tree ({stid}).org`): its shared document is not readable"
                ))
            })?,
            None => self.read_children(parent).await?,
        };
        memo.rows
            .prefetch_batch(self.reader.as_ref(), &listed)
            .await?;
        let mut out = Vec::new();
        for k in listed {
            let Some(row) = self.row(&k, memo).await? else {
                // The ordering seam is ahead of the rows; no row disagrees.
                out.push(k);
                continue;
            };
            if row.parent_id == *parent {
                out.push(k);
                continue;
            }
            // A shared root stands in for its mount, a mount's listing names
            // the root's children: lift one level to the block the rows hang
            // under `parent`. Anything else is a row the ordering seam has not
            // caught up with, and the rows do not put it here.
            let lifted = self.row(&row.parent_id, memo).await?;
            if let Some(up) = lifted
                .filter(|up| up.parent_id == *parent && (up.is_share_mount() || mount.is_some()))
            {
                out.push(up.id);
            }
        }
        if let Some(m) = mount.as_ref().filter(|_| out.is_empty()) {
            // A shared LEAF: the mount lists nothing, the root sits in the
            // mount's place under the mount's own parent.
            let around = self.read_children(&m.parent_id).await?;
            memo.rows
                .prefetch_batch(self.reader.as_ref(), &around)
                .await?;
            for k in around {
                if self
                    .row(&k, memo)
                    .await?
                    .is_some_and(|row| row.parent_id == *parent)
                {
                    out.push(k);
                }
            }
        }
        let mut seen = std::collections::HashSet::new();
        out.retain(|k| seen.insert(k.clone()));
        Ok(out)
    }

    async fn row(&self, id: &EntityUri, memo: &mut HomeBurstMemo) -> Result<Option<Block>> {
        memo.rows
            .get(self.reader.as_ref(), id, Some(&self.locate_reads))
            .await
    }

    /// `prev` derived from the two reads the burst already performs: the row
    /// `locate` put in the memo names the parent, and the parent's ordered
    /// children are the same list `children_of` asks for.
    ///
    /// Delegating to [`BlockOrdering::prev_sibling`] instead would re-issue
    /// both statements underneath the memo, where no memoization can reach
    /// them — so a burst carrying N siblings of one parent read that parent's
    /// order N times. Deriving here reads it once per distinct parent.
    async fn derive_prev_sibling(
        &self,
        id: &EntityUri,
        memo: &mut HomeBurstMemo,
    ) -> Result<Option<EntityUri>> {
        let Some(block) = memo
            .rows
            .get(self.reader.as_ref(), id, Some(&self.locate_reads))
            .await?
        else {
            anyhow::bail!("prev_sibling({id}): the authority does not hold that block");
        };
        // The root sentinel is not a parent: a block directly under it has no
        // sibling order at all.
        if !block.parent_id.is_block() {
            return Ok(None);
        }
        let siblings = self.children_uris(&block.parent_id, memo).await?;
        let Some(pos) = siblings.iter().position(|s| s == id) else {
            return Ok(None);
        };
        Ok(pos.checked_sub(1).map(|i| siblings[i].clone()))
    }
}

#[async_trait]
impl HomeAuthority<DocHome> for BlockHomeAuthority {
    type Memo = HomeBurstMemo;

    async fn locate(
        &self,
        id: &str,
        memo: &mut HomeBurstMemo,
    ) -> Result<Option<Placement<DocHome>>> {
        let span = billed_span!(self, "home.locate", &[id]);
        async move {
            let uri = EntityUri::parse(id)?;
            let Some(block) = memo
                .rows
                .get(self.reader.as_ref(), &uri, Some(&self.locate_reads))
                .await?
            else {
                return Ok(None);
            };
            // `no_parent` is the tree's root sentinel, expressed to the
            // combinator as "no parent" so the root group is keyed uniformly
            // with `None`.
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
        .instrument(span)
        .await
    }

    #[tracing::instrument(skip_all, name = "home.children_of")]
    async fn children_of(
        &self,
        parent: Option<&str>,
        memo: &mut HomeBurstMemo,
    ) -> Result<Vec<String>> {
        let parent_uri = match parent {
            Some(p) => EntityUri::parse(p)?,
            None => EntityUri::no_parent(),
        };
        let kids = self.children_uris(&parent_uri, memo).await?;
        Ok(kids.into_iter().map(|k| k.as_str().to_string()).collect())
    }

    async fn prev_sibling(&self, id: &str, memo: &mut HomeBurstMemo) -> Result<Option<String>> {
        let span = billed_span!(self, "home.prev_sibling", &[id]);
        async move {
            let uri = EntityUri::parse(id)?;
            if let Some(hit) = memo.prev_sibling.get(&uri).cloned() {
                if memo.dual_read() {
                    agree(
                        "prev_sibling",
                        &uri,
                        &hit,
                        &self.read_prev_sibling(&uri).await?,
                    )?;
                }
                return Ok(hit.map(|p| p.as_str().to_string()));
            }
            let prev = self.derive_prev_sibling(&uri, memo).await?;
            memo.prev_sibling.insert(uri, prev.clone());
            Ok(prev.map(|p| p.as_str().to_string()))
        }
        .instrument(span)
        .await
    }

    #[tracing::instrument(skip_all, name = "home.subtree_of")]
    async fn subtree_of(&self, id: &str, memo: &mut HomeBurstMemo) -> Result<Vec<String>> {
        // Breadth-first over `children`, which is the only ordered-descendant
        // read the seams expose. This is the O(subtree) cost a cross-document
        // reparent pays; see `reparent_fanout_cost` for the measurement.
        let root = EntityUri::parse(id)?;
        let mut out = Vec::new();
        let mut frontier = vec![root];
        while let Some(node) = frontier.pop() {
            for k in self.children_uris(&node, memo).await? {
                out.push(k.as_str().to_string());
                frontier.push(k);
            }
        }
        Ok(out)
    }

    /// Amortized snapshot placement: one `children` read per distinct parent
    /// for order, and a single top-down pass carrying the nearest enclosing
    /// page down for documents, so an ancestor walk is never repeated.
    ///
    /// The default would issue two point reads per block, which at cold-boot
    /// scale is the per-block boot work already known to destabilise startup.
    #[tracing::instrument(skip_all, name = "home.locate_batch")]
    async fn locate_batch(
        &self,
        ids: &[String],
        memo: &mut HomeBurstMemo,
    ) -> Result<BTreeMap<String, Placement<DocHome>>> {
        // One read per block for its own row (parent + page-ness); the ancestor
        // walk is then replaced by the top-down pass below.
        let mut parent_of: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut is_page: BTreeMap<String, bool> = BTreeMap::new();
        for id in ids {
            let uri = EntityUri::parse(id)?;
            let Some(block) = memo
                .rows
                .get(self.reader.as_ref(), &uri, Some(&self.locate_reads))
                .await?
            else {
                continue;
            };
            let parent = if block.parent_id == EntityUri::no_parent() {
                None
            } else {
                Some(block.parent_id.as_str().to_string())
            };
            parent_of.insert(id.clone(), parent);
            is_page.insert(id.clone(), block.is_page());
        }

        // Resolve each block's document by memoized upward walk over the
        // in-memory parent map. Blocks whose chain leaves the snapshot fall
        // back to an authoritative walk.
        let mut doc_of: BTreeMap<String, DocHome> = BTreeMap::new();
        for id in parent_of.keys() {
            if doc_of.contains_key(id) {
                continue;
            }
            let mut chain: Vec<String> = Vec::new();
            let mut cur = id.clone();
            let resolved = loop {
                if let Some(d) = doc_of.get(&cur) {
                    break d.clone();
                }
                if is_page.get(&cur).copied().unwrap_or(false) {
                    break DocHome::Resolved(EntityUri::parse(&cur)?);
                }
                let Some(parent) = parent_of.get(&cur) else {
                    // Chain left the snapshot — pay one authoritative walk.
                    // Every key of `parent_of` is present in it, so the first
                    // iteration never lands here: `cur` is always an ancestor
                    // the batch did not read, which is what lets the walk's
                    // "no row" answer be read as a broken CHAIN.
                    debug_assert!(
                        !chain.is_empty(),
                        "locate_batch walked authoritatively from {cur}, an id it holds a row \
                         for — the answer would be misclassified as a chain break"
                    );
                    break self
                        .resolve_ancestor_doc(&EntityUri::parse(&cur)?, memo)
                        .await?;
                };
                // The root sentinel, with no `Page` seen on the way up: the
                // chain is intact and names no owner.
                let Some(parent) = parent.clone() else {
                    break DocHome::Untracked;
                };
                chain.push(cur);
                cur = parent;
            };
            doc_of.insert(cur, resolved.clone());
            for c in chain {
                doc_of.insert(c, resolved.clone());
            }
        }

        // The top-down pass resolved the same documents an ancestor walk would,
        // so the rest of the burst reads them from here instead of re-walking.
        for (id, doc) in &doc_of {
            memo.docs.insert(EntityUri::parse(id)?, doc.clone());
        }

        let mut out = BTreeMap::new();
        for (id, parent) in parent_of {
            // The pass above resolves every key of `parent_of`, so a miss is a
            // defect in that pass, never a block with no home. Answering
            // "unresolvable" recovers through the bulk pass instead of quietly
            // homing the block nowhere.
            let doc = doc_of.get(&id).cloned().unwrap_or_else(|| {
                tracing::error!(
                    "[OrgMode] locate_batch resolved no home for {id}, which its own top-down \
                     pass should have covered — recovering through the bulk pass"
                );
                DocHome::Unresolvable(UnresolvedHome::BatchPassGap)
            });
            out.insert(id, Placement { doc, parent });
        }
        Ok(out)
    }
}
