//! Ports of the vault layers to the store.
//!
//! Ports through which the vault layers read blocks, pages and images. No
//! concrete store (Loro, Turso, in-memory) is named here; the wiring crates
//! implement them. The ports of the file sync itself are in `holon-file-sync`.

use std::path::Path;
use std::path::PathBuf;

use anyhow::Result;
use async_trait::async_trait;
use holon_api::EntityUri;
use holon_api::block::Block;

/// Read-only access to blocks, organized by document.
///
/// The org crate uses this to render blocks → org text without knowing
/// how blocks are stored (Loro, in-memory, SQL, etc.).
#[async_trait]
pub trait BlockReader: Send + Sync {
    /// Get all blocks for a document by its ID.
    ///
    /// # Ordering guarantee: WITHIN-PARENT relative order ONLY
    ///
    /// The returned `Vec` is a **set with within-parent relative order**, NOT a
    /// document sequence. Treating consecutive elements as adjacent in the
    /// document is a bug — group by [`Block::parent_id`] first.
    ///
    /// The two implementations legitimately disagree on the overall sequence,
    /// and both satisfy this contract:
    /// - `LoroBlockReader::collect_subtree` — pre-order DFS, so its sequence
    ///   *is* document order (incidentally, not by contract).
    /// - `CacheBlockReader` (Turso) — `ORDER BY sort_key, id`, a GLOBAL sort.
    ///   Fractional indices are minted **per sibling group**, so every group
    ///   restarts at the same low key, rows from different parents tie, and the
    ///   `id` tiebreak interleaves them. A depth-2 grandchild can sort ahead of
    ///   its own grandparent's siblings.
    ///
    /// This is safe because the only consumer that reads order — the org
    /// renderer (`render_entitys`) — re-nests by `parent_id` and reads just the
    /// within-parent order, which both impls preserve. Rendering is
    /// byte-identical from either sequence (proven by
    /// `holon-org-format/tests/get_blocks_flat_order_is_not_document_order.
    /// rs`).
    ///
    /// Per ADR 0005 the canonical order authority is
    /// `BlockOrdering::children`; `sort_key` is a storage encoding chosen by
    /// one adapter and is not a cross-parent ordering key.
    async fn get_blocks(&self, doc_id: &EntityUri) -> Result<Vec<Block>>;

    /// Authoritative single-block point read, fully edge-hydrated
    /// (`tags`/`requires`/`advice_suppressed`). Reads the **write-authority**
    /// store — `block_raw` under Turso, the Loro tree under Loro — NOT the
    /// lagging `block` matview, and NOT the doc-scoped recursive-CTE walk. An
    /// O(1) indexed lookup.
    ///
    /// Returns `None` if the id is absent.
    async fn get_block_authoritative(&self, id: &EntityUri) -> Result<Option<Block>>;

    /// Phase 5 keystone: wait until the convergent block feed
    /// (`LiveData<Block>`, the `block` matview CDC stream) contains every id in
    /// `block_ids`. Returns `true` if all are present before `timeout_ms`,
    /// `false` on timeout.
    ///
    /// This replaced the `event_acks` watermark wait
    /// (`wait_for_cache_caught_up`): that wait was only a *timestamp proxy*
    /// for "the projection that produced these blocks has landed", whereas
    /// this is a *positional* predicate over the actual rows — it cannot
    /// return before the rows are visible, so it closes the load-bearing
    /// stale-cache re-render race (R1) without the watermark machinery.
    /// Default impl returns `true` for backends without a feed (in-memory
    /// tests).
    async fn wait_for_blocks_in_feed(&self, _: &[String], _: u64) -> bool {
        true
    }
}

/// The page among `blocks` at the position (`parent_id`, `title`): a page
/// under `parent_id` whose title has `title`'s [`holon_api::PageTitleKey`].
/// Two such pages are an error naming both, in id order. Every
/// [`DocumentManager::find_by_parent_and_name`] answers through this.
pub fn page_at_position<'a>(
    blocks: impl IntoIterator<Item = &'a Block>,
    parent_id: &EntityUri,
    title: &str,
) -> Result<Option<Block>> {
    let key = holon_api::PageTitleKey::of(title);
    let mut pages: Vec<&Block> = blocks
        .into_iter()
        .filter(|b| {
            b.parent_id == *parent_id
                && b.is_page()
                && holon_api::PageTitleKey::of(&b.title()) == key
        })
        .collect();
    pages.sort_by(|a, b| a.id.as_str().cmp(b.id.as_str()));
    match pages.as_slice() {
        [] => Ok(None),
        [page] => Ok(Some((*page).clone())),
        [first, second, ..] => anyhow::bail!(
            "two pages under {parent_id} are titled {title:?} up to case, Unicode normalization \
             and spacing: {} ({:?}) and {} ({:?}); a page position holds one page",
            first.id,
            first.title(),
            second.id,
            second.title()
        ),
    }
}

