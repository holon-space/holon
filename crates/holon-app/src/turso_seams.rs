//! Turso-backed org-sync seams + the OrgMode DI module (composition root).
//!
//! `CacheBlockReader` / `LiveDocumentManager` are the Turso counterparts of
//! the Loro seams in [`crate::loro_seams`]. They implement holon-orgmode's
//! backend-blind `BlockReader` / `DocumentManager` ports over `QueryableCache`,
//! matview-fed `LiveData`, and raw `DbHandle` SQL — all Turso-side machinery
//! that only the app wiring crate may name (ADR 0004). `OrgModeModule` is the
//! Turso container's registration of those seams plus the org schema/DDL and
//! provider wiring; holon-orgmode itself stays backend-blind
//! (`register_org_file_sync_core`).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use fluxdi::Injector;
use fluxdi::Module;
use fluxdi::Provider;
use fluxdi::Shared;
use holon::core::queryable_cache::QueryableCache;
use holon::core::sql_block_operations::SqlBlockOperations;
use holon::storage::BLOCK_READ_TABLE;
use holon::storage::BLOCK_WRITE_TABLE;
use holon::storage::DbHandle;
use holon::storage::HYDRATED_BLOCK_COLUMNS;
use holon::storage::schema_module::SchemaModule;
use holon_api::Change;
use holon_api::EntityUri;
use holon_api::block::Block;
use holon_api::block::blocks_by_document;
use holon_core::CrudAuthority;
use holon_core::OperationProvider;
use holon_core::OperationWrapper;
use holon_core::SyncTokenStore;
use holon_core::SyncableProvider;
use holon_filesystem::BlockReader;
use holon_filesystem::DocumentManager;
use holon_filesystem::File;
use holon_orgmode::AssetSeedGate;
use holon_orgmode::OrgModeSyncProvider;
use holon_orgmode::di::FileSyncStarted;
use holon_orgmode::di::OrgModeConfig;
use holon_orgmode::di::register_org_file_sync_core;
use holon_orgmode::di::seed_default_org_assets;
use holon_profiles::TypeRegistry;
use holon_turso::schema_modules::BlockSchemaModule;

use crate::ordered_block_crud::OrderedBlockCrud;

/// Ids per statement of a batched authoritative read; well under SQLite's
/// bound-parameter limit.
const AUTHORITATIVE_BATCH_CHUNK: usize = 500;

/// BlockReader backed by `QueryableCache<Block>`.
///
/// Reads bypass `cache.get_all()` because edge-typed fields like `tags`
/// live in junction tables (`block_tags`, `block_requires`) — a plain
/// `SELECT * FROM block` returns rows with `tags = []` and consumers like
/// the org renderer silently drop the headline tag. Instead, every read
/// goes through `load_all_blocks_with_hydration` which adds correlated
/// subqueries against the junctions so the materialized `Block` values
/// arrive with edge fields populated.
///
/// Junction-aware hydration in this read path also means downstream code
/// (renderer, MCP, link-provider, …) never has to know about junction
/// tables — that storage split stays Turso's concern.
pub struct CacheBlockReader {
    cache: Arc<QueryableCache<Block>>,
    /// Phase 5 keystone: the convergent block feed, drives
    /// `wait_for_blocks_in_feed` (the positional cache catch-up that replaced
    /// the `event_acks` watermark wait). `None` for backends without a feed.
    block_feed: Option<Arc<holon::sync::LiveData<Block>>>,
}

impl CacheBlockReader {
    pub fn new(cache: Arc<QueryableCache<Block>>) -> Self {
        Self {
            cache,
            block_feed: None,
        }
    }

    /// The identity `id` was merged into, following redirect chains, or `None`
    /// when nobody merged it away. Consulted only when a block lookup MISSES.
    /// Fails loud on a cycle — `merge_blocks` refuses to create one, so
    /// reaching it means the table was corrupted.
    async fn follow_merge_redirect(&self, id: &EntityUri) -> anyhow::Result<Option<EntityUri>> {
        let mut current = id.to_string();
        let mut chain = vec![current.clone()];
        loop {
            let mut params = std::collections::HashMap::new();
            params.insert(
                "from_id".to_string(),
                holon_api::Value::String(current.clone()),
            );
            let rows = self
                .cache
                .db_handle()
                .query(
                    "SELECT to_id FROM block_redirects WHERE from_id = $from_id",
                    params,
                )
                .await
                .map_err(|e| anyhow::anyhow!("[CacheBlockReader] redirect lookup for {id}: {e}"))?;
            let Some(next) = rows.into_iter().next().and_then(|r| {
                r.get("to_id")
                    .and_then(|v| v.as_string())
                    .map(str::to_string)
            }) else {
                break;
            };
            if chain.contains(&next) {
                anyhow::bail!(
                    "block_redirects holds a cycle reached from {id}: {} -> {next}",
                    chain.join(" -> ")
                );
            }
            chain.push(next.clone());
            current = next;
        }
        if chain.len() == 1 {
            return Ok(None);
        }
        // ALLOW(entity_uri_from_raw): id read back from a block_redirects row
        Ok(Some(EntityUri::from_raw(&current)))
    }

    /// Phase 5 keystone: wire the convergent `LiveData<Block>` feed so
    /// `wait_for_blocks_in_feed` can prove the positional catch-up condition.
    pub fn with_block_feed(mut self, block_feed: Arc<holon::sync::LiveData<Block>>) -> Self {
        self.block_feed = Some(block_feed);
        self
    }

    /// Load every block from `block_raw` with edge-typed fields hydrated
    /// via correlated subquery against `block_tags`. Add more junction
    /// joins here as new edge fields appear.
    ///
    /// Returns `Vec<Block>` with `block.tags` populated. Skipping the cache's
    /// generic `SELECT *` keeps the contract uniform: every consumer of
    /// `BlockReader` sees the same hydrated shape.
    ///
    /// Why `block_raw` and not the `block` matview: matview rows propagate
    /// via CDC, which lags the underlying SQL write by an unbounded window.
    /// `on_block_changed` runs on an `events` CDC delivery whose source
    /// transaction has already committed to `block_raw`, but the `block`
    /// matview may not yet reflect it. Reading the matview here renders a
    /// stale snapshot and writes a stale org file. Same race class as
    /// inv-viewmodel-root-matches-render-expr (`block_with_query_source.sql` →
    /// `block_raw`); see devlog/2026-05-05-110315.md.
    async fn load_all_blocks_with_hydration(&self) -> anyhow::Result<Vec<Block>> {
        let sql = format!(
            "SELECT {HYDRATED_BLOCK_COLUMNS} FROM {BLOCK_WRITE_TABLE} b ORDER BY \
             b.sort_key, b.id"
        );

        let rows = self
            .cache
            .db_handle()
            .query(&sql, std::collections::HashMap::new())
            .await
            .map_err(|e| anyhow::anyhow!("[CacheBlockReader] hydrating SELECT failed: {e}"))?;

        // NOTE: must go through `Block: TryFrom<HashMap<String, Value>>`,
        // NOT `Block: TryFromEntity`. `tags` is `#[serde(skip, default)]`,
        // and the `Entity` derive treats that as "skip serialization" — so
        // the derived `from_entity` would silently leave `tags` empty even
        // when the row carries a populated `tags` JSON array. The hand-rolled
        // `TryFrom` impl in `holon-api/src/block.rs` parses the column.
        rows.into_iter()
            .map(|row| {
                Block::try_from(row).map_err(|e| {
                    anyhow::anyhow!("[CacheBlockReader] Block::try_from row failed: {e}")
                })
            })
            .collect()
    }
}

