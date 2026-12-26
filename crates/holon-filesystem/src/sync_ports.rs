//! Consumer-side ports for the format-agnostic file-sync engine.
//!
//! `FileSyncController` reads/writes blocks and documents, and registers
//! doc-id → path aliases, only through these traits — it never imports a
//! concrete storage backend (Loro, Turso, in-memory). The impls live in the
//! DI wiring layer of each backend crate.

use std::path::Path;
use std::path::PathBuf;

use anyhow::Result;
use async_trait::async_trait;
use holon_api::EntityUri;
use holon_api::block::Block;
use holon_conditions::HolonChange;
use holon_conditions::KeptCopy;

/// What the last ingest recorded for one vault file.
///
/// The hash is what makes an unchanged file recognisable without a parse; the
/// document is what makes the resulting SKIP legal, because the skip still has
/// to prove the content is present in every active store. A format whose
/// content embeds no id ([`holon_core::DocumentIdentity::ByRecordedHome`]) has
/// no other way to name that document at boot.
///
/// One row shape, written by one statement: a skip that takes the hash must
/// also take the membership, because it never parses the file and the row is
/// then its whole account of which blocks that file owns.
/// The statement that records the hash of the bytes a write-back wrote, once
/// the sync is idle or stops. Its own text, so a per-interaction write budget
/// can tell this deferred write from the interaction's own.
pub const RECORD_FILE_HASH_SQL: &str =
    "UPDATE file SET content_hash = ?, base_hash = ?, exchange_inode = NULL WHERE id = ?";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileProjection {
    pub content_hash: String,
    /// Hash of the merge base in `.holon/bases/` — the bytes the write-back
    /// last put in the file. The base itself is device-local and never leaves
    /// that directory; this hash is what lets a boot tell the base it owns
    /// from one that belongs to an older state of the row. Empty when Holon
    /// never wrote the file.
    pub base_hash: String,
    /// `None` while the provider has created the file row but no document has
    /// been attached to it yet.
    pub document_id: Option<EntityUri>,
    /// The blocks a read-only-format file declared at that ingest, document
    /// root included. Empty for every writable file.
    pub read_only_blocks: Vec<EntityUri>,
    /// The inode of the page file an open write swaps out, so the next boot
    /// knows that file at the exchange temp path also when it has a second
    /// name. `None` once the write is committed.
    pub exchange_inode: Option<u64>,
}

impl FileProjection {
    /// Take the page this row records away from each of `others`: an emptied
    /// row names no page and vouches for no bytes. A row with an open exchange
    /// keeps its base, which tells Holon's text from another one at its end.
    pub fn take_page_from<'a>(&self, others: impl Iterator<Item = &'a mut FileProjection>) {
        for row in others {
            if row.document_id.is_some() && row.document_id == self.document_id {
                row.document_id = None;
                row.content_hash.clear();
                if row.exchange_inode.is_none() {
                    row.base_hash.clear();
                }
            }
        }
    }
}