/// CRUD operations on page blocks (blocks tagged `"Page"`).
///
/// Convenience methods (`name_chain`, `find_by_name_chain`,
/// `get_or_create_by_name_chain`) are file-format agnostic — reusable by org,
/// markdown, or any file-based adapter. The "name" of a page is now its title:
/// the first line of `content`.
#[async_trait]
pub trait DocumentManager: Send + Sync {
    /// The page under `parent_id` whose title (first line of content) has
    /// `title`'s [`holon_api::PageTitleKey`]: titles that differ only in
    /// case, Unicode normalization or spacing name one page. Two such pages
    /// under one parent are an error. Answered by [`page_at_position`].
    async fn find_by_parent_and_name(
        &self,
        parent_id: &EntityUri,
        title: &str,
    ) -> Result<Option<Block>>;

    /// Create a new page block.
    async fn create(&self, doc: Block) -> Result<Block>;

    /// Create a page block, FORCING `doc.id` as the page identity — never
    /// substituting a pre-existing same-`(parent, title)` page.
    ///
    /// Used by org ingest when the file carries an authoritative `#+ID`: that
    /// id IS the page's identity (parse-don't-validate). A name-chain
    /// placeholder minted with a RANDOM id for the same directory by an
    /// earlier-scanned sibling file must NOT win — if it did, writeback would
    /// render the placeholder's id as the file's `#+ID`, silently re-minting
    /// (and thus breaking every reference to) the document's identity.
    ///
    /// Default delegates to [`create`](Self::create); stores whose `create`
    /// de-duplicates by `(parent, title)` override this to bypass that
    /// substitution and honor the supplied `doc.id`.
    async fn create_forcing_id(&self, doc: Block) -> Result<Block> {
        self.create(doc).await
    }

    /// Get a page block by its ID.
    async fn get_by_id(&self, id: &EntityUri) -> Result<Option<Block>>;

    /// Update page metadata (e.g. todo_keywords) on the page block.
    async fn update_metadata(&self, doc: &Block) -> Result<()>;

    /// Walk parent chain to root, return title segments: ["projects", "todo"]
    ///
    /// **No-pages-under-non-pages (2026-07-13 interim ruling,
    /// `docs/Proposals/PageHierarchy-2026-07-13.md`; enforced Fork B B1):** a
    /// page's structural ancestors, up to a root, must themselves all be pages.
    /// Every ancestor iteration (NOT the starting `doc_id` itself — that block
    /// is asserted `is_page()` separately by the one caller that matters,
    /// `doc_id_to_path`, so a non-page `doc_id` fails loud there rather than
    /// silently truncating its own segment here) that is not a page is a
    /// **fail-loud error**, never a silent skip — mirrors the existing
    /// `seed_routing_doc` precedent (`holon-app/src/seed.rs`) which asserts the
    /// same invariant for the seed set. A caller must not reparent, coerce, or
    /// slug around this; propagate the error (see `doc_id_to_path`).
    ///
    /// **Empty titles are rejected, never returned.** A page whose title is
    /// empty (e.g. a never-completed placeholder root) names no directory
    /// entry; returning it would let `root.join(chain)` resolve OUTSIDE the
    /// vault. Fail loud so the offending page is named, rather than sanitized
    /// away — see [`VaultPath`](crate::VaultPath).
    ///
    /// Root stop recognizes BOTH `no_parent()` and the broader `is_sentinel()`
    /// (synthetic ids) as valid roots — matching the loop's own break
    /// condition, so a legitimate sentinel-rooted chain is never mistaken for a
    /// non-page ancestor.
    async fn name_chain(&self, doc_id: &EntityUri) -> Result<Vec<String>> {
        let mut chain = Vec::new();
        let mut current_id = doc_id.clone();
        let mut is_self = true;

        loop {
            if current_id == EntityUri::no_parent() || current_id.is_sentinel() {
                break;
            }

            let doc = match self.get_by_id(&current_id).await? {
                Some(doc) => doc,
                None if is_self => {
                    // The page store tracks ONLY `Page`-tagged blocks (e.g.
                    // `LiveDocumentManager`'s `WHERE tag='Page'` matview). A
                    // miss on the STARTING block therefore means it is simply
                    // not a page — it owns no file. Resolve to an empty chain;
                    // `doc_id_to_path` maps that to `Ok(None)` ("not a page,
                    // skip"). This is the folder-companion de-inline case: the
                    // non-page content headings of a de-inlined child page are
                    // absent from the companion's projection, and write-back
                    // grounding must NOT treat them as an unresolvable
                    // hard-veto (BugFunnel row 23/29 — the 749-error
                    // `Projects.org` storm).
                    return Ok(Vec::new());
                }
                None => {
                    // A miss on an ANCESTOR (we are walking up from a real
                    // page) means that page's structural ancestry is broken —
                    // its parent is not itself a page in the store. That IS a
                    // fail-loud error (interim ruling 2026-07-13).
                    anyhow::bail!(
                        "name_chain({doc_id}): ancestor '{current_id}' of a page is absent from \
                         the page store — a page's structural ancestors must themselves all be \
                         pages (interim ruling 2026-07-13); chain so far (root-to-here, reversed \
                         at return) = {:?}",
                        chain
                    );
                }
            };

            if doc.is_page() {
                let title = doc.title();
                if title.is_empty() {
                    anyhow::bail!(
                        "name_chain({doc_id}): page '{current_id}' has an EMPTY title and so \
                         contributes no path segment — no page file can be named for it inside \
                         the vault root (an empty segment escapes it); chain so far \
                         (root-to-here, reversed at return) = {:?}",
                        chain
                    );
                }
                chain.push(title);
            } else if !is_self {
                anyhow::bail!(
                    "name_chain({doc_id}): non-page ancestor '{current_id}' found while walking \
                     to root — a page's name-chain (its identity and its on-disk file path) \
                     cannot be derived through a non-page ancestor, so pages may nest only under \
                     pages (deliberate contract, ruled 2026-08-09; see docs/Architecture/Model.md \
                     'Page identity'). To fix: tag the ancestor heading '{current_id}' with \
                     `:Page:`, or unnest this page so it sits directly under a page (or the vault \
                     root). Chain so far (root-to-here, reversed at return) = {:?}",
                    chain
                );
            }
            is_self = false;
            current_id = doc.parent_id.clone();
        }

        chain.reverse();
        Ok(chain)
    }