/// Drops from `changes` the deletion of each row whose page is or holds a
/// share: its page stays when the file goes, and the row holds the base that a
/// returning file is compared with.
async fn keep_rows_of_shares(
    changes: &mut Vec<Change<File>>,
    rows: &DbHandle,
    mounts: &dyn holon_filesystem::MountRegistry,
) {
    let mut kept = Vec::with_capacity(changes.len());
    for change in changes.drain(..) {
        if let Change::Deleted { id, .. } = &change {
            match row_is_of_a_share(id, rows, mounts).await {
                Ok(false) => {}
                Ok(true) => continue,
                Err(e) => {
                    tracing::error!(
                        "[file cache feed] the row {id} of a missing file stays: {e:#}"
                    );
                    continue;
                }
            }
        }
        kept.push(change);
    }
    *changes = kept;
}

async fn row_is_of_a_share(
    file: &str,
    rows: &DbHandle,
    mounts: &dyn holon_filesystem::MountRegistry,
) -> anyhow::Result<bool> {
    let params = HashMap::from([("id".to_string(), holon_api::Value::String(file.to_string()))]);
    let found = rows
        .query("SELECT document_id FROM file WHERE id = $id", params)
        .await
        .map_err(|e| anyhow::anyhow!("read the page of the row: {e}"))?;
    match found.first().and_then(|row| row.get("document_id")) {
        Some(holon_api::Value::String(page)) if !page.is_empty() => {
            mounts
                .holds_mount(&File::parse_document_id(page.as_str())?)
                .await
        }
        _ => Ok(false),
    }
}

#[async_trait::async_trait]
impl BlockReader for CacheBlockReader {
    async fn get_blocks(&self, doc_id: &EntityUri) -> anyhow::Result<Vec<Block>> {
        // Phase 5: push the doc-scoped BFS into SQL via a recursive CTE on
        // `block_raw`. Replaces `load_all_blocks_with_hydration` + in-Rust
        // BFS — that combination fired ~26×/sec on the
        // `on_block_changed → render_file_by_doc_id` path (one full table
        // scan per Loro→SQL block apply). The CTE walks down from
        // `doc_id`'s direct children, excluding any block tagged `Page`
        // (sub-document boundary; the Rust BFS did the same by skipping
        // `block.is_page()`). Depth bound 100 matches existing
        // `find_document_uri` shape.
        //
        // The `Page` test is `NOT EXISTS` over `block_tags`, not a `LEFT JOIN`
        // anti-join. It must key on `b.id` — the child about to be admitted —
        // and keeping it a subquery makes that unmistakable: a `LEFT JOIN`
        // spelling invites keying it on the CTE row instead, which admits the
        // `Page` itself (`doc_membership_page_boundary_below_root`). It also
        // keeps the recursive arm free of the `LEFT JOIN` shape that fails to
        // terminate on newer Turso (`recursive_cte_shape_architecture`).
        let sql = format!(
            "WITH RECURSIVE descendants(id, depth_acc) AS ( SELECT b.id, 0 FROM {table} b WHERE \
             b.parent_id = $doc_id AND NOT EXISTS (SELECT 1 FROM block_tags bt WHERE bt.block_id \
             = b.id AND bt.tag = 'Page') UNION ALL SELECT b.id, d.depth_acc + 1 FROM {table} b \
             JOIN descendants d ON b.parent_id = d.id WHERE NOT EXISTS (SELECT 1 FROM block_tags \
             bt WHERE bt.block_id = b.id AND bt.tag = 'Page') AND d.depth_acc < 100 ) SELECT \
             {HYDRATED_BLOCK_COLUMNS} FROM {table} b JOIN descendants d ON \
             d.id = b.id ORDER BY b.sort_key, b.id",
            table = BLOCK_WRITE_TABLE,
        );

        let mut params = std::collections::HashMap::new();
        params.insert(
            "doc_id".to_string(),
            holon_api::Value::String(doc_id.to_string()),
        );

        let rows = self
            .cache
            .db_handle()
            .query(&sql, params)
            .await
            .map_err(|e| anyhow::anyhow!("[CacheBlockReader::get_blocks] CTE query failed: {e}"))?;

        // Same Block::try_from path as load_all_blocks_with_hydration — the
        // derived TryFromEntity would silently leave `tags` empty because
        // of `#[serde(skip, default)]`. See block_two_deserializers memory.
        let blocks: Vec<Block> = rows
            .into_iter()
            .map(|row| {
                Block::try_from(row).map_err(|e| {
                    anyhow::anyhow!(
                        "[CacheBlockReader::get_blocks] Block::try_from row failed: {e}"
                    )
                })
            })
            .collect::<anyhow::Result<Vec<Block>>>()?;
        Ok(blocks)
    }

    async fn doc_block_topology(
        &self,
        doc_id: &EntityUri,
    ) -> anyhow::Result<Vec<(EntityUri, EntityUri)>> {
        // The SAME membership CTE as `get_blocks` — identical `Page`-boundary
        // exclusion and identical depth bound, so the two can never disagree
        // about who belongs to a document — with every hydrated column, every
        // edge subquery and the ORDER BY dropped. Only `parent_id` is carried
        // beyond the id, because the gate compares shape and nothing else.
        let sql = format!(
            "WITH RECURSIVE descendants(id, depth_acc) AS ( SELECT b.id, 0 FROM {table} b WHERE \
             b.parent_id = $doc_id AND NOT EXISTS (SELECT 1 FROM block_tags bt WHERE bt.block_id \
             = b.id AND bt.tag = 'Page') UNION ALL SELECT b.id, d.depth_acc + 1 FROM {table} b \
             JOIN descendants d ON b.parent_id = d.id WHERE NOT EXISTS (SELECT 1 FROM block_tags \
             bt WHERE bt.block_id = b.id AND bt.tag = 'Page') AND d.depth_acc < 100 ) SELECT \
             b.id, b.parent_id FROM {table} b JOIN descendants d ON d.id = b.id",
            table = BLOCK_WRITE_TABLE,
        );

        let mut params = std::collections::HashMap::new();
        params.insert(
            "doc_id".to_string(),
            holon_api::Value::String(doc_id.to_string()),
        );

        let rows = self
            .cache
            .db_handle()
            .query(&sql, params)
            .await
            .map_err(|e| {
                anyhow::anyhow!("[CacheBlockReader::doc_block_topology] CTE query failed: {e}")
            })?;

        rows.into_iter()
            .map(|row| {
                let field = |name: &str| match row.get(name) {
                    Some(holon_api::Value::String(s)) => Ok(s.clone()),
                    other => anyhow::bail!(
                        "[CacheBlockReader::doc_block_topology] topology row for {doc_id} carried \
                         no string `{name}` (got {other:?}) — refusing to report a partial shape, \
                         which would let the write-back gate pass on an incomplete document"
                    ),
                };
                let parse = |raw: String| {
                    EntityUri::parse(&raw).map_err(|e| {
                        anyhow::anyhow!(
                            "[CacheBlockReader::doc_block_topology] topology row for {doc_id} \
                             carried an unparseable uri {raw:?}: {e}"
                        )
                    })
                };
                Ok((parse(field("id")?)?, parse(field("parent_id")?)?))
            })
            .collect()
    }