/// A format's refusal of a file at its last ingest, as the `file` row keeps
/// it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestRefusal {
    pub format: String,
    pub reason: String,
    /// `(mtime, size)` of the refused file. A boot cannot read a file before
    /// its backlog does, so this is what tells it the refusal still applies.
    pub signature: (std::time::SystemTime, u64),
}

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

    /// The document's SHAPE: one `(id, parent_id)` pair per block
    /// `get_blocks(doc_id)` would return, children-only, WITHOUT hydrating a
    /// single block body.
    ///
    /// Exists for the write-back fold-completeness gate, which runs on every
    /// block delta. Routing it through `get_blocks` would put full edge
    /// hydration back on the per-edit path — the cost Option C removed and
    /// `edits_render_from_the_holder_and_fire_zero_get_blocks` pins at zero.
    ///
    /// # Why parents, not just ids
    ///
    /// Membership equality is NOT fold-completeness. A holder can hold exactly
    /// the right id set while one member still carries its PRE-MOVE parent —
    /// and that member is then unreachable from the document root, gets
    /// excluded from the render, and the removal guard vetoes a block that
    /// genuinely belongs to the file. Measured at 55% of runs on one keystone
    /// case before the parent was compared. The parent is what makes "the fold
    /// finished" checkable.
    ///
    /// # No default implementation, deliberately
    ///
    /// A defaulted `Ok(vec![])` would make the gate compare an empty holder
    /// against an empty authority, PASS, and render an empty document over a
    /// populated file — silently reintroducing the data-loss shape the gate
    /// exists to prevent. An implementation that genuinely cannot answer must
    /// return `Err`, never an empty set.
    async fn doc_block_topology(&self, doc_id: &EntityUri) -> Result<Vec<(EntityUri, EntityUri)>>;

    /// Authoritative single-block point read, fully edge-hydrated
    /// (`tags`/`requires`/`advice_suppressed`). Reads the **write-authority**
    /// store — `block_raw` under Turso, the Loro tree under Loro — NOT the
    /// lagging `block` matview, and NOT the doc-scoped recursive-CTE walk. An
    /// O(1) indexed lookup.
    ///
    /// Powers the org-writeback incremental cache: after a content-only block
    /// edit, the controller refreshes just the changed block from the same
    /// authority its cache was seeded from (`get_blocks` reads `block_raw`
    /// too), so seed and refresh never straddle the matview-vs-`block_raw`
    /// authority boundary. Returns `None` if the id is absent.
    async fn get_block_authoritative(&self, id: &EntityUri) -> Result<Option<Block>>;

    /// The rows among `ids` the write authority holds under exactly that id,
    /// read like [`get_block_authoritative`](Self::get_block_authoritative)
    /// but without following merge redirects: an id the authority does not
    /// hold is simply missing from the answer, and the caller point-reads it
    /// if a redirect matters. A SQL authority answers in one query per chunk
    /// instead of one per id.
    async fn get_blocks_authoritative(&self, ids: &[EntityUri]) -> Result<Vec<Block>> {
        let mut found = Vec::new();
        for id in ids {
            if let Some(block) = self.get_block_authoritative(id).await? {
                if block.id == *id {
                    found.push(block);
                }
            }
        }
        Ok(found)
    }

    /// List all known documents with their blocks (for startup initialization).
    /// Returns (doc_id, blocks) pairs. Path resolution is the caller's concern.
    async fn iter_documents_with_blocks(&self) -> Result<Vec<(EntityUri, Vec<Block>)>>;

    /// Load the persisted cold-boot state of every `file` row. Used by
    /// `FileSyncController` at startup to populate the projection-hash cache
    /// (`last_projection_hash`) and the read-only block membership before CDC
    /// has replayed file events into the in-process cache — so we can
    /// short-circuit on-disk-unchanged re-ingests without doing a single
    /// block-table SQL op, and still know which blocks that skipped ingest
    /// would have declared read-only.
    ///
    /// Returns the URI form (e.g. `file:projects/todo.org`) since the
    /// caller knows its own root directory and can resolve to a concrete
    /// `CanonicalPath`. Default impl returns empty so backends without a
    /// `file` table (in-memory tests) don't have to implement it.
    async fn load_file_projections(&self) -> Result<Vec<(EntityUri, FileProjection)>> {
        Ok(Vec::new())
    }

    /// Phase 1 write-back: persist what this ingest projected for one file so
    /// the next boot's `load_file_projections` returns it and the fast path
    /// engages WITH the membership its skipped ingest would have recorded.
    /// UPSERTS: `OrgmodeSyncProvider` creates rows for org files only, so a
    /// plugin format's row exists nowhere else and an UPDATE would silently
    /// match no row — the file would re-parse on every boot forever.
    /// `name`/`parent_dir` are the row's own path fields, needed only when
    /// this call is the one that creates it.
    ///
    /// One page has one recorded home: the same write takes the page away from
    /// each other row ([`FileProjection::take_page_from`]).
    ///
    /// Hash and membership travel together because the fast path keys on the
    /// hash and then requires the membership: a stored hash without one is a
    /// file whose blocks silently become editable. Default impl is a no-op for
    /// backends without a `file` table.
    async fn persist_file_projection(
        &self,
        _: &EntityUri,
        _: &str,
        _: &str,
        _: &FileProjection,
    ) -> Result<()> {
        Ok(())
    }

    /// The refusal each `file` row holds. Default impl returns empty for
    /// backends without a `file` table.
    async fn load_ingest_refusals(&self) -> Result<Vec<(EntityUri, IngestRefusal)>> {
        Ok(Vec::new())
    }

    /// Store `refusal` on the `file` row `file_id`, creating the row when the
    /// file never ingested (`name`/`parent_dir` as in
    /// [`persist_file_projection`](Self::persist_file_projection)). Default
    /// impl is a no-op for backends without a `file` table.
    async fn record_ingest_refusal(
        &self,
        _: &EntityUri,
        _: &str,
        _: &str,
        _: &IngestRefusal,
    ) -> Result<()> {
        Ok(())
    }

    /// Remove the refusal from the `file` row `file_id`. Default impl is a
    /// no-op for backends without a `file` table.
    async fn clear_ingest_refusal(&self, _: &EntityUri) -> Result<()> {
        Ok(())
    }

    /// Set the content hash and the merge-base hash of the
    /// existing `file` row `file_id` and clear its `exchange_inode`, leaving
    /// its document and membership as they are. A missing row is an error. Its
    /// statement is [`RECORD_FILE_HASH_SQL`], which no other write uses.
    /// The default records nothing and fails, so a backend that does not
    /// implement it discloses the written files as unrecorded.
    async fn record_file_hash(&self, file_id: &EntityUri, _: &str, _: &str) -> Result<()> {
        anyhow::bail!(
            "{} does not implement record_file_hash, so the hash of {file_id} is not recorded",
            std::any::type_name::<Self>()
        )
    }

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

    /// How many of `block_ids` are currently present in the convergent feed.
    ///
    /// Powers the controller's progress-grounded feed barrier
    /// (`FileSyncController::wait_for_feed_progress`): as long as this count
    /// keeps rising between `wait_for_blocks_in_feed` slices, the barrier keeps
    /// waiting — completion is grounded in the feed's own progress/quiescence,
    /// never in total wall-clock elapsed (the fixed 2s ceiling expired early on
    /// real-vault cold boots, BugFunnel 2026-07-12). Backends without a feed
    /// report all present, matching the `wait_for_blocks_in_feed` default.
    async fn blocks_in_feed_count(&self, block_ids: &[String]) -> usize {
        block_ids.len()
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
/// The org sync controller uses this to materialize image files to disk
/// (block → file) and ingest them back (file → block).
#[async_trait]
pub trait ImageDataProvider: Send + Sync {
    /// Read image bytes for a block. Returns None if no data is stored.
    async fn read_image_data(&self, block_id: &EntityUri) -> Result<Option<Vec<u8>>>;

    /// Store image bytes for a block.
    async fn write_image_data(&self, block_id: &EntityUri, data: Vec<u8>) -> Result<()>;
}

/// Callback for registering doc_id → path aliases in the storage layer.
/// Implemented by Loro wiring; the controller itself doesn't know about Loro.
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

/// Disclosure seam for shared-subtree write-back gaps.
///
/// Edits to a block inside a shared/mounted subtree route into the shared Loro
/// doc + SQL and sync to peers (that path works), but until the mount is
/// materialized as a page-file the write-back layer cannot resolve a disk path
/// for the shared content — so on-disk org is stale. That gap must be
/// DISCLOSED, never silently dropped (`docs/Architecture/Model.md` inv-11 +
/// CLAUDE.md fail-loud). The concrete impl lives in the app wiring layer and
/// forwards to `holon-loro`'s `ConditionBus`; holon-filesystem /
/// holon-orgmode stay storage-agnostic (they do not depend on holon-loro — the
/// reverse would be a cycle), mirroring [`ThreeWayTextMerge`].
pub trait ShareWritebackDisclosure: Send + Sync {
    /// Signal that `block_id` (belonging to share `shared_tree_id`) was edited
    /// but could not be materialized to a dedicated on-disk org file. Emit a
    /// user-visible degraded banner; the edit itself is safe in Loro + SQL.
    /// Raised from the WRITE-BACK path, at a real write attempt: `file` is the
    /// document the shared content was just inlined into instead of reaching a
    /// file of its own. The path is what a user can act on, and only this layer
    /// knows it.
    fn shared_subtree_not_materialized(&self, shared_tree_id: &str, file: &Path);
}

/// Disclosure seam for the write-back stream giving up entirely.
///
/// Its own port rather than a call onto the degraded-signal bus, because the
/// bus type lives downstream (holon-loro) of everything that can raise this:
/// the supervisor sits in holon-orgmode, which must not learn about a concrete
/// bus to be able to shout. Same shape and same reason as
/// [`ShareWritebackDisclosure`]; the wiring crate bridges both.
pub trait WritebackDisclosure: Send + Sync {
    /// Signal that org write-back is DOWN — the supervised stream died more
    /// often than its restart budget allows, so edits reach Loro + SQL but stop
    /// reaching disk. `detail` carries the supervisor's escalation summary
    /// (what died, how many restarts it spent). Sticky: nothing lifts it but a
    /// successful respawn, which is accurate — the disk projection stays stale
    /// for exactly that long.
    fn writeback_degraded(&self, detail: &str);

    /// Signal that write-back of `path` has stalled: its document's holder
    /// stopped converging with the authority, so edits to it reach Loro + SQL
    /// but not the file. `detail` names the difference that does not resolve.
    /// Sticky, keyed by `path`. Lifted by
    /// [`writeback_resumed`](Self::writeback_resumed).
    fn writeback_stalled(&self, path: &Path, detail: &str);

    /// All-clear for [`writeback_stalled`](Self::writeback_stalled): write-back
    /// wrote `path`. Called on every such write.
    fn writeback_resumed(&self, path: &Path);

    /// Signal that one vault file was REFUSED by its format adapter, so
    /// nothing of it is in the store. `format` is the refusing adapter's own
    /// [`format_name`](holon_core::FileFormatAdapter::format_name).
    ///
    /// Sticky per file until it is fixed or gone; the bus groups the files of
    /// one format into one condition. Lifted by
    /// [`ingest_recovered`](Self::ingest_recovered).
    fn ingest_refused(&self, path: &Path, format: &str, reason: &str);

    /// All-clear for [`ingest_refused`](Self::ingest_refused) and
    /// [`vault_file_emptied`](Self::vault_file_emptied): this file's next
    /// ingest fully succeeded, or the file is gone (deleted, or renamed away),
    /// so the conditions they raised no longer hold. Called on every such
    /// event, whether or not one was raised — a clear for an unraised
    /// condition broadcasts nothing.
    fn ingest_recovered(&self, path: &Path);

    /// Signal that `path` holds no content (sha256 `seen`) while Holon holds
    /// its document. The document is KEPT (an empty file cannot identify the
    /// document at its path, so nothing may be deleted on its word) until the
    /// file has content again or the user resolves it.
    ///
    /// Sticky, keyed by `path`. Lifted by
    /// [`ingest_recovered`](Self::ingest_recovered) and
    /// [`file_condition_cleared`](Self::file_condition_cleared).
    fn vault_file_emptied(&self, path: &Path, seen: &str);

    /// Signal that an accepted removal of `path`'s blocks did not apply.
    /// Sticky, keyed by `path`. Lifted by
    /// [`file_condition_cleared`](Self::file_condition_cleared).
    // ALLOW(unused_param): trait default; the names document the override's
    // contract.
    fn removal_not_accepted(&self, _path: &Path, _cause: &str) {}

    /// Signal that a rewrite of `path` from the store did not land. Sticky,
    /// keyed by `path`. Lifted by
    /// [`file_condition_cleared`](Self::file_condition_cleared).
    // ALLOW(unused_param): trait default; the names document the override's
    // contract.
    fn rewrite_from_store_failed(&self, _path: &Path, _cause: &str) {}

    /// Signal that Holon did not write the share mount file `path`: the OS or
    /// its file system refuses the atomic exchange, so the file keeps its
    /// bytes. Sticky, keyed by `path`. Lifted by
    /// [`file_condition_cleared`](Self::file_condition_cleared) at the next
    /// write of `path` by an exchange.
    // ALLOW(unused_param): trait default; the names document the override's
    // contract.
    fn mount_swap_refused(&self, _path: &Path, _cause: &str) {}

    /// Signal that the user's `command` after a file write in the vault `root`
    /// failed or runs for very long; `cause` says which. Keyed by `root`.
    /// Lifted by [`file_condition_cleared`](Self::file_condition_cleared) at
    /// the next run that succeeds.
    // ALLOW(unused_param): trait default; the names document the override's
    // contract.
    fn post_write_command_failed(&self, _root: &Path, _command: &str, _cause: &str) {}

    /// Signal that a crash left Holon's write of `path` open, and each block
    /// in `blocks` was changed by that write and edited since: the boot read
    /// the file's text of them against what the file held before the write.
    /// Keyed by `path`; holds for the session.
    // ALLOW(unused_param): trait default; the names document the override's
    // contract.
    fn crash_write_ambiguous(&self, _path: &Path, _blocks: &[EntityUri]) {}

    /// Signal that Holon holds the share mount file `path` (`reason`, held
    /// `of`) until the user's exit. Keyed by `path`.
    // ALLOW(unused_param): trait default; the names document the override's
    // contract.
    fn share_file_held(&self, _path: &Path, _reason: &str, _of: holon_conditions::HeldFor) {}

    /// Signal that Holon did not read in the edit of the title line of
    /// `path`, the file of the container page `block` of a block share: that
    /// title is this device's own and never reaches peers, so Holon renders
    /// it again. The rest of the file is read in. Keyed by `path`; holds for
    /// the session.
    // ALLOW(unused_param): trait default; the names document the override's
    // contract.
    fn container_title_refused(&self, _path: &Path, _block: &EntityUri) {}

    /// Signal that Holon kept the text `of` of `path` at `copies`, outside
    /// the vault. Keyed by `path`; holds for the session.
    // ALLOW(unused_param): trait default; the names document the override's
    // contract.
    fn file_copy_kept(&self, _path: &Path, _copies: &[PathBuf], _of: KeptCopy) {}

    /// All-clear for the condition `kind` of `path`.
    // ALLOW(unused_param): trait default; the names document the override's
    // contract.
    fn file_condition_cleared(&self, _path: &Path, _kind: &'static str) {}

    /// Signal that write-back of `path` refused the file, or wrote it without
    /// some stored values. `detail` names each block and what of it the file
    /// does not hold. The store keeps every value.
    ///
    /// Sticky, keyed by `path`. Lifted by
    /// [`writeback_faithful`](Self::writeback_faithful).
    fn writeback_lossy(&self, path: &Path, detail: &str);

    /// All-clear for [`writeback_lossy`](Self::writeback_lossy): a render of
    /// `path` holds every stored value. Called on every such render.
    fn writeback_faithful(&self, path: &Path);

    /// Signal that `block_id` is on disk in `owner_file`, whose page
    /// `owner_doc` owns it and stays authoritative, and in every one of
    /// `copy_files`. `owner_file` is `None` when that page resolves to no file.
    /// All copies are kept. `conflict`: the owner's file let the block go,
    /// but a copy and the store were both edited apart, so no copy was
    /// adopted. Re-raised whenever the files or `conflict` change.
    ///
    /// Sticky, keyed by `block_id`. Lifted by
    /// [`block_in_one_file_again`](Self::block_in_one_file_again).
    fn block_in_two_files(
        &self,
        block_id: &EntityUri,
        owner_doc: &EntityUri,
        owner_file: Option<&Path>,
        copy_files: &[&Path],
        conflict: bool,
    );

    /// All-clear for [`block_in_two_files`](Self::block_in_two_files): an
    /// ingest adopted the block or found the last copy gone.
    fn block_in_one_file_again(&self, block_id: &EntityUri);

    /// Signal that `block_id` was deleted in Holon while `file` held a copy of
    /// it, and that `file` brought it back as its own block.
    ///
    /// Sticky, keyed by `block_id`. Lifted by
    /// [`deleted_block_gone_from_file`](Self::deleted_block_gone_from_file).
    fn deleted_block_kept_in_file(&self, block_id: &EntityUri, file: &Path);

    /// All-clear for
    /// [`deleted_block_kept_in_file`](Self::deleted_block_kept_in_file): the
    /// block left that file, or was deleted or moved in Holon again.
    fn deleted_block_gone_from_file(&self, block_id: &EntityUri);

    /// Signal that `block_id` was deleted from `file`, the file that owns it,
    /// and Holon wrote it back, because each of `copy_files` holds a copy of
    /// the heading it is under.
    ///
    /// Sticky, keyed by `block_id`. Lifted by
    /// [`undone_deletion_resolved`](Self::undone_deletion_resolved).
    fn deletion_undone(&self, block_id: &EntityUri, file: &Path, copy_files: &[&Path]);

    /// All-clear for [`deletion_undone`](Self::deletion_undone): the copy of
    /// the heading is adopted or gone.
    fn undone_deletion_resolved(&self, block_id: &EntityUri);

    /// Signal that `block_id`, whose deletion from `file` Holon undid, was
    /// edited since: the deletion no longer stands, and the block stays.
    /// Sticky for the rest of the process.
    fn deletion_ended_by_edit(&self, block_id: &EntityUri, file: &Path);

    /// Signal that `folder`, a vault-relative folder path, already resolves to
    /// the page `existing_id`, so its folder companion's `companion_id` is NOT
    /// adopted for that page position. Sticky for the rest of the process:
    /// only the companion file can end it.
    fn companion_page_id_overruled(
        &self,
        folder: &str,
        existing_id: &EntityUri,
        companion_id: &EntityUri,
    );

    /// Signal that `file` deleted `block_id` while a change Holon had made to
    /// it, or to a block below it, was not in the file yet, or that Holon moved
    /// a copied block to the page of `file` after `file` deleted `block_id`
    /// from the copy: the block stays and goes back into the file. Sticky for
    /// the rest of the process.
    fn deleted_block_changed_in_holon(&self, block_id: &EntityUri, file: &Path);

    /// Signal that `block_id` in `file` was edited after Holon `change`d the
    /// block: Holon's change stands and `file_text`, the block as the file
    /// holds it, is not ingested. `conflict_copy` holds the whole file as it
    /// was before the write-back. Sticky for the rest of the process.
    fn file_edit_overruled(
        &self,
        block_id: &EntityUri,
        file: &Path,
        file_text: &str,
        change: HolonChange,
        conflict_copy: &Path,
    );

    /// Signal that `file` replaces Holon's version of `block_id`, a block or a
    /// page, because the user chose `file`: by the deletion of the other copy
    /// of the block, or by the rename of the other file of the page's name.
    /// Holon's version, `holon_text` in file terms, is replaced where they
    /// differ (`conflicts`). `conflict_copy` holds `holon_text`. Sticky for
    /// the rest of the process.
    fn holon_edit_overruled(
        &self,
        block_id: &EntityUri,
        file: &Path,
        holon_text: &str,
        conflicts: &[String],
        conflict_copy: &Path,
    );

    /// Signal that the file-sync controller of `vault` failed before it
    /// watched the vault, so nothing syncs; `cause` names the failure. Sticky
    /// for the rest of the process.
    fn vault_sync_not_started(&self, vault: &Path, cause: &str);

    /// Signal that `file`, a record Holon keeps in the vault, could not be
    /// read, whole or in part (`reason`), and was kept as it was at `kept_as`.
    /// Sticky for the rest of the process.
    fn vault_state_unreadable(&self, file: &Path, kept_as: &Path, reason: &str);

    /// Signal that `step` of the start of `vault` failed (`cause`) after the
    /// sync itself started. Sticky for the rest of the process.
    fn vault_start_incomplete(&self, vault: &Path, step: &str, cause: &str);

    /// Signal that the read-only files of `vault` are still being ingested:
    /// `done` of `total`. Lifted by
    /// [`vault_backlog_ingested`](Self::vault_backlog_ingested).
    fn vault_backlog_ingesting(&self, vault: &Path, done: usize, total: usize);

    /// The read-only backlog of `vault` has ended.
    fn vault_backlog_ingested(&self, vault: &Path);

    /// Signal that Holon wrote each of `files` in `vault` but could not record
    /// which bytes it wrote (`cause`), so the next start reads them again.
    ///
    /// Sticky, keyed by `vault`. Lifted by
    /// [`written_files_recorded`](Self::written_files_recorded).
    fn written_files_unrecorded(&self, vault: &Path, files: &[&Path], cause: &str);

    /// All-clear for
    /// [`written_files_unrecorded`](Self::written_files_unrecorded): every
    /// file of `vault` Holon wrote has its bytes recorded.
    fn written_files_recorded(&self, vault: &Path);
}

/// Authoritative "is this block id a registered shared-subtree mount?" seam.
///
/// The Inc 3 ingest guard must decide whether an org file is a shared-subtree
/// PROJECTION SINK (skip ingest — its truth is the shared Loro doc) purely from
/// AUTHORITATIVE state, never from parsed drawer content: `share-role`/
/// `shared-tree-id` drawer properties round-trip verbatim from ANY user file,
/// so keying on them (even after they land in SQL) would let a hand-authored
/// `:share-role: mount:` file be silently skipped — a page that never loads and
/// edits that vanish. The sound signal is a real mount NODE in the global Loro
/// tree (created only by share/accept, non-user-authorable). The concrete impl
/// lives in the wiring layer over `holon-loro`; holon-filesystem stays
/// storage-agnostic (mirrors [`ThreeWayTextMerge`]). Absent seam (SqlOnly /
/// tests) ⇒ the guard treats nothing as a projection and ingests normally.
#[async_trait]
pub trait MountRegistry: Send + Sync {
    /// The kind of the authoritatively-registered shared-subtree mount whose
    /// file has the document id `block_id` (a real mount node in the global
    /// tree), or `None` when it is not one, even if the block carries a
    /// user-authored `share-role` drawer property. A mount whose kind cannot
    /// be read is an error.
    async fn registered_mount(&self, block_id: &EntityUri) -> Result<Option<MountKind>>;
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
    /// read since. The file sync removes this file when they are.
    pub files_unread: Option<PathBuf>,
}

// ── Block-matching strategy seam (ID-less external-rewrite reconcile) ──
//
// When an external editor re-writes a doc's file with block `:ID:` drawers
// stripped, every id-less headline is minted a FRESH uuid on parse. Before the
// id-keyed diff runs, the controller must decide -- per minted headline --
// whether it reconciles onto an already-minted STORE twin (remap) or is a
// genuinely new block (mint). That decision is the matching SPECTRUM (exact
// position -> content-unique-in-siblings -> content-unique-in-document ->
// fuzzy/embedding/LLM tie-breakers); this port lets the strategy evolve behind
// a stable call site. The house pattern mirrors [`ThreeWayTextMerge`] /
// [`MountRegistry`]: `Arc<dyn ...>`, builder injection, storage-agnostic.

/// One existing store child, as the ID-less reconcile sees it.
#[derive(Debug, Clone)]
pub struct ExistingChild {
    pub id: EntityUri,
    pub parent: EntityUri,
    /// The block's 0-based DOCUMENT-ORDER position within its parent: dense
    /// per parent, derived from the canonical `get_blocks` ordering
    /// (`ORDER BY sort_key, id`). Deliberately NOT the org parser's
    /// `sequence` property.
    pub seq: i64,
    pub content: String,
}

/// One incoming parsed block's identity, as the ID-less reconcile sees it.
#[derive(Debug, Clone)]
pub struct IncomingIdentity {
    pub id: EntityUri,
    /// Top-level headlines are normalised by the caller to the document uri so
    /// they group with the store's top-level children.
    pub parent: EntityUri,
    pub content: String,
    /// The id was freshly minted this parse (an ID-less headline).
    pub minted: bool,
}

/// Situation the reconcile finds itself in -- detected by the controller from
/// data already in hand, consumed by strategies (composites may branch on it).
/// Ships in the context from day one so a future situational strategy needs no
/// call-site change; the v0 strategy ignores it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MatchSituation {
    /// No existing store children for this document (first ingest).
    PristineIngest,
    /// Incoming parse is wholly/mostly id-less while the store is id-full
    /// (the StaleExternalRewrite shape).
    StaleRewrite { idless_fraction: f64 },
    /// Mixed ids, normal external edit.
    SyncMerge,
}

/// The basis on which a minted headline was reconciled onto a store id --
/// provenance for the WARN/history trail and for auditing spectrum moves.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MatchBasis {
    IdIdentity,
    ContentAtPosition,
    ContentUniqueInSiblings,
    ContentUniqueInDocument,
    /// RULING A2: same-content twins tie-broken by an equal DESCENDANT subtree
    /// signature (the incoming block's whole subtree matches this store
    /// twin's), so the twin keeps its own children instead of being
    /// re-homed.
    SubtreeSignature,
    /// RULING A2: same-content twins with no signature match, paired by
    /// relative sibling position (identical-subtree twins are
    /// interchangeable).
    ContentAtRelativePosition,
}