    /// Resolve a title chain to a page Block: ["projects", "todo"] → Block
    async fn find_by_name_chain(&self, chain: &[&str]) -> Result<Option<Block>> {
        let mut current_parent_id = EntityUri::no_parent();
        let mut current_doc: Option<Block> = None;

        for segment in chain {
            match self
                .find_by_parent_and_name(&current_parent_id, segment)
                .await?
            {
                Some(doc) => {
                    current_parent_id = doc.id.clone();
                    current_doc = Some(doc);
                }
                None => return Ok(None),
            }
        }

        Ok(current_doc)
    }

    /// The id a page titled `title` under `parent` at name-chain path `path`
    /// takes when [`find_by_parent_and_name`](Self::find_by_parent_and_name)
    /// found none: [`holon_api::page_slot`] over this store, so an org page and
    /// a `[[path]]` link-created page converge on one id and neither takes
    /// over a renamed or moved page's id.
    async fn page_slot(
        &self,
        path: &str,
        parent: &EntityUri,
        title: &str,
    ) -> Result<holon_api::PageSlot> {
        holon_api::page_slot(path, parent, title, |id| async move {
            Ok(self
                .get_by_id(&id)
                .await?
                .map(|page| holon_api::PageHolder {
                    title: page.title(),
                    parent: page.parent_id,
                }))
        })
        .await
    }

    /// The page [`page_slot`](Self::page_slot) answered `Existing` for.
    async fn existing_page(&self, id: &EntityUri) -> Result<Block> {
        self.get_by_id(id).await?.ok_or_else(|| {
            anyhow::anyhow!("page {id} held this page path a moment ago and is now gone")
        })
    }

    /// Get or create the full chain, creating intermediate page blocks as
    /// needed.
    async fn get_or_create_by_name_chain(&self, chain: &[&str]) -> Result<Block> {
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
            match self
                .find_by_parent_and_name(&current_parent_id, segment)
                .await?
            {
                Some(existing) => {
                    current_parent_id = existing.id.clone();
                    current_doc = Some(existing);
                }
                None => {
                    let doc = match self
                        .page_slot(&accumulated, &current_parent_id, segment)
                        .await?
                    {
                        holon_api::PageSlot::Existing(id) => {
                            self.existing_page(&id.into_entity_uri()).await?
                        }
                        holon_api::PageSlot::Create(id) => {
                            let mut new_doc = Block::new_text(
                                id.into_entity_uri(),
                                current_parent_id.clone(),
                                segment.to_string(),
                            );
                            new_doc.set_page(true);
                            self.create(new_doc).await?
                        }
                    };
                    current_parent_id = doc.id.clone();
                    current_doc = Some(doc);
                }
            }
        }

        Ok(current_doc.unwrap())
    }
}

/// Read/write binary image data for blocks.
///
/// Decoupled from Loro — the DI layer provides the concrete implementation.
/// The file sync copies the images of a page between their files and the store.
#[async_trait]
pub trait ImageDataProvider: Send + Sync {
    /// Read image bytes for a block. Returns None if no data is stored.
    async fn read_image_data(&self, block_id: &EntityUri) -> Result<Option<Vec<u8>>>;

    /// Store image bytes for a block.
    async fn write_image_data(&self, block_id: &EntityUri, data: Vec<u8>) -> Result<()>;
}