    async fn get_blocks_authoritative(&self, ids: &[EntityUri]) -> anyhow::Result<Vec<Block>> {
        let mut found = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(AUTHORITATIVE_BATCH_CHUNK) {
            let names: Vec<String> = (0..chunk.len()).map(|i| format!("$id{i}")).collect();
            let sql = format!(
                "SELECT {HYDRATED_BLOCK_COLUMNS} FROM {BLOCK_WRITE_TABLE} b WHERE b.id IN ({})",
                names.join(", ")
            );
            let params = chunk
                .iter()
                .enumerate()
                .map(|(i, id)| (format!("id{i}"), holon_api::Value::String(id.to_string())))
                .collect();
            let rows = self
                .cache
                .db_handle()
                .query(&sql, params)
                .await
                .map_err(|e| {
                    anyhow::anyhow!(
                        "[CacheBlockReader::get_blocks_authoritative] batch read of {} id(s) \
                         failed: {e}",
                        chunk.len()
                    )
                })?;
            for row in rows {
                found.push(Block::try_from(row).map_err(|e| {
                    anyhow::anyhow!(
                        "[CacheBlockReader::get_blocks_authoritative] Block::try_from row failed: \
                         {e}"
                    )
                })?);
            }
        }
        Ok(found)
    }

    async fn get_block_authoritative(&self, id: &EntityUri) -> anyhow::Result<Option<Block>> {
        // Single-block point read on the write authority (`block_raw`), edge-
        // hydrated identically to `get_blocks` (same COALESCE(json_group_array)
        // subqueries). `id` is the primary key → O(1) indexed lookup, NO
        // recursive CTE and NO read of the lagging `block` matview. This is the
        // per-edit refresh for the org-writeback incremental cache; it shares
        // `block_raw` authority with the cache's `get_blocks` seed.
        let sql = format!(
            "SELECT {HYDRATED_BLOCK_COLUMNS} FROM {table} b WHERE b.id = $id",
            table = BLOCK_WRITE_TABLE,
        );

        let mut params = std::collections::HashMap::new();
        params.insert("id".to_string(), holon_api::Value::String(id.to_string()));

        let rows = self
            .cache
            .db_handle()
            .query(&sql, params)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "[CacheBlockReader::get_block_authoritative] point read failed: {e}"
                )
            })?;

        match rows.into_iter().next() {
            Some(row) => {
                let block = Block::try_from(row).map_err(|e| {
                    anyhow::anyhow!(
                        "[CacheBlockReader::get_block_authoritative] Block::try_from row failed: \
                         {e}"
                    )
                })?;
                Ok(Some(block))
            }
            // MISS: the id may have been merged away by `merge_blocks`. Consult
            // the redirects and retry at the surviving identity. Deliberately
            // on the miss path only — a hit never pays for this.
            None => match self.follow_merge_redirect(id).await? {
                Some(surviving) => {
                    let block = Box::pin(self.get_block_authoritative(&surviving)).await?;
                    // The redirect named a block that no longer exists: the
                    // merge survivor was deleted, stranding every id merged
                    // into it. Fail loud rather than report the id as simply
                    // absent.
                    match block {
                        Some(block) => Ok(Some(block)),
                        None => anyhow::bail!(
                            "merge redirect {id} -> {surviving} ends at a block that no longer \
                             exists — the merge survivor was deleted"
                        ),
                    }
                }
                None => Ok(None),
            },
        }
    }

    async fn iter_documents_with_blocks(&self) -> anyhow::Result<Vec<(EntityUri, Vec<Block>)>> {
        let all_blocks = self.load_all_blocks_with_hydration().await?;
        Ok(blocks_by_document(&all_blocks))
    }

    /// Phase 1: load each file row's hash, document and read-only membership
    /// directly from the `file` table via raw SQL — bypasses the in-process
    /// file QueryableCache so we can read at controller startup, before CDC has
    /// replayed file events.
    async fn load_file_projections(
        &self,
    ) -> anyhow::Result<Vec<(holon_api::EntityUri, holon_filesystem::FileProjection)>> {
        let rows = self
            .cache
            .db_handle()
            .query(
                "SELECT id, content_hash, document_id, read_only_blocks, base_hash, \
                 exchange_inode FROM file",
                std::collections::HashMap::new(),
            )
            .await
            .map_err(|e| anyhow::anyhow!("[CacheBlockReader] load_file_projections failed: {e}"))?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let id = match row.get("id") {
                Some(holon_api::Value::String(s)) => s.clone(),
                _ => continue,
            };
            let hash = match row.get("content_hash") {
                Some(holon_api::Value::String(s)) => s.clone(),
                _ => String::new(),
            };
            let uri = holon_api::EntityUri::parse(&id).map_err(|e| {
                anyhow::anyhow!("[CacheBlockReader] file.id={id:?} not a valid EntityUri: {e}")
            })?;
            let document_id = match row.get("document_id") {
                Some(holon_api::Value::String(s)) if !s.is_empty() => Some(
                    File::parse_document_id(s)
                        .map_err(|e| anyhow::anyhow!("[CacheBlockReader] file {id}: {e:#}"))?,
                ),
                _ => None,
            };
            // A malformed membership must not read as "this file has none":
            // that is the shape that quietly makes an authoritative file's
            // blocks editable.
            let read_only_blocks = match row.get("read_only_blocks") {
                Some(holon_api::Value::String(s)) if !s.is_empty() => {
                    let ids: Vec<String> = serde_json::from_str(s).map_err(|e| {
                        anyhow::anyhow!(
                            "[CacheBlockReader] file.read_only_blocks of {id} is not a JSON array \
                             of block ids ({e}): {s:?}"
                        )
                    })?;
                    ids.iter()
                        .map(|b| holon_api::EntityUri::parse(b))
                        .collect::<std::result::Result<Vec<_>, _>>()
                        .map_err(|e| {
                            anyhow::anyhow!(
                                "[CacheBlockReader] file.read_only_blocks of {id} names a \
                                 non-EntityUri block: {e}"
                            )
                        })?
                }
                _ => Vec::new(),
            };
            let exchange_inode = match row.get("exchange_inode") {
                Some(holon_api::Value::String(s)) => Some(s.parse().map_err(|e| {
                    anyhow::anyhow!(
                        "[CacheBlockReader] file.exchange_inode of {id} is not an inode ({e}): \
                         {s:?}"
                    )
                })?),
                None | Some(holon_api::Value::Null) => None,
                Some(other) => anyhow::bail!(
                    "[CacheBlockReader] file.exchange_inode of {id} is not text: {other:?}"
                ),
            };
            out.push((
                uri,
                holon_filesystem::FileProjection {
                    content_hash: hash,
                    base_hash: match row.get("base_hash") {
                        Some(holon_api::Value::String(s)) => s.clone(),
                        _ => String::new(),
                    },
                    document_id,
                    read_only_blocks,
                    exchange_inode,
                },
            ));
        }
        Ok(out)
    }

    async fn wait_for_blocks_in_feed(&self, block_ids: &[String], timeout_ms: u64) -> bool {
        match &self.block_feed {
            Some(feed) => {
                let ids: Vec<String> = block_ids.to_vec();
                feed.wait_until(
                    move |m| ids.iter().all(|id| m.contains_key(id)),
                    std::time::Duration::from_millis(timeout_ms),
                )
                .await
            }
            None => true,
        }
    }

    async fn blocks_in_feed_count(&self, block_ids: &[String]) -> usize {
        match &self.block_feed {
            Some(feed) => {
                let m = feed.read();
                block_ids.iter().filter(|id| m.contains_key(*id)).count()
            }
            None => block_ids.len(),
        }
    }

    async fn persist_file_projection(
        &self,
        file_id: &holon_api::EntityUri,
        name: &str,
        parent_dir: &str,
        projection: &holon_filesystem::FileProjection,
    ) -> anyhow::Result<()> {
        if *projection == holon_filesystem::FileProjection::ended() {
            let id = || vec![file_id.as_str().into()];
            self.cache
                .db_handle()
                .transaction(vec![
                    (
                        "UPDATE file SET content_hash = '', document_id = NULL, \
                         read_only_blocks = NULL, base_hash = '', exchange_inode = NULL \
                         WHERE id = ? AND ingest_refusal IS NOT NULL"
                            .to_string(),
                        id(),
                    ),
                    (
                        "DELETE FROM file WHERE id = ? AND ingest_refusal IS NULL".to_string(),
                        id(),
                    ),
                ])
                .await
                .map_err(|e| {
                    anyhow::anyhow!("[CacheBlockReader] end the file row {file_id} failed: {e}")
                })?;
            return Ok(());
        }
        let document_id = match &projection.document_id {
            Some(uri) => Some(File::document_id_text(uri)?),
            None => None,
        };
        // One statement for hash AND membership: the next boot's fast path
        // arms on the hash and then REQUIRES the membership, so a row carrying
        // one without the other is a file whose blocks silently turn editable.
        let members = if projection.read_only_blocks.is_empty() {
            None
        } else {
            let ids: Vec<String> = projection
                .read_only_blocks
                .iter()
                .map(|b| b.to_string())
                .collect();
            Some(serde_json::to_string(&ids)?)
        };
        let mut statements = Vec::new();
        if let Some(document_id) = &document_id {
            statements.push((
                "UPDATE file SET document_id = NULL, content_hash = '', \
                 base_hash = CASE WHEN exchange_inode IS NULL THEN '' ELSE base_hash END \
                 WHERE document_id = ? AND id <> ?"
                    .to_string(),
                vec![document_id.as_str().into(), file_id.as_str().into()],
            ));
        }
        statements.push((
            // `name`/`parent_id` are deliberately absent from the update
            // list: `file.id` already encodes the path they spell, so they
            // cannot legitimately differ on a conflict, and leaving them
            // out keeps `OrgmodeSyncProvider` the sole authority for the
            // row's identity fields. This leg owns the projection columns
            // — and owns them TOGETHER, because a hash written without its
            // membership is the silent edits-accepted hole.
            "INSERT INTO file (id, name, parent_id, content_hash, document_id, \
                 read_only_blocks, base_hash, exchange_inode) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT(id) DO UPDATE SET content_hash = excluded.content_hash, \
                 document_id = excluded.document_id, \
                 read_only_blocks = excluded.read_only_blocks, \
                 base_hash = excluded.base_hash, \
                 exchange_inode = excluded.exchange_inode"
                .to_string(),
            vec![
                file_id.as_str().into(),
                name.into(),
                parent_dir.into(),
                projection.content_hash.as_str().into(),
                document_id.into(),
                members.into(),
                projection.base_hash.as_str().into(),
                projection
                    .exchange_inode
                    .map(|inode| inode.to_string())
                    .into(),
            ],
        ));
        self.cache
            .db_handle()
            .transaction(statements)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "[CacheBlockReader] persist_file_projection of {file_id} failed: {e}"
                )
            })?;
        Ok(())
    }

    async fn record_file_hash(
        &self,
        file_id: &holon_api::EntityUri,
        hash: &str,
        base_hash: &str,
    ) -> anyhow::Result<()> {
        let updated = self
            .cache
            .db_handle()
            .execute_values(
                holon_filesystem::RECORD_FILE_HASH_SQL,
                vec![
                    holon_api::Value::String(hash.to_string()),
                    holon_api::Value::String(base_hash.to_string()),
                    holon_api::Value::String(file_id.to_string()),
                ],
            )
            .await
            .map_err(|e| anyhow::anyhow!("[CacheBlockReader] record_file_hash failed: {e}"))?;
        anyhow::ensure!(
            updated == 1,
            "[CacheBlockReader] record_file_hash updated {updated} rows of {file_id}, expected its one row"
        );
        Ok(())
    }

    async fn load_ingest_refusals(
        &self,
    ) -> anyhow::Result<Vec<(holon_api::EntityUri, holon_filesystem::IngestRefusal)>> {
        let rows = self
            .cache
            .db_handle()
            .query(
                "SELECT id, ingest_refusal FROM file WHERE ingest_refusal IS NOT NULL",
                std::collections::HashMap::new(),
            )
            .await
            .map_err(|e| anyhow::anyhow!("[CacheBlockReader] load_ingest_refusals failed: {e}"))?;
        rows.iter()
            .map(|row| {
                let (Some(holon_api::Value::String(id)), Some(holon_api::Value::String(cell))) =
                    (row.get("id"), row.get("ingest_refusal"))
                else {
                    anyhow::bail!(
                        "[CacheBlockReader] a file row's ingest refusal is not text: {row:?}"
                    );
                };
                let uri = holon_api::EntityUri::parse(id).map_err(|e| {
                    anyhow::anyhow!("[CacheBlockReader] file.id={id:?} not a valid EntityUri: {e}")
                })?;
                let refusal = parse_ingest_refusal(cell).map_err(|e| {
                    anyhow::anyhow!(
                        "[CacheBlockReader] file.ingest_refusal of {id} ({e:#}): {cell:?}"
                    )
                })?;
                Ok((uri, refusal))
            })
            .collect()
    }

    async fn record_ingest_refusal(
        &self,
        file_id: &holon_api::EntityUri,
        name: &str,
        parent_dir: &str,
        refusal: &holon_filesystem::IngestRefusal,
    ) -> anyhow::Result<()> {
        let modified_ns = u64::try_from(
            refusal
                .signature
                .0
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos(),
        )?;
        let cell = serde_json::json!({
            "format": refusal.format,
            "reason": refusal.reason,
            "modified_ns": modified_ns,
            "len": refusal.signature.1,
        });
        self.cache
            .db_handle()
            .execute_values(
                "INSERT INTO file (id, name, parent_id, ingest_refusal) VALUES (?, ?, ?, ?) \
                 ON CONFLICT(id) DO UPDATE SET ingest_refusal = excluded.ingest_refusal",
                vec![
                    holon_api::Value::String(file_id.to_string()),
                    holon_api::Value::String(name.to_string()),
                    holon_api::Value::String(parent_dir.to_string()),
                    holon_api::Value::String(cell.to_string()),
                ],
            )
            .await
            .map_err(|e| anyhow::anyhow!("[CacheBlockReader] record_ingest_refusal failed: {e}"))?;
        Ok(())
    }

    async fn clear_ingest_refusal(&self, file_id: &holon_api::EntityUri) -> anyhow::Result<()> {
        self.cache
            .db_handle()
            .execute_values(
                "UPDATE file SET ingest_refusal = NULL WHERE id = ?",
                vec![holon_api::Value::String(file_id.to_string())],
            )
            .await
            .map_err(|e| anyhow::anyhow!("[CacheBlockReader] clear_ingest_refusal failed: {e}"))?;
        Ok(())
    }
}