/// Parse-don't-validate: every minted incoming id gets an explicit verdict;
/// ambiguity is a typed variant, not a side-channel WARN.
#[derive(Debug, Clone, PartialEq)]
pub enum MatchVerdict {
    /// Reconcile the minted id onto an existing store id.
    Remap {
        minted: EntityUri,
        onto: EntityUri,
        basis: MatchBasis,
    },
    /// Content matched an existing sibling but not deterministically (e.g. at a
    /// different position, or a document-wide collision) -- mint, caller WARNs
    /// loudly with the candidate ids.
    MintAmbiguous {
        minted: EntityUri,
        candidates: Vec<EntityUri>,
    },
    /// Genuinely new block -- mint a fresh id.
    MintFresh { minted: EntityUri },
}

impl MatchVerdict {
    /// The minted incoming id this verdict concerns.
    pub fn minted(&self) -> &EntityUri {
        match self {
            MatchVerdict::Remap { minted, .. }
            | MatchVerdict::MintAmbiguous { minted, .. }
            | MatchVerdict::MintFresh { minted } => minted,
        }
    }
}

/// Inputs to a matching decision. `existing` is the store's CURRENT children
/// (PR #81 invariant -- NOT the diff base, which desyncs in the duplicating
/// case); `incoming` is document-order, parents-first.
pub struct MatchContext<'a> {
    pub document_uri: &'a EntityUri,
    pub existing: &'a [ExistingChild],
    pub incoming: &'a [IncomingIdentity],
    pub situation: MatchSituation,
}