/// Callback for registering doc_id → path aliases in the storage layer.
/// Implemented by the Loro wiring; its callers know no Loro.
#[async_trait]
pub trait AliasRegistrar: Send + Sync {
    async fn register_alias(&self, doc_id: &EntityUri, path: &Path);
    async fn resolve_alias_to_path(&self, doc_id: &EntityUri) -> Option<PathBuf>;
    /// Drop every alias that names `path`: the file is gone, so no document
    /// routes to it any more.
    async fn forget_aliases_to(&self, path: &Path);
}

/// 3-way merge of one block's text for an outside edit that races an edit in
/// Holon, in both consolidator modes.
///
/// An org file says what its text is, not what its user changed, so writing it
/// over the current text loses Holon's edit, also in a live CRDT. The org
/// reconciler holds the common ancestor (the last-projected snapshot, read
/// through the [`BaseStore`](crate::BaseStore) seam), so it feeds
/// `(base, theirs, mine)` through this seam and ingests the merged text.
///
/// The merge is performed by a **transient** CRDT text — a throwaway document
/// spun up per conflict and dropped afterwards (Model.md: *transient = merge
/// function only*, never stored, never cached). The concrete impl lives in
/// holon-loro; holon-filesystem stays storage-agnostic and never depends on
/// Loro (holon-loro already depends on holon-filesystem — the reverse would be
/// a cycle).
pub trait ThreeWayTextMerge: Send + Sync {
    /// Merge concurrent edits of one block's unmarked text. `base` is the
    /// common ancestor (last-projected snapshot from the BaseStore), `theirs`
    /// the on-disk edit, `mine` the current text in Holon. The outcome depends
    /// on the three texts alone.
    /// Callers invoke this only when BOTH `theirs` and `mine` differ from
    /// `base` (a genuine concurrent edit); the non-conflict cases never reach
    /// here.
    fn merge_text(&self, base: &str, theirs: &str, mine: &str) -> Result<TextMergeOutcome>;
}

/// What a [`ThreeWayTextMerge`] made of two concurrent edits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextMergeOutcome {
    Merged(String),
    /// The edits are too large to merge within the merger's work limit, and
    /// nothing was merged. The caller keeps one side, and must disclose the
    /// other to the user.
    TooLarge,
    /// Both sides put text into one word of the base, so a merge would mix
    /// their words, and nothing was merged. The caller keeps one side, and
    /// must disclose the other to the user.
    Conflict,
}

/// Answered by the file sync: which shared page has a held file. The end of a
/// share asks, because a hold and its exits are only for a registered mount.
#[async_trait]
pub trait ShareFileHolds: Send + Sync {
    /// Why the file of `page` is held; `None` when it is not.
    async fn hold_of(&self, page: &EntityUri) -> Result<Option<String>>;
}
/// What a registered mount's file holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountKind {
    /// The shared page itself: its title is shared content.
    PageShare,
    /// A synthetic container page around a shared block: its title line is
    /// the mount's own, never shared.
    BlockShare,
}

/// Resolved once the boot has loaded every persisted share document. Write-back
/// resolves it before it starts, because a mount's children live in its share
/// document. Absent seam (SqlOnly / no Loro) => there are no shares to wait
/// for.
#[derive(Clone, Debug)]
pub struct SharesRehydrated {
    /// Present when a join replaced the store and the page files are not all
    /// read since. The file sync notes it in its records and removes this file.
    pub files_unread: Option<PathBuf>,
}

/// Depth bound on a parent-chain walk. A backstop only — the walk terminates
/// on its own at the root, at an absent block, or on a revisited id.
const MAX_PAGE_WALK: usize = 50;

/// The two test-only staleness seams a memo is audited through.
///
/// Both halves are OFF unless a test arms them: a memo that can only be proven
/// sound by an assertion nobody runs is not proven at all, so the poison exists
/// to make the disclosure go red on demand (Law 5), not to sample production.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoSeam {
    /// Corrupt the first row this memo stores, so every later hit is wrong.
    pub poison: bool,
    /// Re-issue the authoritative read beside every memo hit and fail on
    /// disagreement.
    pub dual_read: bool,
}

impl MemoSeam {
    /// Both halves armed — the red-provability configuration.
    pub fn armed() -> Self {
        Self {
            poison: true,
            dual_read: true,
        }
    }

    /// Dual-read only: audits a memo that some OTHER memo poisoned.
    pub fn auditing() -> Self {
        Self {
            poison: false,
            dual_read: true,
        }
    }

    /// Read the seam from the environment. `HOLON_MEMO_POISON` and
    /// `HOLON_MEMO_DUAL_READ` arm the halves independently; unset means off,
    /// which is every production process. The dual read re-reads every memo
    /// hit, so it breaches the keystone read-repeat ratchet: run it with
    /// `HOLON_PERF_BUDGET=0`.
    pub fn from_env() -> Self {
        Self {
            poison: std::env::var("HOLON_MEMO_POISON").is_ok_and(|v| v != "0"),
            dual_read: std::env::var("HOLON_MEMO_DUAL_READ").is_ok_and(|v| v != "0"),
        }
    }
}