fn parse_ingest_refusal(cell: &str) -> anyhow::Result<holon_filesystem::IngestRefusal> {
    let v: serde_json::Value = serde_json::from_str(cell)?;
    let text = |key: &str| {
        v[key]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("`{key}` is not text"))
    };
    let number = |key: &str| {
        v[key]
            .as_u64()
            .ok_or_else(|| anyhow::anyhow!("`{key}` is not an unsigned integer"))
    };
    Ok(holon_filesystem::IngestRefusal {
        format: text("format")?,
        reason: text("reason")?,
        signature: (
            std::time::UNIX_EPOCH + std::time::Duration::from_nanos(number("modified_ns")?),
            number("len")?,
        ),
    })
}

/// DocumentManager backed by CDC-driven LiveData over page blocks.
///
/// All reads (`find_by_parent_and_name`, `get_by_id`) are in-memory lookups
/// against a `LiveData<Block>` that stays current via a Turso materialized
/// view CDC stream over blocks whose `tags` JSON list contains `"Page"`.
/// Writes go through `SqlOperationProvider` (SQL); the matview
/// CDC automatically propagates them into the LiveData.
pub struct LiveDocumentManager {
    live: Arc<holon::sync::LiveData<Block>>,
    /// The authoritative block-write seam — Loro-first under `Consolidator::
    /// Upstream`, direct SQL under `Store`. Doc-level metadata (`#+TODO:`,
    /// `#+TITLE:`, the root body) is block state like any other, so it must
    /// travel this way; a direct SQL write is reverted by the very next
    /// Loro→SQL projection, which nulls every property Loro does not have.
    ordering: Arc<dyn holon_core::block_ordering::BlockOrdering>,
    /// Serializes find-then-create against itself so two concurrent
    /// `get_or_create_by_name_chain` calls for the same `(parent_id, title)`
    /// can't both miss the LiveData lookup and INSERT distinct UUIDs. The
    /// previous safeguard was `idx_block_document_unique` (UNIQUE on
    /// `(parent_id, name)`), which was dropped when `name` became a tag.
    create_lock: Arc<tokio::sync::Mutex<()>>,
}