/// Decide, per minted (id-less) incoming headline, whether it reconciles onto a
/// store twin or mints. Implementations MUST honour the contract:
/// - **1:1 partial matching**: no `onto` id claimed by two verdicts, and ids
///   the incoming set already matches verbatim are never re-remapped.
/// - **authored ids are never minted**: only `incoming` blocks with `minted ==
///   true` appear as a verdict's `minted` id.
/// - **exhaustiveness**: every minted incoming block receives exactly one
///   verdict (parse, don't validate -- ambiguity is a variant, not an
///   omission).
///
/// Async + `Result` keep the door open for future strategies that do embedding
/// lookups / LLM adjudication, and keep fail-loud (a strategy that cannot
/// decide errs, it never guesses silently).
#[async_trait]
pub trait BlockMatchStrategy: Send + Sync {
    /// Provenance tag recorded alongside the decision.
    fn id(&self) -> &'static str;
    async fn match_blocks(&self, ctx: MatchContext<'_>) -> Result<Vec<MatchVerdict>>;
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

    /// Seed every row among `ids` the authority holds with one batch read. An
    /// id it does not hold stays unseeded, so a later [`get`](Self::get) of it
    /// still point-reads and follows a merge redirect.
    pub async fn prefetch_batch(
        &mut self,
        reader: &dyn BlockReader,
        ids: &[EntityUri],
    ) -> Result<()> {
        let wanted: Vec<EntityUri> = ids
            .iter()
            .filter(|id| !self.rows.contains_key(*id))
            .cloned()
            .collect();
        for block in reader.get_blocks_authoritative(&wanted).await? {
            self.rows.insert(block.id.clone(), Some(block));
        }
        Ok(())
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

/// Check if any of the given block IDs already exist under a DIFFERENT
/// document. Returns `(stored block, owning_doc_uri)` for each conflict
/// found; the stored block is the baseline an adopting ingest clears
/// against.
///
/// A block's document is its nearest `Page` ancestor, as
/// [`holon_api::blocks_by_document`] attributes it; a page is a document
/// root and never a conflict, and a block no page owns belongs to
/// [`EntityUri::no_parent`].
///
/// The ancestor walk stops after [`MAX_PAGE_WALK`] blocks. A block that far
/// below its page is attributed to `no_parent` and so reported as foreign
/// to any other `expected_doc_uri`, which makes the ingest adopt it as an
/// update instead of a create; `nearest_page_ancestor` logs the break at
/// ERROR and the ingest continues.
///
/// Each id is answered once, in first-seen order, however often it is asked.
///
/// Every file ingest asks this about the file's new ids, so it reads only
/// those rows and their ancestors: a cost that grows with the store makes
/// a vault's boot quadratic in its size.
pub async fn find_foreign_blocks(
    reader: &dyn BlockReader,
    block_ids: &[EntityUri],
    expected_doc_uri: &EntityUri,
) -> Result<Vec<(Block, EntityUri)>> {
    let mut rows = BlockRowMemo::new();
    let mut conflicts = Vec::new();
    let mut asked = std::collections::BTreeSet::new();
    for id in block_ids {
        if !asked.insert(id) {
            continue;
        }
        // A merged-away id answers with its survivor, which is a different
        // block than the one asked about.
        let Some(block) = reader
            .get_block_authoritative(id)
            .await?
            .filter(|b| b.id == *id && !b.is_page())
        else {
            continue;
        };
        rows.prefetch(id, block.clone());
        let doc = match nearest_page_ancestor(reader, &block.parent_id, &mut rows, None).await? {
            PageAncestor::Page(page) => page.id,
            PageAncestor::NoOwner | PageAncestor::StartAbsent | PageAncestor::Broken(_) => {
                EntityUri::no_parent()
            }
        };
        if doc != *expected_doc_uri {
            conflicts.push((block, doc));
        }
    }
    Ok(conflicts)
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
/// A cycle is disclosed loudly and answered `Broken` rather than `Err`: the
/// `home_by` combinator treats an authority error as stream-fatal, and killing
/// write-back for the whole vault is worse than homing one corrupt chain
/// nowhere — which is also what the depth bound silently returned before.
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