/// Burst-local memo of authoritative point reads: `id -> the row, or its proven
/// absence`.
///
/// This generalizes the single-row prefetch callers used to pass as `first`:
/// seeding the one row you already hold is [`prefetch`](Self::prefetch), and
/// every row a walk reads is retained for the rest of the burst that owns the
/// memo. Its lifetime is the caller's stack frame — there is no shared handle
/// and no interior mutability, so an entry cannot outlive the burst that
/// created it and "when do I invalidate?" has no answer to get wrong.
pub struct BlockRowMemo {
    rows: std::collections::BTreeMap<EntityUri, Option<Block>>,
    seam: MemoSeam,
    poisoned: bool,
}

impl Default for BlockRowMemo {
    fn default() -> Self {
        Self::new()
    }
}

impl BlockRowMemo {
    pub fn new() -> Self {
        Self::with_seam(MemoSeam::from_env())
    }

    pub fn with_seam(seam: MemoSeam) -> Self {
        Self {
            rows: std::collections::BTreeMap::new(),
            seam,
            poisoned: false,
        }
    }

    pub fn seam(&self) -> MemoSeam {
        self.seam
    }

    /// Drop every entry. The one invalidation edge a memo outside the
    /// read-only fold has is a write, and its owner calls this at it.
    pub fn clear(&mut self) {
        self.rows.clear();
        self.poisoned = false;
    }

    /// Seed the row for `id` the caller already read, so the walk below does
    /// not pay for it again.
    pub fn prefetch(&mut self, id: &EntityUri, row: Block) {
        self.rows.insert(id.clone(), Some(row));
    }

    /// The authoritative row for `id`, served from the memo when present.
    ///
    /// `reads` counts the point reads actually issued, so it stays a read
    /// counter rather than a call counter.
    pub async fn get(
        &mut self,
        reader: &dyn BlockReader,
        id: &EntityUri,
        reads: Option<&std::sync::atomic::AtomicU64>,
    ) -> Result<Option<Block>> {
        if let Some(hit) = self.rows.get(id).cloned() {
            if self.seam.dual_read {
                let live = reader.get_block_authoritative(id).await?;
                if live != hit {
                    anyhow::bail!(
                        "burst memo served a stale row for {id}: memo says {hit:?}, the authority \
                         says {live:?} — a write landed inside a burst the memo assumes is \
                         read-only"
                    );
                }
            }
            return Ok(hit);
        }
        if let Some(reads) = reads {
            reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let mut row = reader.get_block_authoritative(id).await?;
        if self.seam.poison && !self.poisoned {
            self.poisoned = true;
            row = poison_row(row);
        }
        self.rows.insert(id.clone(), row.clone());
        Ok(row)
    }
}

/// Corrupt one memoized row in the way a lost write would: reparent it to the
/// root, which moves it (and everything below it) to a different document.
fn poison_row(row: Option<Block>) -> Option<Block> {
    row.map(|mut b| {
        b.parent_id = EntityUri::no_parent();
        b
    })
}

/// Why the walk named no owning `Page`.
///
/// A caller that only asks "which page owns this?" collapses these through
/// [`PageAncestor::into_page`]; a caller that must decide whether a MISSING
/// routing is a fault distinguishes them, which is the whole reason they are
/// separate values rather than one `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PageWalkBreak {
    /// An ANCESTOR row on the chain is not in the store. The block itself
    /// being absent is [`PageAncestor::StartAbsent`], which is not a break.
    ChainLeftTheStore,
    /// Two blocks on the chain are each other's ancestor.
    ParentCycle,
    /// The chain is longer than [`MAX_PAGE_WALK`].
    DepthBound,
}

impl std::fmt::Display for PageWalkBreak {
    /// The repair each break asks for, because that is what a reader of a
    /// vault-wide-recovery disclosure has to decide.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let what = match self {
            PageWalkBreak::ChainLeftTheStore => {
                "an ancestor row on its parent chain is not in the store"
            }
            PageWalkBreak::ParentCycle => "its parent chain is cyclic",
            PageWalkBreak::DepthBound => "its parent chain is longer than the walk's depth bound",
        };
        f.write_str(what)
    }
}

/// The outcome of the walk to a block's owning `Page`.
///
/// `NoOwner` and `Broken` are both "no page", and conflating them is what made
/// an ordinary top-level block indistinguishable from corrupt parentage: the
/// former owns nothing anywhere and needs no repair, the latter may well be
/// owned by a document the walk simply could not reach.
#[derive(Debug, Clone, PartialEq)]
pub enum PageAncestor {
    /// The nearest `Page` at or above the block. Boxed: an inline `Block`
    /// makes every `NoOwner` answer carry ~424 bytes it never uses.
    Page(Box<Block>),
    /// The chain reached the root sentinel with no `Page` above it.
    NoOwner,
    /// The store does not hold `start` itself, so there is no chain to follow
    /// and nothing is broken. Every block of a file being ingested for the
    /// first time answers this, which is why it must not read as a fault.
    StartAbsent,
    /// The chain could not be followed to an answer.
    Broken(PageWalkBreak),
}