impl LiveDocumentManager {
    /// Create a LiveDocumentManager backed by a materialized view over document
    /// blocks.
    pub async fn new(
        ordering: Arc<dyn holon_core::block_ordering::BlockOrdering>,
        db_handle: holon::storage::DbHandle,
    ) -> anyhow::Result<Self> {
        let matview_mgr =
            holon::sync::MatviewManager::new(db_handle, Arc::new(tokio::sync::Mutex::new(())));

        // Match any block that has the "Page" tag in the block_tags junction
        // table.
        let watch_sql = format!(
            "SELECT b.* FROM {BLOCK_READ_TABLE} b JOIN block_tags bt ON bt.block_id = b.id WHERE \
             bt.tag = 'Page'"
        );
        let result = matview_mgr.watch(&watch_sql).await?;

        let live = holon::sync::LiveData::new(
            result.initial_rows,
            |row| {
                row.get("id")
                    .and_then(|v| v.as_string())
                    .map(|s| s.to_string())
                    .ok_or_else(|| anyhow::anyhow!("document block row missing 'id'"))
            },
            |row| Block::try_from(row.clone()).map_err(|e| anyhow::anyhow!("{}", e)),
        );
        live.subscribe("document_blocks", result.stream);

        tracing::info!(
            "[LiveDocumentManager] Watching {} document blocks via matview",
            live.read().len()
        );

        Ok(Self {
            live,
            ordering,
            create_lock: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    /// Insert a page row through the ordering authority and mirror it into
    /// LiveData. Caller holds `create_lock` and has already decided (by title
    /// or by id) that this page should be created — this method performs only
    /// the write.
    async fn insert_page(&self, doc: Block) -> anyhow::Result<Block> {
        use holon_orgmode::build_block_params;

        // Route document creation events to the document's own ID.
        // _routing_doc_uri is only event routing metadata (not stored in DB) —
        // it tells FileSyncController which file to re-render.
        // Rebased onto main's `previous: Option<&Block>` signature: `None`
        // here because a page create has no prior state to reconcile against.
        let params = build_block_params(&doc, &doc.parent_id, &doc.id, None);

        // Authority-only birth (ADR 0030): a page is a block, so it is born
        // through the ordering authority carrying a minted position, exactly
        // like every other block create. Routing this create straight at the
        // command bus left the row on the SQL column default `sort_key` "A0",
        // which is NOT a position (`is_minted_key` rejects it) — the doc root
        // then sorted arbitrarily against its sibling roots and nothing ever
        // re-minted it.
        //
        // Two arms, mirroring the ingest path's `flush_pending_creates`. The
        // `BlockOrdering` wired in BOTH modes is `SqlBlockOperations`; which
        // arm answers depends on whether its cell registry claims the create:
        //
        // - Loro: the Loro cell registry persists the block (it owns the
        //   fractional index) and reports `true`.
        // - SqlOnly: no cell-routed create exists, the registry reports
        //   `false`, and `update_in_tree` writes the row — minting the key via
        //   `new_child_anchor` and landing it through `create_row`, so key and
        //   row share one transaction and the row is never observable unkeyed.
        //
        // `create_row` is also what runs the ADR 0029 D1b identity gate
        // (`identity_minter().mint(CarriedId::from_stored(..))`), which refuses
        // to upsert one page's row over another's identity. Reaching the write
        // by any route that skips it — e.g. the batch seam — would turn a
        // guarded upsert into an unguarded one.
        let persisted = self
            .ordering
            .create_in_tree(
                &doc.parent_id,
                None,
                &doc.id,
                doc.to_block_content(),
                &doc.properties,
                &holon_api::BlockEdges::of(&doc),
            )
            .await
            .map_err(|e| anyhow::anyhow!("insert_page create_in_tree({}): {e:#}", doc.id))?;
        if !persisted {
            // `update_in_tree` tags its writes `EventOrigin::Org`, the origin
            // this flow needs: page creation is triggered by
            // `FileSyncController::on_file_changed`, and the
            // `LoroSyncController` inbound gate routes `Org` to `Apply` rather
            // than dropping it as a generic SQL-direct write.
            self.ordering
                .update_in_tree(params)
                .await
                .map_err(|e| anyhow::anyhow!("insert_page({}): {e:#}", doc.id))?;
        }

        self.live
            .insert(doc.id.as_str().to_string(), Arc::new(doc.clone()));
        Ok(doc)
    }

    /// Write `doc`'s title into the untitled placeholder row holding its id
    /// (`holon_api::Recognition::UnnamedPlaceholder`): the create completes the
    /// row rather than adding a second one. A placeholder under another parent
    /// is refused, since completing it would put the page elsewhere.
    async fn complete_placeholder(&self, placeholder: Block, doc: Block) -> anyhow::Result<Block> {
        use holon_orgmode::build_block_params;
        anyhow::ensure!(
            placeholder.parent_id == doc.parent_id,
            "page {:?} at {}: the untitled placeholder holding that id sits under {}, not under \
             {}",
            doc.title(),
            doc.id,
            placeholder.parent_id,
            doc.parent_id
        );
        let mut params = build_block_params(&doc, &doc.parent_id, &doc.id, Some(&placeholder));
        // As in `update_metadata`: position is owned by the hierarchy and
        // `content_type` by the projector.
        params.remove("parent_id");
        params.remove("content_type");
        self.ordering
            .update_in_tree(params)
            .await
            .map_err(|e| anyhow::anyhow!("complete_placeholder({}): {e:#}", doc.id))?;
        self.live
            .insert(doc.id.as_str().to_string(), Arc::new(doc.clone()));
        Ok(doc)
    }
}

#[async_trait::async_trait]
impl DocumentManager for LiveDocumentManager {
    async fn find_by_parent_and_name(
        &self,
        parent_id: &EntityUri,
        title: &str,
    ) -> anyhow::Result<Option<Block>> {
        holon_filesystem::page_at_position(
            self.live.read().values().map(|d| &**d),
            parent_id,
            title,
        )
    }

    async fn create(&self, doc: Block) -> anyhow::Result<Block> {
        // Serialize against concurrent creates so two callers asking for the
        // same `(parent_id, title)` page can't both observe LiveData empty
        // and both INSERT distinct UUIDs. Inside the lock, re-check LiveData;
        // if the page now exists (CDC may have caught up while we were
        // waiting), return the existing entry.
        let _guard = self.create_lock.lock().await;
        if let Some(existing) = self
            .find_by_parent_and_name(&doc.parent_id, &doc.title())
            .await?
        {
            tracing::debug!(
                "[LiveDocumentManager] Page {:?} already exists as {} (skipping create)",
                doc.title(),
                existing.id,
            );
            return Ok(existing);
        }

        self.insert_page(doc).await
    }

    async fn create_forcing_id(&self, doc: Block) -> anyhow::Result<Block> {
        // Authoritative `#+ID` path (see trait docs): honor `doc.id` and NEVER
        // substitute a same-`(parent, title)` placeholder. We still hold the
        // create lock and re-check by ID so a concurrent create of this exact
        // page can't race the same PK, but we deliberately skip the
        // `(parent, title)` de-dup that `create` performs — that de-dup is what
        // let an earlier sibling's random-id placeholder hijack the file's id.
        let _guard = self.create_lock.lock().await;
        match self.get_by_id(&doc.id).await? {
            None => self.insert_page(doc).await,
            Some(existing) if existing.title().trim().is_empty() => {
                self.complete_placeholder(existing, doc).await
            }
            Some(existing)
                if existing.parent_id == doc.parent_id
                    && holon_api::PageTitleKey::of(&existing.title())
                        == holon_api::PageTitleKey::of(&doc.title()) =>
            {
                Ok(existing)
            }
            Some(existing) => anyhow::bail!(
                "page {:?} under {} takes id {}, but that id holds page {:?} under {}",
                doc.title(),
                doc.parent_id,
                doc.id,
                existing.title(),
                existing.parent_id
            ),
        }
    }

    async fn get_by_id(&self, id: &EntityUri) -> anyhow::Result<Option<Block>> {
        let docs = self.live.read();
        Ok(docs.get(id.as_str()).map(|d| (**d).clone()))
    }

    async fn update_metadata(&self, doc: &Block) -> anyhow::Result<()> {
        use holon_orgmode::build_block_params;
        let mut params = build_block_params(doc, &doc.parent_id, &doc.id, None);
        // `doc.properties` is authoritative for doc-level metadata, but
        // `build_block_params` only emits keys that are PRESENT — and the
        // SQL provider's property merge can't clear what isn't mentioned.
        // Emit a `Value::REMOVED` sentinel for every property the
        // previously-known doc had that the new doc no longer carries
        // (e.g. `todo_keywords` after the `#+TODO:` header was deleted).
        if let Some(old) = self.live.read().get(doc.id.as_str()).cloned() {
            for key in old.properties.keys() {
                if !doc.properties.contains_key(key) && !params.contains_key(key.as_str()) {
                    params.insert(key.as_str().into(), holon_api::Value::REMOVED);
                }
            }
        }
        // A doc-root's parent and position are owned by the page hierarchy, not
        // by its header metadata — leave them out so the update seam cannot
        // read a re-parent intent out of a `#+TODO:` change.
        params.remove("parent_id");
        // `content_type` is birth state whose only SQL writer is the Loro→SQL
        // projector (invariant 4); the cell registry declines it, so leaving it
        // in the bag would write the SQL projection directly.
        params.remove("content_type");
        // Route through the authoritative block-write seam, NOT the SQL
        // command bus: under Loro authority the projector diffs Loro against
        // the SQL row and emits a `Value::REMOVED` sentinel for every property
        // Loro does not carry, so an SQL-direct write of `todo_keywords` is
        // reverted within the same ingest.
        self.ordering
            .update_in_tree(params)
            .await
            .map_err(|e| anyhow::anyhow!("update_metadata({}): {e:#}", doc.id))?;
        // Update in-memory cache
        self.live
            .insert(doc.id.as_str().to_string(), Arc::new(doc.clone()));
        Ok(())
    }
}

/// ServiceModule for OrgMode integration (Turso container).
///
/// Registers OrgMode-specific services in the DI container.
/// Loro services are NOT registered here — they come from LoroModule (if
/// enabled).
///
/// OrgMode will detect if LoroBlockOperations is available in DI and use it;
/// otherwise it falls back to SqlOperationProvider.
pub struct OrgModeModule;

impl Module for OrgModeModule {
    // arch-gap: PN-DI-READS
    fn configure(&self, injector: &Injector) -> std::result::Result<(), fluxdi::Error> {
        use tracing::error;
        use tracing::info;

        info!("[OrgModeModule] register_services called");

        register_org_file_sync_core(injector)?;

        // Register OrgModeSyncProvider as a factory
        injector.provide::<OrgModeSyncProvider>(Provider::root_async(async |resolver| {
            let config = resolver.resolve::<OrgModeConfig>();
            let token_store = resolver
                .try_resolve_async::<dyn SyncTokenStore>()
                .await
                .expect("[OrgModeModule] SyncTokenStore not found in DI");
            let fs = resolver.resolve::<dyn holon_filesystem::FileSystem>();
            Shared::new(OrgModeSyncProvider::new(
                config.root_directory.clone(),
                token_store,
                fs,
            ))
        }));

        injector.provide::<AssetSeedGate>(Provider::root(|_| Shared::new(AssetSeedGate::new())));

        // Register SyncableProvider trait implementation
        injector.provide_into_set::<dyn SyncableProvider>(Provider::root(|resolver| {
            let sync_provider = resolver.resolve::<OrgModeSyncProvider>();
            sync_provider.clone() as Arc<dyn SyncableProvider>
        }));

        // Register filesystem entity types in the TypeRegistry for GQL graph.
        // Done inside an async provider so TypeRegistry is already available.
        injector.provide::<QueryableCache<File>>(Provider::root_async(|r| async move {
            let type_registry = r.resolve::<TypeRegistry>();
            if let Err(e) = type_registry.register(File::type_definition()) {
                tracing::warn!("[OrgModeModule] Failed to register File type: {e}");
            }
            Shared::new(holon::di::create_queryable_cache_async(&r).await)
        }));

        // File-sync seams (Turso backend). The no-Turso container registers the
        // Loro counterparts (LoroBlockReader / LoroDocumentManager); the
        // FileSyncStarted core resolves whichever the container provides,
        // so it stays backend-blind per ADR 0004. `dyn BlockOrdering` is
        // already provided (SqlBlockOperations via EventInfraModule).
        injector.provide::<dyn BlockReader>(Provider::root_async(|r| async move {
            let block_cache = r.resolve_async::<QueryableCache<Block>>().await;
            let mut reader = CacheBlockReader::new(block_cache);
            if let Some(feed) = r
                .optional_resolve_async::<holon_api::live_data::BlockFeed>()
                .await
            {
                reader = reader.with_block_feed(feed.0.clone());
            }
            Arc::new(reader) as Arc<dyn BlockReader>
        }));
        injector.provide::<dyn DocumentManager>(Provider::root_async(|r| async move {
            let db_handle = r.resolve::<dyn holon::di::DbHandleProvider>().handle();
            let ordering = r
                .resolve_async::<dyn holon_core::block_ordering::BlockOrdering>()
                .await;
            let mgr = LiveDocumentManager::new(ordering, db_handle)
                .await
                .expect("Failed to create LiveDocumentManager");
            Arc::new(mgr) as Arc<dyn DocumentManager>
        }));

        // Set up event bus wiring and background tasks.
        // This factory resolves LoroBlockOperations if available (Loro
        // enabled), otherwise creates a SqlOperationProvider for direct SQL
        // block operations.
        injector.provide_into_set::<dyn OperationProvider>(Provider::root_async(move |resolver| {
            async move {
                // ============================================================
                // PHASE 1: Resolve ALL services that run DDL
                // This ensures all schema initialization completes BEFORE
                // any background tasks start using the database.
                // ============================================================
                info!("[OrgMode] Phase 1: Resolving services (DDL)");

                let _file_cache = resolver.resolve_async::<QueryableCache<File>>().await;
                let _block_cache = resolver.resolve_async::<QueryableCache<Block>>().await;
                let sync_provider = resolver.resolve_async::<OrgModeSyncProvider>().await;

                // Resolve the block-CRUD authority — registered at the app
                // composition root as the Loro provider when a CRDT backend is
                // enabled, absent in SqlOnly. orgmode picks the authority
                // without naming a concrete backend type.
                let crud_authority: Option<Arc<CrudAuthority>> =
                    holon_core::resolve_if_bound::<CrudAuthority>(
                        &resolver,
                        "[OrgModeSeam] block-CRUD authority",
                    );

                let loro_available = crud_authority.is_some();
                info!(
                    "[OrgMode] Phase 1 complete: All DDL finished (crud_authority={})",
                    loro_available
                );

                // Resolve DbHandle unconditionally — Turso is always available
                let db_handle_provider = resolver.resolve::<dyn holon::di::DbHandleProvider>();
                let db_handle = db_handle_provider.handle();

                // FileSyncController writes through SQL ops; CacheBlockReader
                // reads from QueryableCache which is also backed by the same
                // Turso database, ensuring consistency.
                let sql_ops = Arc::new(holon::core::SqlOperationProvider::with_edge_fields(
                    db_handle.clone(),
                    BLOCK_WRITE_TABLE.to_string(),
                    "block".to_string(),
                    "block".to_string(),
                    BlockSchemaModule.edge_fields(),
                    resolver.resolve::<holon_api::InjectedClock>().0.clone(),
                ));

                // ============================================================
                // PHASE 2: Create FileSyncController
                // Single controller using last_projection for echo suppression.
                // ============================================================
                info!("[OrgMode] Phase 2: Creating FileSyncController");

                info!("[OrgMode] Phase 2 complete");

                // ============================================================
                // PHASE 3: Spawn background tasks
                // The DatabaseActor serializes all operations, eliminating race
                // conditions between DDL and DML operations.
                // ============================================================
                info!("[OrgMode] Phase 3: Spawning background tasks");

                // Block writes go through FileSyncController → command_bus
                // (`SqlOperationProvider`) → the `block_raw` table directly;
                // the block cache and downstream sinks react via CDC /
                // `LiveData<Block>`.

                // Option B: directory + file caches are fed DIRECTLY from the
                // `OrgModeSyncProvider` change broadcast — the EventBus
                // middleman (`OrgModeEventAdapter` → EventBus →
                // `CacheEventSubscriber`) is gone. We subscribe to the
                // broadcast HERE, *before* the initial sync task below runs, so
                // the snapshot it emits is captured gap-free. (The old EventBus
                // replay/cursor only existed because the adapter subscribed
                // *after* sync — a fixable ordering bug, not an inherent need
                // for a durable replay buffer. Batches are coarse `Vec<Change>`
                // messages, so the broadcast buffer never lags.)
                {
                    let file_cache = resolver.resolve_async::<QueryableCache<File>>().await;
                    let mut file_rx = sync_provider.subscribe_files();
                    let mounts = resolver
                        .optional_resolve_async::<dyn holon_filesystem::MountRegistry>()
                        .await;
                    let rows = db_handle.clone();
                    tokio::spawn(async move {
                        loop {
                            match file_rx.recv().await {
                                Ok(batch) => {
                                    let mut changes = batch.inner;
                                    if let Some(mounts) = &mounts {
                                        keep_rows_of_shares(&mut changes, &rows, mounts.as_ref())
                                            .await;
                                    }
                                    if let Err(e) = file_cache.apply_batch(&changes, None).await {
                                        error!("[file cache feed] apply_batch failed: {}", e);
                                    }
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                                    tracing::warn!("[file cache feed] lagged by {} batches", n);
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                            }
                        }
                    });
                }

                // Initial sync task
                // The DatabaseActor serializes all operations, eliminating race
                // conditions. The asset seed runs first, here and not on the
                // boot path: it reads the vault, and the boot never waits on a
                // vault read. The controller's initial scan waits on the same
                // gate.
                {
                    let sync_provider_clone = sync_provider.clone();
                    let seed_fs = resolver.resolve::<dyn holon_filesystem::FileSystem>();
                    let asset_seed = resolver.resolve::<AssetSeedGate>();
                    let config = resolver.resolve::<OrgModeConfig>();
                    tokio::spawn(async move {
                        use holon_core::SyncableProvider;
                        let seeded = seed_default_org_assets(seed_fs.as_ref(), &config).await;
                        if let Err(e) = &seeded {
                            error!("[OrgMode] Seeding the default pages failed: {e:#}");
                        }
                        asset_seed.answer(seeded.map_err(|e| format!("{e:#}")));
                        if let Err(e) = sync_provider_clone
                            .sync(holon_api::StreamPosition::Beginning)
                            .await
                        {
                            error!("[OrgMode] Initial sync failed: {}", e);
                        }
                    });
                }

                // Loro ↔ command/event bus is wired by `LoroModule` via
                // `LoroSyncControllerHandle`; see
                // `crates/holon/src/sync/loro_module.rs`.

                // FileSyncController: backend-blind file ↔ block sync.
                // Resolving FileSyncStarted (registered by
                // register_org_file_sync_core above) builds the controller over
                // the DI-provided seams and spawns its loop. Done HERE — after
                // Phase-1 DDL. The default-layout seed waits for the initial
                // scan through the `BootSeedGate`, in both this container and
                // the no-Turso one.
                resolver.resolve_async::<FileSyncStarted>().await;

                // Block command-path provider for the UI dispatcher.
                //
                // Under Loro authority (Loro enabled) block CRUD
                // (set_field / create / update / delete) must land in the
                // Loro doc — the source of truth — so `LoroSyncController`
                // can project it to the SQL `block_raw` table + matview.
                // Routing these through the generic `SqlOperationProvider`
                // (SQL-direct) instead made content edits on non-rendered
                // blocks drift: SQL got the new value, Loro never did
                // (see `tests/loro_content_drop_pbt.rs`). This realizes the
                // behaviour this factory's header already promised
                // ("resolve LoroBlockOperations if available").
                //
                // In SqlOnly mode there is no Loro, so SQL is the authority
                // and writes go straight to `block_raw`.
                //
                // Structural ops (indent / split / move) are served by the
                // earlier-registered `SqlBlockOperations` (EventInfraModule),
                // which wins them on registration order; this provider only
                // wins the CRUD ops that `SqlBlockOperations` does not
                // advertise.
                match crud_authority {
                    Some(authority) => {
                        let wrapper =
                            OperationWrapper::new(authority.0.clone(), Some(sync_provider));
                        Arc::new(wrapper) as Arc<dyn OperationProvider>
                    }
                    None => {
                        // SQL is the order owner here, but this provider is a
                        // bare `SqlOperationProvider` — it has no notion of
                        // sibling order, so an unwrapped `create` would leave
                        // `sort_key` on the column default and a re-parent
                        // would carry the old parent's key over.
                        // `SqlBlockOperations` built with its SqlOnly defaults
                        // IS that order owner; `OrderedBlockCrud` routes the
                        // placement-changing writes through it.
                        let block_cache = resolver.resolve_async::<QueryableCache<Block>>().await;
                        let order_owner =
                            Arc::new(SqlBlockOperations::new(sql_ops.clone(), block_cache));
                        let ordered = Arc::new(OrderedBlockCrud::new(
                            sql_ops.clone() as Arc<dyn OperationProvider>,
                            order_owner,
                            sql_ops.clone(),
                        )) as Arc<dyn OperationProvider>;
                        let wrapper = OperationWrapper::new(ordered, Some(sync_provider));
                        Arc::new(wrapper) as Arc<dyn OperationProvider>
                    }
                }
            }
        }));

        // Block→page transform planner/link-rewrite provider.
        //
        // The engine-level `convert_block_to_page` compound
        // (`operation_engine.rs`) dispatches two ops that ONLY
        // `SqlOperationProvider` advertises: `block_to_page_plan` (a read-only
        // planner over `block_raw`) and `rewrite_link_resolution` (rewrites the
        // SQL-side `block_links` junction). In SqlOnly mode the CRUD provider
        // above IS a `SqlOperationProvider`, so it already serves these; but
        // under Loro authority the CRUD provider is `LoroBlockOperations`,
        // which advertises neither — so without this registration
        // `convert_block_to_page` dies at dispatch ("No provider registered ...
        // block_to_page_plan") in full/Loro mode. Register a bare
        // `SqlOperationProvider` LAST so the dispatcher's first-registered-wins
        // routing (operation_dispatcher.rs) leaves block CRUD with
        // `LoroBlockOperations` and structural ops with `SqlBlockOperations`
        // (EventInfraModule): this provider wins ONLY the two ops nobody else
        // advertises. Authority-safe under Loro: the planner only READS the
        // Loro-projected `block_raw`, and `rewrite_link_resolution` writes only
        // the `block_links` junction (a SQL-side projection, NOT
        // Loro-authoritative content), so no Loro authority is bypassed. In
        // SqlOnly this provider is inert (the earlier CRUD provider already
        // wins those ops on registration order).
        //
        // It advertises ONLY the link/page-transform ops via
        // `OperationSubset`, not the full block-op surface. A full
        // `SqlOperationProvider` here re-advertises `create`/`set_field`/… that
        // the primary CRUD provider already owns; the registry's `operations()`
        // unions without dedup, so those showed up TWICE in the slash menu
        // (BugFunnel N1 — 12 duplicate ops). Narrowing to the unique ops keeps
        // the registry duplicate-free (guarded by the `operations_are_unique`
        // invariant in operation_dispatcher.rs). Under SqlOnly the primary
        // provider already serves them, so the allowlist is EMPTY and this
        // wrapper stays fully inert (advertises nothing) — the earlier provider
        // wins them on registration order.
        injector.provide_into_set::<dyn OperationProvider>(Provider::root_async(
            |resolver| async move {
                let db_handle = resolver
                    .resolve::<dyn holon::di::DbHandleProvider>()
                    .handle();
                let sql = holon::core::SqlOperationProvider::with_edge_fields(
                    db_handle,
                    BLOCK_WRITE_TABLE.to_string(),
                    "block".to_string(),
                    "block".to_string(),
                    BlockSchemaModule.edge_fields(),
                    resolver.resolve::<holon_api::InjectedClock>().0.clone(),
                );
                let sql = Arc::new(
                    match resolver
                        .optional_resolve_async::<holon_loro::block_cell_registry::BlockCellRegistry>()
                        .await
                    {
                        Some(registry) => sql.with_shared_pages(registry),
                        None => sql,
                    },
                ) as Arc<dyn OperationProvider>;
                // ALLOW(ok): optional DI service — presence == Loro authority.
                let loro_authority = resolver.try_resolve::<CrudAuthority>().is_ok();
                let allowlist: &[&str] = if loro_authority {
                    &[
                        "page_chain_plan",
                        "heal_page_links",
                        "rewrite_link_resolution",
                        "restore_link_resolution",
                        "block_to_page_plan",
                        "merge_blocks_plan",
                    ]
                } else {
                    &[]
                };
                Arc::new(holon_core::OperationSubset::new(
                    sql,
                    allowlist.iter().map(|s| s.to_string()),
                )) as Arc<dyn OperationProvider>
            },
        ));

        // `rehome_entity`. The operation is contributed here, not by the
        // substrate: pricing the move needs both homes' capability profiles and
        // `holon` may not link `holon-capability`. It builds no writer of its
        // own — the move is dispatched as data (`move_block`) through the
        // router, and the shared `BlockOrdering` answers the reads.
        injector.provide_into_set::<dyn OperationProvider>(Provider::root_async(
            |resolver| async move {
                // A profile that will not parse is a startup failure: a move
                // nobody can price must not be dispatchable.
                let registry = Arc::new(
                    holon_capability::registry::shipped_profiles()
                        .expect("the shipped capability profiles must parse"),
                );
                Arc::new(crate::rehome_entity::RehomeEntityProvider::new(&resolver, registry).await)
                    as Arc<dyn OperationProvider>
            },
        ));

        // The remedy slot of a refused type table: dropping it serves the type
        // again in this session.
        injector.provide_into_set::<dyn OperationProvider>(Provider::root_async(
            |resolver| async move {
                Arc::new(crate::type_table_remedy::TypeTableRemedyProvider::new(&resolver).await)
                    as Arc<dyn OperationProvider>
            },
        ));
        injector.provide_into_set::<dyn OperationProvider>(Provider::root_async(
            |resolver| async move {
                Arc::new(crate::writeback_remedy::WritebackRemedyProvider::new(
                    &resolver,
                )) as Arc<dyn OperationProvider>
            },
        ));

        // Type onboarding as a PN action (ADR 0024, ruling D57). Contributed
        // here for the same reason as the two above: admission needs the
        // capability profiles, which `holon` may not link. Registering the
        // descriptor is what makes type declaration reachable through the
        // generic op surface; boot-seeded types are guarded by
        // `type_admission::sweep_registry` at session construction.
        injector.provide_into_set::<dyn OperationProvider>(Provider::root_async(
            |resolver| async move {
                let registry = Arc::new(
                    holon_capability::registry::shipped_profiles()
                        .expect("the shipped capability profiles must parse"),
                );
                Arc::new(
                    crate::type_admission::TypeAdmissionProvider::new(&resolver, registry).await,
                ) as Arc<dyn OperationProvider>
            },
        ));

        // ADR 0032 §3 — the net gate's placement policy, contributed here for
        // the same reason: deciding a destination's capability needs both
        // homes' profiles.
        injector.provide::<dyn holon::api::net_guard::NetGuard>(Provider::root_async(
            |resolver| async move {
                let registry = Arc::new(
                    holon_capability::registry::shipped_profiles()
                        .expect("the shipped capability profiles must parse"),
                );
                Arc::new(crate::move_guard::MoveGuard::new(&resolver, registry).await)
                    as Arc<dyn holon::api::net_guard::NetGuard>
            },
        ));

        Ok(())
    }
}

/// Extension trait for registering OrgMode services in a [`Injector`]
///
/// This trait provides a convenient method to register all OrgMode-related
/// services with a single call, taking just the root directory as a parameter.
///
/// # Example
///
/// ```rust,ignore
/// use holon_app::turso_seams::OrgModeInjectorExt;
/// use std::path::PathBuf;
///
/// // In your DI setup closure:
/// services.add_orgmode(PathBuf::from("/path/to/org/files"))?;
/// ```
pub trait OrgModeInjectorExt {
    fn add_orgmode(&self, root_directory: PathBuf) -> std::result::Result<(), fluxdi::Error>;
}

impl OrgModeInjectorExt for Injector {
    fn add_orgmode(&self, root_directory: PathBuf) -> std::result::Result<(), fluxdi::Error> {
        self.provide::<OrgModeConfig>(Provider::root(move |_| {
            Shared::new(OrgModeConfig::new(root_directory.clone()))
        }));
        OrgModeModule.configure(self)?;
        Ok(())
    }
}