impl PageAncestor {
    /// The owning page, for a caller to whom every "no page" answer means the
    /// same thing. Deliberately explicit: it is the one place the distinction
    /// is dropped.
    pub fn into_page(self) -> Option<Block> {
        match self {
            PageAncestor::Page(page) => Some(*page),
            PageAncestor::NoOwner | PageAncestor::StartAbsent | PageAncestor::Broken(_) => None,
        }
    }
}

/// Walk `start`'s parent chain upward to the nearest `Page` — the block that
/// owns it — reporting whether the chain named no page
/// ([`PageAncestor::NoOwner`]) or could not be followed at all
/// ([`PageAncestor::Broken`]).
///
/// # Why this is one function and not three walks
///
/// Every copy of this loop must stop at [`EntityUri::no_parent`], because under
/// Turso that sentinel is a real, **self-parented** row in `block_raw`: a walk
/// that reaches it stops advancing and re-reads that one row until the depth
/// bound. Three hand-rolled copies each burned ~49 identical point reads per
/// call on the write-back and ingest paths.
///
/// `rows` is the caller's burst memo: it carries whatever row the caller
/// already holds (see [`BlockRowMemo::prefetch`]) and retains every row this
/// walk reads, so sibling walks that share an ancestor suffix pay for it once.
/// `reads`, when given, is incremented once per point read actually issued.
///
/// A cycle is disclosed loudly and answered `Broken` rather than `Err`: one
/// corrupt chain is a state of the data that the caller tells of, not a failed
/// read.
pub async fn nearest_page_ancestor(
    reader: &dyn BlockReader,
    start: &EntityUri,
    rows: &mut BlockRowMemo,
    reads: Option<&std::sync::atomic::AtomicU64>,
) -> Result<PageAncestor> {
    let root = EntityUri::no_parent();
    let mut cur = start.clone();
    let mut seen: std::collections::BTreeSet<EntityUri> = std::collections::BTreeSet::new();
    for _ in 0..MAX_PAGE_WALK {
        if cur == root {
            return Ok(PageAncestor::NoOwner);
        }
        if !seen.insert(cur.clone()) {
            tracing::error!(
                "[nearest_page_ancestor] parent cycle reached from {start} at {cur} — this chain \
                 has no owning page; its blocks will not sync until the parentage is repaired"
            );
            return Ok(PageAncestor::Broken(PageWalkBreak::ParentCycle));
        }
        let Some(block) = rows.get(reader, &cur, reads).await? else {
            if cur == *start {
                // Asking about an id the store does not hold is an ordinary
                // question, not a fault: the ingest path asks it of every block
                // of a file it is seeing for the first time.
                return Ok(PageAncestor::StartAbsent);
            }
            // WARN, not ERROR: unlike a cycle or the depth bound this is often
            // a race — a parent row that has not landed yet. The CONSEQUENCE is
            // deliberately not named here: two of this walk's three callers
            // collapse every "no page" answer to `None` and re-render nothing,
            // so only the routing decision can disclose what the break costs.
            tracing::warn!(
                "[nearest_page_ancestor] the chain from {start} leaves the store at {cur} — no \
                 owning page can be named while that ancestor row is missing"
            );
            return Ok(PageAncestor::Broken(PageWalkBreak::ChainLeftTheStore));
        };
        if block.is_page() {
            return Ok(PageAncestor::Page(Box::new(block)));
        }
        cur = block.parent_id;
    }
    tracing::error!(
        "[nearest_page_ancestor] the chain from {start} is longer than {MAX_PAGE_WALK} blocks — \
         this walk cannot name its owning page"
    );
    Ok(PageAncestor::Broken(PageWalkBreak::DepthBound))
}

#[cfg(test)]
mod name_chain_tests {
    //! Red-first coverage for the no-pages-under-non-pages ruling
    //! (`docs/Proposals/PageHierarchy-2026-07-13.md`, Fork B B1, §3/§5 item 1).
    //!
    //! Before the fix, `name_chain` SILENTLY dropped a non-page ancestor from
    //! the path (`if doc.is_page() { push }` with no `else`), so
    //! `A(page) > b1(non-page) > P(page)` returned `Ok(["A","P"])` — a
    //! plausible-looking path that collides with any sibling of `b1`. These
    //! tests pin the fail-loud replacement.

    use std::collections::HashMap;

    use super::*;

    /// Minimal in-memory `DocumentManager` whose only real method is
    /// `get_by_id` — the sole method `name_chain`'s default impl calls.
    struct MockDocManager {
        by_id: HashMap<EntityUri, Block>,
    }

    impl MockDocManager {
        fn new(blocks: Vec<Block>) -> Self {
            Self {
                by_id: blocks.into_iter().map(|b| (b.id.clone(), b)).collect(),
            }
        }
    }

    #[async_trait]
    impl DocumentManager for MockDocManager {
        async fn find_by_parent_and_name(&self, _: &EntityUri, _: &str) -> Result<Option<Block>> {
            unimplemented!("not exercised by name_chain")
        }

        async fn create(&self, _: Block) -> Result<Block> {
            unimplemented!("not exercised by name_chain")
        }

        async fn get_by_id(&self, id: &EntityUri) -> Result<Option<Block>> {
            Ok(self.by_id.get(id).cloned())
        }

        async fn update_metadata(&self, _: &Block) -> Result<()> {
            unimplemented!("not exercised by name_chain")
        }
    }

    fn page(id: &str, parent: EntityUri, title: &str) -> Block {
        let mut b = Block::new_text(EntityUri::block(id), parent, title.to_string());
        b.set_page(true);
        b
    }

    fn non_page(id: &str, parent: EntityUri, title: &str) -> Block {
        Block::new_text(EntityUri::block(id), parent, title.to_string())
    }

    /// A well-formed chain of pages rooted at `no_parent()` resolves normally.
    #[tokio::test]
    async fn well_formed_page_chain_resolves() {
        let a = page("A", EntityUri::no_parent(), "projects");
        let p = page("P", a.id.clone(), "todo");
        let mgr = MockDocManager::new(vec![a, p.clone()]);
        let chain = mgr
            .name_chain(&p.id)
            .await
            .expect("well-formed chain resolves");
        assert_eq!(chain, vec!["projects".to_string(), "todo".to_string()]);
    }

    /// `A(page) > b1(non-page) > P(page)` — the refused topology. Before the
    /// fix this returned `Ok(["A","P"])`; now it fails loud naming `b1`.
    ///
    /// **This guards a DELIBERATE contract, not an incidental limitation**
    /// (Martin ruled Option A, 2026-08-09 — keep the refusal; see
    /// `docs/Architecture/Model.md` § Page identity). A future change must not
    /// silently legalize a page under a non-page: the error must (i) name the
    /// offending non-page ancestor, (ii) name the topology (pages nest only
    /// under pages), and (iii) tell the author how to fix it. It must NOT read
    /// as a data-loss / truncated-ingest message, and it must NOT return `Ok`.
    #[tokio::test]
    async fn non_page_ancestor_fails_loud() {
        let a = page("A", EntityUri::no_parent(), "projects");
        let b1 = non_page("b1", a.id.clone(), "a plain heading");
        let p = page("P", b1.id.clone(), "todo");
        let mgr = MockDocManager::new(vec![a, b1.clone(), p.clone()]);

        let err = mgr
            .name_chain(&p.id)
            .await
            .expect_err("a page under a non-page ancestor must fail loud, not coerce a path");
        let msg = format!("{err:#}");
        // (i) names the offending non-page ancestor.
        assert!(
            msg.contains("non-page ancestor") && msg.contains(b1.id.as_str()),
            "error must name the offending non-page ancestor '{}'; got: {msg}",
            b1.id
        );
        // (ii) names the topology contract, (iii) tells the fix — so the author
        // is not left guessing and a reader cannot mistake it for data loss.
        assert!(
            msg.contains("pages may nest only under pages"),
            "error must name the topology contract (pages nest only under pages); got: {msg}"
        );
        assert!(
            msg.contains(":Page:") && msg.contains("unnest"),
            "error must tell the author how to fix it (tag `:Page:` or unnest); got: {msg}"
        );
    }

    /// PROD-FAITHFUL (BugFunnel row 23/29): the page store (e.g.
    /// `LiveDocumentManager`'s `WHERE tag='Page'` matview) contains ONLY pages,
    /// so `get_by_id` on a NON-page content block returns `None`. `name_chain`
    /// of such a block must resolve to an EMPTY chain ("not a page → owns no
    /// file"), NOT fail loud: a non-page content heading is a legitimate benign
    /// input (the folder-companion de-inline storm where the nested non-page
    /// content of a de-inlined child page is absent from the companion's
    /// projection), and `doc_id_to_path` maps the empty chain to `Ok(None)`
    /// (skip). Before the fix this hit the ancestor-not-found `bail` and
    /// produced the 749-error `Projects.org` UNRESOLVABLE storm.
    #[tokio::test]
    async fn non_page_self_absent_from_page_store_resolves_empty() {
        // The store holds ONLY the page root; the content heading is not a page
        // and is therefore absent from the page store (get_by_id → None).
        let root = page("Projects", EntityUri::no_parent(), "Projects");
        let mgr = MockDocManager::new(vec![root]);
        let content_id = EntityUri::block("content-heading");
        let chain = mgr.name_chain(&content_id).await.expect(
            "a non-page block absent from the page store must resolve to an empty chain, not fail \
             loud",
        );
        assert!(chain.is_empty(), "expected empty chain, got {chain:?}");
    }

    /// A chain rooted at a NON-`no_parent` sentinel (a synthetic root that is
    /// still `is_sentinel()`) is a valid root stop — it must NOT be mistaken
    /// for a non-page ancestor (Finding B: the root check matches both
    /// predicates).
    #[tokio::test]
    async fn sentinel_rooted_chain_is_a_valid_root() {
        let synthetic_root = EntityUri::new("sentinel", "synthetic_root");
        assert!(synthetic_root.is_sentinel() && synthetic_root != EntityUri::no_parent());
        // The page's parent is the synthetic sentinel directly — the loop
        // breaks at the sentinel before ever trying to read it as a (non-page)
        // block.
        let p = page("P", synthetic_root, "todo");
        let mgr = MockDocManager::new(vec![p.clone()]);
        let chain = mgr
            .name_chain(&p.id)
            .await
            .expect("a sentinel-rooted chain resolves without a false non-page-ancestor bail");
        assert_eq!(chain, vec!["todo".to_string()]);
    }

    /// An in-memory page store answering every method the name-chain defaults
    /// call.
    struct PageStore {
        by_id: std::sync::Mutex<HashMap<EntityUri, Block>>,
    }

    #[async_trait]
    impl DocumentManager for PageStore {
        async fn find_by_parent_and_name(
            &self,
            parent_id: &EntityUri,
            title: &str,
        ) -> Result<Option<Block>> {
            page_at_position(self.by_id.lock().unwrap().values(), parent_id, title)
        }

        async fn create(&self, doc: Block) -> Result<Block> {
            let mut by_id = self.by_id.lock().unwrap();
            assert!(
                !by_id.contains_key(&doc.id),
                "create at {} would overwrite the page titled {:?}",
                doc.id,
                by_id[&doc.id].title()
            );
            by_id.insert(doc.id.clone(), doc.clone());
            Ok(doc)
        }

        async fn get_by_id(&self, id: &EntityUri) -> Result<Option<Block>> {
            Ok(self.by_id.lock().unwrap().get(id).cloned())
        }

        async fn update_metadata(&self, _: &Block) -> Result<()> {
            unimplemented!("not exercised by get_or_create_by_name_chain")
        }
    }

    /// A page renamed from `doc_904` to `doc_905` keeps
    /// `PageId::for_path("doc_904")`; a page created later under `doc_904`
    /// is a different page with its own id.
    #[tokio::test]
    async fn get_or_create_by_name_chain_beside_a_renamed_page_creates_a_new_page() {
        let held = holon_api::link_parser::PageId::for_path("doc_904")
            .unwrap()
            .into_entity_uri();
        let mut renamed = Block::new_text(held.clone(), EntityUri::no_parent(), "doc_905");
        renamed.set_page(true);
        let store = PageStore {
            by_id: std::sync::Mutex::new(HashMap::from([(held.clone(), renamed)])),
        };

        let created = store
            .get_or_create_by_name_chain(&["doc_904"])
            .await
            .expect("create doc_904");

        assert_ne!(
            created.id, held,
            "the new doc_904 took the renamed page's id"
        );
        assert_eq!(created.title(), "doc_904");
        assert_eq!(
            store.get_by_id(&held).await.unwrap().map(|b| b.title()),
            Some("doc_905".to_string()),
            "the renamed page must keep its id and title"
        );
    }

    fn store_holding(id: &EntityUri, parent: EntityUri, title: &str) -> PageStore {
        let mut holder = Block::new_text(id.clone(), parent, title);
        holder.set_page(true);
        PageStore {
            by_id: std::sync::Mutex::new(HashMap::from([(id.clone(), holder)])),
        }
    }

    /// A root page `doc_904` is not the page `doc_904` that was moved under
    /// another page, although the moved page kept the id the root path derives.
    #[tokio::test]
    async fn a_root_page_does_not_bind_to_a_moved_page_of_its_title() {
        let held = holon_api::link_parser::PageId::for_path("doc_904")
            .unwrap()
            .into_entity_uri();
        let store = store_holding(&held, EntityUri::block("61133fe7"), "doc_904");

        let page = store
            .get_or_create_by_name_chain(&["doc_904"])
            .await
            .expect("create root doc_904");

        assert_eq!(
            page.parent_id,
            EntityUri::no_parent(),
            "asked for a ROOT page, got {} under {}",
            page.id,
            page.parent_id
        );
        assert_ne!(page.id, held, "the root page took the moved page's id");
    }

    /// `My  Notes` and `My Notes` are one page at one position: the first
    /// spelling stays the stored title.
    #[tokio::test]
    async fn a_page_binds_to_a_page_whose_title_differs_only_in_case_or_spacing() {
        let held = holon_api::link_parser::PageId::for_path("My Notes")
            .unwrap()
            .into_entity_uri();
        for spelling in ["My  Notes", "my notes"] {
            let store = store_holding(&held, EntityUri::no_parent(), spelling);

            let page = store
                .get_or_create_by_name_chain(&["My Notes"])
                .await
                .expect("create My Notes");

            assert_eq!(page.id, held, "holder {spelling:?}");
            assert_eq!(page.title(), spelling);
        }
    }
}
