//! **Loro** seam adapters for the backend-blind file-sync controller.
//!
//! ADR 0004 Phase 9: the file-sync controller speaks only to the
//! [`BlockReader`], [`DocumentManager`], and [`BlockOrdering`] seams. These
//! three adapters implement those seams directly against a [`LoroBackend`] tree
//! — no Turso, no `QueryableCache`, no cell registry, no command bus. They are
//! the Loro counterparts of `CacheBlockReader` / `LiveDocumentManager` (Turso)
//! in [`crate::turso_seams`] and of the `Upstream` branch of `impl
//! BlockOrdering for SqlBlockOperations`.
//!
//! These are registered as the `dyn BlockReader` / `dyn DocumentManager` /
//! `dyn BlockOrdering` providers in the no-Turso container; resolving
//! [`holon_orgmode::di::FileSyncStarted`] then self-starts the controller over
//! them — the same DI-driven path the Turso container uses, no `spawn_*` call.
//!
//! They live in holon-app (Phase 2.5, C1/C2 of the architecture plan): only the
//! wiring crate may name a concrete backend type, so holon-orgmode stays
//! storage-agnostic and the adapters are constructed here at wiring time.
//!
//! Sibling order is the Loro tree's own child order (the fractional index the
//! SQL projection would otherwise materialize as `sort_key`); `list_children`
//! returns children in that canonical order and `get_blocks` preserves it.

use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use anyhow::Result as AnyhowResult;
use async_trait::async_trait;
use holon::api::repository::CoreOperations;
use holon::api::types::Traversal;
use holon_api::BlockContent;
use holon_api::Value;
use holon_api::block::Block;
use holon_api::capability::Consolidator;
use holon_api::entity_uri::EntityUri;
use holon_api::types::ContentType;
use holon_core::block_ordering::BlockOrdering;
use holon_core::traits::Result as BlockOrderingResult;
use holon_filesystem::AliasRegistrar;
use holon_filesystem::BlockReader;
use holon_filesystem::DocumentManager;
use holon_loro::LoroBackend;
use holon_loro::LoroDocumentStore;
use tokio::sync::RwLock;

/// Box a Loro `ApiError` (or any error) into the `BlockOrdering` error type,
/// preserving the full chain via `{e:#}` — mirrors `SqlBlockOperations`.
fn boxed<E: std::fmt::Display>(e: E) -> Box<dyn std::error::Error + Send + Sync> {
    format!("{e:#}").into()
}

/// Build the `BlockContent` for a domain `Block` exactly as
/// `LoroBlockOperations::apply_create` does: Source content carries the
/// language, everything else is plain text.
fn block_content_for(doc: &Block) -> BlockContent {
    if doc.content_type == ContentType::Source {
        let lang = doc
            .source_language
            .as_ref()
            .map(|l| l.to_string())
            .unwrap_or_else(|| "text".to_string());
        BlockContent::source(&lang, doc.content.clone())
    } else {
        BlockContent::text(doc.content.clone())
    }
}

/// Parse the `tags`/`requires` edge field from a `build_block_params` map
/// value, which the org reconciler emits either as a `Value::Array` or a CSV
/// string.
fn parse_string_list(value: &Value) -> BlockOrderingResult<Vec<String>> {
    match value {
        Value::Array(items) => Ok(items
            .iter()
            .filter_map(|v| v.as_string().map(str::to_string))
            .collect()),
        Value::String(s) if s.is_empty() => Ok(Vec::new()),
        Value::String(s) => Ok(s.split(',').map(|t| t.trim().to_string()).collect()),
        other => Err(boxed(format!("unsupported string-list shape {other:?}"))),
    }
}

// ============================================================================
// LoroBlockReader
// ============================================================================

pub struct LoroBlockReader {
    backend: Arc<LoroBackend>,
}

impl LoroBlockReader {
    pub fn new(backend: Arc<LoroBackend>) -> Self {
        Self { backend }
    }

    /// Append `parent`'s subtree to `out` in pre-order, siblings in Loro tree
    /// order, **excluding Page-tagged blocks** (and not descending into them):
    /// a Page is a sub-document boundary, mirroring the Turso recursive CTE
    /// that `LEFT JOIN block_tags ... tag='Page' WHERE bt.block_id IS
    /// NULL`.
    fn collect_subtree<'a>(
        &'a self,
        parent: &'a EntityUri,
        out: &'a mut Vec<Block>,
    ) -> Pin<Box<dyn Future<Output = AnyhowResult<()>> + Send + 'a>> {
        Box::pin(async move {
            let child_ids = self.backend.list_row_children(parent.as_str()).await?;
            let children = self.backend.get_blocks(child_ids).await?;
            for child in children {
                if child.is_page() {
                    continue;
                }
                let child_id = child.id.clone();
                out.push(child);
                self.collect_subtree(&child_id, out).await?;
            }
            Ok(())
        })
    }
}

#[async_trait]
impl BlockReader for LoroBlockReader {
    async fn get_blocks(&self, doc_id: &EntityUri) -> AnyhowResult<Vec<Block>> {
        let mut out = Vec::new();
        self.collect_subtree(doc_id, &mut out).await?;
        Ok(out)
    }

    async fn doc_block_topology(
        &self,
        doc_id: &EntityUri,
    ) -> AnyhowResult<Vec<(EntityUri, EntityUri)>> {
        // Honest, not a stub: the same subtree walk `get_blocks` does,
        // reporting each node's real tree parent. The Loro tree has no
        // projection to exploit — nodes carry their content inline — so this
        // costs what `get_blocks` costs and simply drops the bodies. The saving
        // that motivates this method is Turso-side.
        let mut out = Vec::new();
        self.collect_subtree(doc_id, &mut out).await?;
        Ok(out.into_iter().map(|b| (b.id, b.parent_id)).collect())
    }

    async fn get_block_authoritative(&self, id: &EntityUri) -> AnyhowResult<Option<Block>> {
        // The Loro tree is the write authority (no matview/`block_raw` split);
        // a direct node read is the authoritative O(1) point lookup used by the
        // org-writeback incremental cache's per-edit refresh.
        match self.backend.get_row_block(id.as_str()).await {
            Ok(block) => Ok(Some(block)),
            Err(holon_api::ApiError::BlockNotFound { .. }) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    async fn iter_documents_with_blocks(&self) -> AnyhowResult<Vec<(EntityUri, Vec<Block>)>> {
        // The implicit root document: top-level blocks live directly under the
        // tree root (`no_parent`), excluding any Page roots which are returned
        // as their own documents below.
        let mut docs = vec![(
            EntityUri::no_parent(),
            self.get_blocks(&EntityUri::no_parent()).await?,
        )];

        let all = self.backend.get_all_blocks(Traversal::ALL_BUT_ROOT).await?;
        for block in all {
            if block.is_page() {
                let page_id = block.id.clone();
                let blocks = self.get_blocks(&page_id).await?;
                docs.push((page_id, blocks));
            }
        }
        Ok(docs)
    }

    /// No SQL `file` table under Loro — nothing to load.
    async fn load_file_projections(
        &self,
    ) -> AnyhowResult<Vec<(EntityUri, holon_filesystem::FileProjection)>> {
        Ok(vec![])
    }

    /// No SQL `file` table under Loro — nothing to persist.
    async fn persist_file_projection(
        &self,
        _: &EntityUri,
        _: &str,
        _: &str,
        _: &holon_filesystem::FileProjection,
    ) -> AnyhowResult<()> {
        Ok(())
    }

    /// No SQL `file` table under Loro — no row holds a hash a boot could skip
    /// on, so there is nothing to record.
    async fn record_file_hash(&self, _: &EntityUri, _: &str, _: &str) -> AnyhowResult<()> {
        Ok(())
    }

    /// No `LiveData<Block>` CDC feed under Loro: writes are synchronous against
    /// the tree, so every id should already be resolvable. Verify presence via
    /// `get_block` rather than blindly returning `true`.
    async fn wait_for_blocks_in_feed(&self, block_ids: &[String], _: u64) -> bool {
        for id in block_ids {
            if self.backend.get_block(id).await.is_err() {
                return false;
            }
        }
        true
    }

    /// Synchronous tree — presence-count via the same `get_block` probe.
    async fn blocks_in_feed_count(&self, block_ids: &[String]) -> usize {
        let mut present = 0;
        for id in block_ids {
            if self.backend.get_block(id).await.is_ok() {
                present += 1;
            }
        }
        present
    }
}

// ============================================================================
// LoroDocumentManager
// ============================================================================

pub struct LoroDocumentManager {
    backend: Arc<LoroBackend>,
}

impl LoroDocumentManager {
    pub fn new(backend: Arc<LoroBackend>) -> Self {
        Self { backend }
    }
}

#[async_trait]
impl DocumentManager for LoroDocumentManager {
    async fn find_by_parent_and_name(
        &self,
        parent_id: &EntityUri,
        title: &str,
    ) -> AnyhowResult<Option<Block>> {
        let child_ids = self.backend.list_row_children(parent_id.as_str()).await?;
        let children = self.backend.get_blocks(child_ids).await?;
        holon_filesystem::page_at_position(&children, parent_id, title)
    }

    async fn get_by_id(&self, id: &EntityUri) -> AnyhowResult<Option<Block>> {
        match self.backend.get_block(id.as_str()).await {
            Ok(block) => Ok(Some(block)),
            Err(holon_api::ApiError::BlockNotFound { .. }) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Create a page block directly in the Loro tree.
    ///
    /// GOTCHA: tags MUST be set via `set_block_tags` (the tree-meta edge), not
    /// routed through the operation provider — that path mis-stores the `Page`
    /// tag as a plain property and the block never registers as a document.
    async fn create(&self, doc: Block) -> AnyhowResult<Block> {
        let content = block_content_for(&doc);
        let created = self
            .backend
            .create_block(doc.parent_id.clone(), content, Some(doc.id.clone()))
            .await?;

        self.backend
            .set_block_tags(created.id.as_str(), &doc.tags.to_vec())
            .await?;

        if !doc.properties.is_empty() {
            self.backend
                .update_block_properties(created.id.as_str(), &doc.properties)
                .await?;
        }

        Ok(self.backend.get_block(created.id.as_str()).await?)
    }

    /// Honors `doc.id` (see the trait docs). A row already at that id is
    /// this page when it sits under `doc.parent_id` with `doc`'s
    /// [`holon_api::PageTitleKey`], and an untitled placeholder there is
    /// completed with `doc`; any other row there is another page, which the
    /// create must not overwrite.
    async fn create_forcing_id(&self, doc: Block) -> AnyhowResult<Block> {
        let Some(existing) = self.get_by_id(&doc.id).await? else {
            return self.create(doc).await;
        };
        if existing.parent_id == doc.parent_id {
            if existing.title().trim().is_empty() {
                self.update_metadata(&doc).await?;
                return Ok(self.backend.get_block(doc.id.as_str()).await?);
            }
            if holon_api::PageTitleKey::of(&existing.title())
                == holon_api::PageTitleKey::of(&doc.title())
            {
                return Ok(existing);
            }
        }
        anyhow::bail!(
            "page {:?} under {} takes id {}, but that id holds page {:?} under {}",
            doc.title(),
            doc.parent_id,
            doc.id,
            existing.title(),
            existing.parent_id
        )
    }

    /// Persist doc-level metadata (e.g. `todo_keywords`) onto the page block.
    ///
    /// `doc.properties` is the AUTHORITATIVE full set (callers fetch the doc,
    /// mutate, and pass it back), so this replaces rather than merges — a merge
    /// could never clear a removed key (e.g. `todo_keywords` after the
    /// `#+TODO:` header was deleted from the org file), and an empty set is a
    /// meaningful "remove everything", not a skip.
    async fn update_metadata(&self, doc: &Block) -> AnyhowResult<()> {
        self.backend
            .replace_block_properties(doc.id.as_str(), &doc.properties)
            .await?;
        self.backend
            .set_block_tags(doc.id.as_str(), &doc.tags.to_vec())
            .await?;
        // The doc-root's own content carries its pre-first-headline body, which
        // write-back renders above the first headline. Persisting only
        // properties+tags here dropped it, so the Loro wiring deleted the root
        // body from disk on every write-back while the Turso wiring kept it.
        self.backend
            .update_block_text(doc.id.as_str(), &doc.content)
            .await?;
        Ok(())
    }

    // name_chain / find_by_name_chain / get_or_create_by_name_chain: trait
    // defaults build on the methods above.
}

// ============================================================================
// LoroBlockOrdering
// ============================================================================

pub struct LoroBlockOrdering {
    backend: Arc<LoroBackend>,
}

impl LoroBlockOrdering {
    pub fn new(backend: Arc<LoroBackend>) -> Self {
        Self { backend }
    }

    async fn children_uris(&self, parent_id: &EntityUri) -> BlockOrderingResult<Vec<EntityUri>> {
        let ids = self
            .backend
            .list_row_children(parent_id.as_str())
            .await
            .map_err(boxed)?;
        // ALLOW(entity_uri_from_raw): ids from backend.list_row_children()
        // (Vec<String> Loro output)
        Ok(ids.iter().map(|s| EntityUri::from_raw(s)).collect())
    }

    /// The block's parent uri, or `None` when it has no block parent (root).
    async fn parent_of(&self, id: &EntityUri) -> BlockOrderingResult<Option<EntityUri>> {
        let block = self
            .backend
            .get_row_block(id.as_str())
            .await
            .map_err(boxed)?;
        let parent = block.parent_id;
        if parent == EntityUri::no_parent() {
            Ok(None)
        } else {
            Ok(Some(parent))
        }
    }
}

#[async_trait]
impl BlockOrdering for LoroBlockOrdering {
    async fn place(
        &self,
        uri: &EntityUri,
        parent_id: &EntityUri,
        after_id: Option<&EntityUri>,
    ) -> BlockOrderingResult<()> {
        self.backend
            .update_block_position(
                uri.as_str(),
                parent_id.as_str(),
                after_id.map(|u| u.as_str()),
            )
            .await
            .map_err(boxed)
    }

    async fn place_all(
        &self,
        parent_id: &EntityUri,
        ordered_ids: &[EntityUri],
    ) -> BlockOrderingResult<()> {
        let mut prev: Option<&EntityUri> = None;
        for id in ordered_ids {
            self.place(id, parent_id, prev).await?;
            prev = Some(id);
        }
        Ok(())
    }

    async fn prev_sibling(&self, id: &EntityUri) -> BlockOrderingResult<Option<EntityUri>> {
        let parent = match self.parent_of(id).await? {
            Some(p) => p,
            None => return Ok(None),
        };
        let siblings = self.children_uris(&parent).await?;
        let pos = siblings.iter().position(|s| s == id);
        Ok(match pos {
            Some(i) if i > 0 => Some(siblings[i - 1].clone()),
            _ => None,
        })
    }

    async fn next_sibling(&self, id: &EntityUri) -> BlockOrderingResult<Option<EntityUri>> {
        let parent = match self.parent_of(id).await? {
            Some(p) => p,
            None => return Ok(None),
        };
        let siblings = self.children_uris(&parent).await?;
        let pos = siblings.iter().position(|s| s == id);
        Ok(match pos {
            Some(i) => siblings.get(i + 1).cloned(),
            None => None,
        })
    }

    async fn first_child(&self, parent_id: &EntityUri) -> BlockOrderingResult<Option<EntityUri>> {
        Ok(self.children_uris(parent_id).await?.into_iter().next())
    }

    async fn last_child(&self, parent_id: &EntityUri) -> BlockOrderingResult<Option<EntityUri>> {
        Ok(self.children_uris(parent_id).await?.into_iter().last())
    }

    async fn children(&self, parent_id: &EntityUri) -> BlockOrderingResult<Vec<EntityUri>> {
        self.children_uris(parent_id).await
    }

    /// No-Turso runs in the **degraded / Store-consolidator** model: the Loro
    /// tree is both the order authority and the only sink, so there is no
    /// separate downstream projection to flush a consolidator-persisted create
    /// to. Returning `false` tells the controller "the store is itself the
    /// consolidator" — it then routes every create through [`update_in_tree`]
    /// (which writes directly to Loro), exactly as the SqlOnly arm does. (For
    /// the document block this is also the intended path: the doc manager owns
    /// that row — see `file_sync_controller.rs:406`.)
    async fn create_in_tree(
        &self,
        _: &EntityUri,
        _: Option<&EntityUri>,
        _: &EntityUri,
        _: BlockContent,
        _: &HashMap<String, Value>,
        _: &holon_api::BlockEdges,
    ) -> BlockOrderingResult<bool> {
        Ok(false)
    }

    /// The single org→block write seam in the degraded/Store model. Both the
    /// controller's `"create"` and `"update"` ops land here (see
    /// `file_sync_controller.rs:744`), so this **upserts**: a block the Loro
    /// tree doesn't have yet is created (with its typed content under
    /// `parent_id`), an existing one has its content replaced; either way
    /// tags/requires/ properties are written and the block is positioned
    /// via `place`. Writes go straight to `LoroBackend` (no cell registry,
    /// no SQL, no command bus).
    async fn update_in_tree(
        &self,
        mut params: holon_api::StorageEntity,
    ) -> BlockOrderingResult<()> {
        let id = params
            .remove("id")
            .and_then(|v| v.as_string().map(str::to_string))
            .ok_or_else(|| boxed("update_in_tree: missing 'id' param"))?;
        let after = params
            .remove(holon_loro::event_bus::POSITION_AFTER_BLOCK_ID_PARAM)
            .and_then(|v| v.as_string().map(str::to_string));
        params.remove(holon_loro::event_bus::ROUTING_DOC_URI_KEY);
        let parent_id = params
            .remove("parent_id")
            .and_then(|v| v.as_string().map(str::to_string));

        // Content is interdependent with content_type/source_language, so pull
        // all three out and build one typed `BlockContent` rather than treating
        // `content` as a bare text field (which would degrade a `#+BEGIN_SRC`).
        let content = params
            .remove("content")
            .and_then(|v| v.as_string().map(str::to_string));
        let content_type = match params.remove("content_type") {
            Some(v) => {
                let s = v
                    .as_string()
                    .ok_or_else(|| boxed("update_in_tree: 'content_type' must be a string"))?;
                s.parse::<ContentType>()
                    .map_err(|_| boxed(format!("update_in_tree: invalid content_type {s:?}")))?
            }
            None => ContentType::Text,
        };
        let source_language = params
            .remove("source_language")
            .and_then(|v| v.as_string().map(str::to_string));
        // Every edge field is consumed here and written to its junction. What
        // stays in the bag becomes a property, and the Loro read boundary
        // strips edge columns out of properties.
        let mut edges: Vec<(holon_api::EdgeField, Vec<String>)> = Vec::new();
        for field in holon_api::EdgeField::ALL {
            let column = field.column();
            let Some(v) = params.remove(column) else {
                continue;
            };
            let targets = parse_string_list(&v).map_err(|e| boxed(format!("'{column}': {e}")))?;
            if field != holon_api::EdgeField::Tags {
                for target in &targets {
                    EntityUri::parse(target).map_err(|e| {
                        boxed(format!("update_in_tree: invalid '{column}' URI: {e}"))
                    })?;
                }
            }
            edges.push((field, targets));
        }
        // Everything remaining is a property.
        let properties = params;

        let built_content = if content_type == ContentType::Source {
            let lang = source_language.as_deref().unwrap_or("text");
            BlockContent::source(lang, content.clone().unwrap_or_default())
        } else {
            BlockContent::text(content.clone().unwrap_or_default())
        };

        // ALLOW(entity_uri_from_raw): id/parent_id/after_id from operation
        // param HashMap<String,Value> bag
        let block_uri = EntityUri::from_raw(&id);
        let exists = self.backend.get_block(&id).await.is_ok();
        if !exists {
            let parent = parent_id
                .clone()
                .ok_or_else(|| boxed("update_in_tree: create requires a 'parent_id'"))?;
            self.backend
                .create_block(
                    // ALLOW(entity_uri_from_raw): id/parent_id/after_id from
                    // operation param HashMap<String,Value> bag
                    EntityUri::from_raw(&parent),
                    built_content,
                    Some(block_uri.clone()),
                )
                .await
                .map_err(boxed)?;
        } else if content.is_some() {
            self.backend
                .update_block(&id, built_content)
                .await
                .map_err(boxed)?;
        }

        for (field, targets) in edges {
            self.backend
                .set_block_edge_field(&id, field.column(), &targets)
                .await
                .map_err(boxed)?;
        }
        if !properties.is_empty() {
            // LoroBackend's property maps are String-keyed (serde surface);
            // re-key the Arc<str> param bag at this boundary.
            let properties: HashMap<String, Value> = properties
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect();
            self.backend
                .update_block_properties(&id, &properties)
                .await
                .map_err(boxed)?;
        }

        match (parent_id, after) {
            (Some(parent), Some(after_id)) => {
                // ALLOW(entity_uri_from_raw): id/parent_id/after_id from
                // operation param HashMap<String,Value> bag
                let parent_uri = EntityUri::from_raw(&parent);
                // ALLOW(entity_uri_from_raw): id/parent_id/after_id from
                // operation param HashMap<String,Value> bag
                let after_uri = EntityUri::from_raw(&after_id);
                self.place(&block_uri, &parent_uri, Some(&after_uri))
                    .await?;
            }
            // No recorded predecessor: place as first child under the parent;
            // the org reconciler's disk-order replay finalises sibling order.
            (Some(parent), None) => {
                // ALLOW(entity_uri_from_raw): id/parent_id/after_id from
                // operation param HashMap<String,Value> bag
                let parent_uri = EntityUri::from_raw(&parent);
                self.place(&block_uri, &parent_uri, None).await?;
            }
            (None, _) => {}
        }
        Ok(())
    }

    async fn delete_in_tree(&self, params: holon_api::StorageEntity) -> BlockOrderingResult<()> {
        let id = params
            .get("id")
            .and_then(|v| v.as_string())
            .ok_or_else(|| boxed("delete_in_tree: missing 'id' param"))?;
        // A share's mount removed from its file, alone or with a block above
        // it, goes through the share's exit, as a delete of it does.
        self.backend
            .delete_exiting_shares(id, holon_loro::shared_tree::ExitRoot::WithSubtree)
            .await
            .map(|_| ())
            .map_err(boxed)
    }

    /// No separate upstream consolidator: the Loro tree is the store AND the
    /// order authority, written directly by `update_in_tree`. There is no
    /// downstream sink projection to flush to (cf.
    /// `file_sync_controller.rs:988`).
    fn has_upstream_consolidator(&self) -> bool {
        false
    }

    fn consolidator(&self) -> Consolidator {
        Consolidator::Store
    }
}

/// `AliasRegistrar` backed by `LoroDocumentStore` — registers and resolves the
/// `doc_id ↔ path` aliases the file-sync controller needs. Must share the same
/// `Arc<RwLock<LoroDocumentStore>>` as the other Loro seams /
/// `LoroBlockOperations`.
pub struct LoroAliasRegistrar {
    pub doc_store: Arc<RwLock<LoroDocumentStore>>,
}

#[async_trait]
impl AliasRegistrar for LoroAliasRegistrar {
    async fn register_alias(&self, doc_id: &EntityUri, path: &Path) {
        let store = self.doc_store.read().await;
        store.register_alias(doc_id.as_str(), path).await;
    }

    async fn resolve_alias_to_path(&self, doc_id: &EntityUri) -> Option<PathBuf> {
        let store = self.doc_store.read().await;
        store.resolve_alias_to_path(doc_id.as_str()).await
    }

    async fn forget_aliases_to(&self, path: &Path) {
        let store = self.doc_store.read().await;
        store.forget_aliases_to(path).await;
    }
}

/// `ShareWritebackDisclosure` (Inc 1) that forwards a shared-subtree
/// write-back gap to the `ConditionBus`, so the frontend renders a
/// degraded banner instead of the edit silently failing to reach disk. Lives
/// in the wiring crate because it bridges the storage-agnostic port
/// (holon-filesystem) to the concrete bus (holon-api).
pub struct SharedSubtreeNotMaterializedDisclosure {
    pub bus: Arc<holon_conditions::ConditionBus>,
}

impl holon_filesystem::ShareWritebackDisclosure for SharedSubtreeNotMaterializedDisclosure {
    fn shared_subtree_not_materialized(&self, shared_tree_id: &str, file: &Path) {
        self.bus.emit(holon_conditions::Condition {
            subject: shared_tree_id.to_string(),
            reason: holon_conditions::ConditionKind::SharedSubtreeNotMaterialized {
                file: file.display().to_string(),
            },
        });
    }
}

/// `WritebackDisclosure` that turns the write-back supervisor's give-up into
/// the `WritebackDegraded` banner. Same bridging role as
/// [`SharedSubtreeNotMaterializedDisclosure`]: the supervisor lives in holon-orgmode, which
/// has no view of the concrete bus.
pub struct WritebackDegradedDisclosure {
    pub bus: Arc<holon_conditions::ConditionBus>,
}

impl holon_filesystem::WritebackDisclosure for WritebackDegradedDisclosure {
    fn writeback_degraded(&self, detail: &str) {
        self.bus.emit(holon_conditions::Condition {
            // Not a share condition; the sentinel subject the
            // `WritebackDegraded` variant documents keeps one process-wide
            // banner instead of one per share.
            subject: "org-writeback".to_string(),
            reason: holon_conditions::ConditionKind::WritebackDegraded(detail.to_string()),
        });
    }

    fn writeback_stalled(&self, path: &Path, detail: &str) {
        self.bus.emit(holon_conditions::Condition {
            subject: file_subject(path),
            reason: holon_conditions::ConditionKind::WritebackDegraded(detail.to_string()),
        });
    }

    fn writeback_resumed(&self, path: &Path) {
        self.bus.clear(&holon_conditions::ConditionKey {
            subject: file_subject(path),
            kind: holon_conditions::ConditionKind::WRITEBACK_DEGRADED,
        });
    }

    fn ingest_refused(&self, path: &Path, format: &str, reason: &str) {
        self.bus.vault_ingest_refused(
            format,
            holon_conditions::RefusedFile {
                path: file_subject(path),
                reason: reason.to_string(),
            },
        );
    }

    fn ingest_recovered(&self, path: &Path) {
        self.bus.vault_ingest_recovered(&file_subject(path));
        self.bus.clear(&holon_conditions::ConditionKey {
            subject: file_subject(path),
            kind: holon_conditions::ConditionKind::VAULT_FILE_EMPTIED,
        });
    }

    fn vault_file_emptied(&self, path: &Path, seen: &str) {
        self.bus.emit(holon_conditions::Condition {
            subject: file_subject(path),
            reason: holon_conditions::ConditionKind::VaultFileEmptied {
                seen: seen.to_string(),
            },
        });
    }

    fn removal_not_accepted(&self, path: &Path, cause: &str) {
        self.bus.emit(holon_conditions::Condition {
            subject: file_subject(path),
            reason: holon_conditions::ConditionKind::RemovalNotAccepted {
                cause: cause.to_string(),
            },
        });
    }

    fn rewrite_from_store_failed(&self, path: &Path, cause: &str) {
        self.bus.emit(holon_conditions::Condition {
            subject: file_subject(path),
            reason: holon_conditions::ConditionKind::RewriteFromStoreFailed {
                cause: cause.to_string(),
            },
        });
    }

    fn mount_swap_refused(&self, path: &Path, cause: &str) {
        self.bus.emit(holon_conditions::Condition {
            subject: file_subject(path),
            reason: holon_conditions::ConditionKind::MountSwapRefused {
                cause: cause.to_string(),
            },
        });
    }

    fn crash_write_ambiguous(&self, path: &Path, blocks: &[holon_api::EntityUri]) {
        self.bus.emit(holon_conditions::Condition {
            subject: file_subject(path),
            reason: holon_conditions::ConditionKind::CrashWriteAmbiguous {
                blocks: blocks.iter().map(|b| b.to_string()).collect(),
            },
        });
    }

    fn container_title_refused(&self, path: &Path, block: &holon_api::EntityUri) {
        self.bus.emit(holon_conditions::Condition {
            subject: file_subject(path),
            reason: holon_conditions::ConditionKind::ContainerTitleRefused {
                block: block.to_string(),
            },
        });
    }

    fn shared_page_file_gone(&self, path: &Path) {
        self.bus.emit(holon_conditions::Condition {
            subject: file_subject(path),
            reason: holon_conditions::ConditionKind::SharedPageFileGone,
        });
    }

    fn share_file_held(&self, path: &Path, reason: &str, of: holon_conditions::HeldFor) {
        self.bus.emit(holon_conditions::Condition {
            subject: file_subject(path),
            reason: holon_conditions::ConditionKind::ShareFileHeld {
                reason: reason.to_string(),
                of,
            },
        });
    }

    fn file_copy_kept(
        &self,
        path: &Path,
        copies: &[std::path::PathBuf],
        of: holon_conditions::KeptCopy,
    ) {
        self.bus.emit(holon_conditions::Condition {
            subject: file_subject(path),
            reason: holon_conditions::ConditionKind::FileCopyKept {
                of,
                copies: copies.iter().map(|c| c.display().to_string()).collect(),
            },
        });
    }

    fn file_condition_cleared(&self, path: &Path, kind: &'static str) {
        self.bus.clear(&holon_conditions::ConditionKey {
            subject: file_subject(path),
            kind,
        });
    }

    fn writeback_lossy(&self, path: &Path, detail: &str) {
        self.bus.emit(holon_conditions::Condition {
            subject: file_subject(path),
            reason: holon_conditions::ConditionKind::WritebackLossy {
                detail: detail.to_string(),
            },
        });
    }

    fn writeback_faithful(&self, path: &Path) {
        self.bus.clear(&holon_conditions::ConditionKey {
            subject: file_subject(path),
            kind: holon_conditions::ConditionKind::WRITEBACK_LOSSY,
        });
    }

    fn block_in_two_files(
        &self,
        block_id: &EntityUri,
        owner_doc: &EntityUri,
        owner_file: Option<&Path>,
        copy_files: &[&Path],
        conflict: bool,
    ) {
        let owner_file = match owner_file {
            Some(path) => path.display().to_string(),
            None => format!("{owner_doc} (its page has no file)"),
        };
        let copy_files = copy_files.iter().map(|p| p.display().to_string()).collect();
        let (reason, other) = if conflict {
            (
                holon_conditions::ConditionKind::BlockEditedInTwoFiles {
                    owner_file,
                    copy_files,
                },
                holon_conditions::ConditionKind::BLOCK_IN_TWO_FILES,
            )
        } else {
            (
                holon_conditions::ConditionKind::BlockInTwoFiles {
                    owner_file,
                    copy_files,
                },
                holon_conditions::ConditionKind::BLOCK_EDITED_IN_TWO_FILES,
            )
        };
        self.bus.clear(&holon_conditions::ConditionKey {
            subject: block_id.as_str().to_string(),
            kind: other,
        });
        self.bus.emit(holon_conditions::Condition {
            subject: block_id.as_str().to_string(),
            reason,
        });
    }

    fn block_in_one_file_again(&self, block_id: &EntityUri) {
        for kind in [
            holon_conditions::ConditionKind::BLOCK_IN_TWO_FILES,
            holon_conditions::ConditionKind::BLOCK_EDITED_IN_TWO_FILES,
        ] {
            self.bus.clear(&holon_conditions::ConditionKey {
                subject: block_id.as_str().to_string(),
                kind,
            });
        }
    }

    fn deleted_block_kept_in_file(&self, block_id: &EntityUri, file: &Path) {
        self.bus.emit(holon_conditions::Condition {
            subject: block_id.as_str().to_string(),
            reason: holon_conditions::ConditionKind::DeletedBlockKeptInFile {
                file: file.display().to_string(),
            },
        });
    }

    fn deletion_undone(&self, block_id: &EntityUri, file: &Path, copy_files: &[&Path]) {
        self.bus.emit(holon_conditions::Condition {
            subject: block_id.as_str().to_string(),
            reason: holon_conditions::ConditionKind::DeletionUndoneBlockInOtherFile {
                file: file.display().to_string(),
                copy_files: copy_files.iter().map(|p| p.display().to_string()).collect(),
            },
        });
    }

    fn deletion_ended_by_edit(&self, block_id: &EntityUri, file: &Path) {
        self.bus.emit(holon_conditions::Condition {
            subject: block_id.as_str().to_string(),
            reason: holon_conditions::ConditionKind::DeletionEndedByEdit {
                file: file.display().to_string(),
            },
        });
    }

    fn deleted_block_changed_in_holon(&self, block_id: &EntityUri, file: &Path) {
        self.bus.emit(holon_conditions::Condition {
            subject: block_id.as_str().to_string(),
            reason: holon_conditions::ConditionKind::DeletedBlockChangedInHolon {
                file: file.display().to_string(),
            },
        });
    }

    fn companion_page_id_overruled(
        &self,
        folder: &str,
        existing_id: &EntityUri,
        companion_id: &EntityUri,
    ) {
        self.bus.emit(holon_conditions::Condition {
            subject: folder.to_string(),
            reason: holon_conditions::ConditionKind::CompanionPageIdOverruled {
                existing_id: existing_id.as_str().to_string(),
                companion_id: companion_id.as_str().to_string(),
            },
        });
    }

    fn file_edit_overruled(
        &self,
        block_id: &EntityUri,
        file: &Path,
        file_text: &str,
        change: holon_conditions::HolonChange,
        conflict_copy: &Path,
    ) {
        self.bus.emit(holon_conditions::Condition {
            subject: block_id.as_str().to_string(),
            reason: holon_conditions::ConditionKind::FileEditOverruled {
                file: file.display().to_string(),
                file_text: file_text.to_string(),
                change,
                conflict_copy: conflict_copy.display().to_string(),
            },
        });
    }

    fn holon_edit_overruled(
        &self,
        block_id: &EntityUri,
        file: &Path,
        holon_text: &str,
        conflicts: &[String],
        conflict_copy: &Path,
    ) {
        self.bus.emit(holon_conditions::Condition {
            subject: block_id.as_str().to_string(),
            reason: holon_conditions::ConditionKind::HolonEditOverruled {
                file: file.display().to_string(),
                holon_text: holon_text.to_string(),
                conflicts: conflicts.to_vec(),
                conflict_copy: conflict_copy.display().to_string(),
            },
        });
    }

    fn vault_sync_not_started(&self, vault: &Path, cause: &str) {
        self.bus.emit(holon_conditions::Condition {
            subject: vault.display().to_string(),
            reason: holon_conditions::ConditionKind::VaultSyncNotStarted {
                cause: cause.to_string(),
            },
        });
    }

    fn vault_state_unreadable(&self, file: &Path, kept_as: &Path, reason: &str) {
        self.bus.emit(holon_conditions::Condition {
            subject: file.display().to_string(),
            reason: holon_conditions::ConditionKind::VaultStateUnreadable {
                kept_as: kept_as.display().to_string(),
                reason: reason.to_string(),
            },
        });
    }

    fn vault_start_incomplete(&self, vault: &Path, step: &str, cause: &str) {
        self.bus.emit(holon_conditions::Condition {
            subject: vault.display().to_string(),
            reason: holon_conditions::ConditionKind::VaultStartIncomplete {
                step: step.to_string(),
                cause: cause.to_string(),
            },
        });
    }

    fn vault_backlog_ingesting(&self, vault: &Path, done: usize, total: usize) {
        self.bus.emit(holon_conditions::Condition {
            subject: vault.display().to_string(),
            reason: holon_conditions::ConditionKind::VaultBacklogIngesting { done, total },
        });
    }

    fn vault_backlog_ingested(&self, vault: &Path) {
        self.bus.clear(&holon_conditions::ConditionKey {
            subject: vault.display().to_string(),
            kind: holon_conditions::ConditionKind::VAULT_BACKLOG_INGESTING,
        });
    }

    fn written_files_unrecorded(&self, vault: &Path, files: &[&Path], cause: &str) {
        self.bus.emit(holon_conditions::Condition {
            subject: vault.display().to_string(),
            reason: holon_conditions::ConditionKind::WrittenFilesUnrecorded {
                files: files.iter().map(|f| f.display().to_string()).collect(),
                cause: cause.to_string(),
            },
        });
    }

    fn written_files_recorded(&self, vault: &Path) {
        self.bus.clear(&holon_conditions::ConditionKey {
            subject: vault.display().to_string(),
            kind: holon_conditions::ConditionKind::WRITTEN_FILES_UNRECORDED,
        });
    }

    fn undone_deletion_resolved(&self, block_id: &EntityUri) {
        self.bus.clear(&holon_conditions::ConditionKey {
            subject: block_id.as_str().to_string(),
            kind: holon_conditions::ConditionKind::DELETION_UNDONE_BLOCK_IN_OTHER_FILE,
        });
    }

    fn deleted_block_gone_from_file(&self, block_id: &EntityUri) {
        self.bus.clear(&holon_conditions::ConditionKey {
            subject: block_id.as_str().to_string(),
            kind: holon_conditions::ConditionKind::DELETED_BLOCK_KEPT_IN_FILE,
        });
    }
}

/// The subject a file's condition is keyed by: the file, so a repaired file
/// lifts its own banner and leaves the other files' standing.
/// Canonicalized because the controller's own per-file state is keyed by
/// `CanonicalPath` — two spellings of one file would otherwise raise a banner
/// its own repair cannot clear.
fn file_subject(path: &Path) -> String {
    holon_core::CanonicalPath::new(path).display().to_string()
}

/// `MountRegistry` (Inc 3) backed by the global Loro tree's mount nodes — the
/// authoritative, non-user-authorable signal for "is this id a real shared
/// subtree mount?". Delegates to `LoroShareBackend::registered_mount`.
pub struct LoroMountRegistry {
    pub backend: Arc<holon_loro::loro_share_backend::LoroShareBackend>,
}

#[async_trait]
impl holon_filesystem::MountRegistry for LoroMountRegistry {
    async fn registered_mount(
        &self,
        block_id: &EntityUri,
    ) -> anyhow::Result<Option<holon_filesystem::MountKind>> {
        self.backend
            .registered_mount(block_id.as_str())
            .await
            .map_err(|e| anyhow::anyhow!("mount registry check for {block_id}: {e}"))
    }

    async fn holds_mount(&self, block_id: &EntityUri) -> anyhow::Result<bool> {
        self.backend
            .holds_mount(block_id)
            .await
            .map_err(|e| anyhow::anyhow!("mounts at or below {block_id}: {e}"))
    }
}

/// What [`install_block_cell_registry`] did.
///
/// A typed answer, not a `bool`: "no registry" means two opposite things —
/// this wiring has no CRDT at all, or one is expected and missing — and a
/// boolean makes the second look like the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellRegistryInstall {
    /// Installed; the editor resolves `Cell<String>` and types through the
    /// CRDT.
    Installed,
    /// This wiring has no CRDT, so there is nothing to install and the editor
    /// writes through the on-blur `set_field` funnel by design.
    NotWired,
}

/// Install the Loro editor-cell registry on a `ReactiveEngine`.
///
/// **The one implementation**, so a harness cannot install the registry
/// differently from the frontend it stands in for.
///
/// Who calls it today: the TUI's `on_start` and the headless PBT frontend
/// slice. The GPUI app does NOT (D113.a) — not at start-up and not on MCP
/// reset — it types through the on-blur `set_field` funnel, because the cell
/// leg has no undo —
/// and `TestEnvironment::start_app` therefore makes the install opt-in, so a
/// windowed fixture defaults to the same leg the app runs.
///
/// Without the registry the editor resolves no `Cell`, so typing falls to the
/// on-blur `set_field` writer ("no MutableText") instead of the per-keystroke
/// CRDT path.
///
/// `crdt_enabled` is the caller's own wiring decision. With it FALSE this
/// returns [`CellRegistryInstall::NotWired`]; with it TRUE a registry that
/// cannot be resolved is an `Err`, never a quiet no-op — the caller asked for
/// the CRDT leg and must not get the other one in silence.
pub async fn install_block_cell_registry(
    injector: &fluxdi::Injector,
    reactive: &holon_frontend::reactive::ReactiveEngine,
    crdt_enabled: bool,
) -> anyhow::Result<CellRegistryInstall> {
    if !crdt_enabled {
        return Ok(CellRegistryInstall::NotWired);
    }
    let registry = injector
        .optional_resolve_async::<holon_loro::block_cell_registry::BlockCellRegistry>()
        .await
        .ok_or_else(|| {
            anyhow::anyhow!(
                "CRDT is enabled for this session but no `BlockCellRegistry` is registered, so \
                 every keystroke would fall to the on-blur `set_field` funnel instead of the \
                 per-keystroke CRDT cell. That is the leg the editor is built on, so this is a \
                 wiring error rather than a degraded mode."
            )
        })?;
    let registry_dyn: std::sync::Arc<dyn holon_frontend::cell::EntityCellRegistry> = registry;
    reactive
        .block_cell_registry
        .lock()
        .unwrap()
        .replace(registry_dyn);
    Ok(CellRegistryInstall::Installed)
}

#[cfg(test)]
mod order_minting_type_level {
    //! Type-level proof for spec 0008 §3.2 (Replication.md §5): the Loro
    //! ordering seam owns the positional [`BlockOrdering`] surface but is, by
    //! construction, UNABLE to mint order keys — it does not implement
    //! [`OrderKeyMinting`], and that trait carries the only `-> String`
    //! key-minting method. The former placeholder `new_child_anchor` that
    //! returned a `default_sort_key()` here is gone and cannot be re-added
    //! without also (illegally) implementing `OrderKeyMinting` for a Loro seam.
    use holon_core::block_ordering::BlockOrdering;
    use holon_core::block_ordering::OrderKeyMinting;

    use super::LoroBlockOrdering;

    // Positive: the Loro seam IS a positional ordering provider.
    fn _is_block_ordering(x: &LoroBlockOrdering) -> &dyn BlockOrdering {
        x
    }

    // Negative (must NOT compile): the Loro seam is not a key minter. Keeping
    // this as a compile-fail witness — uncommenting it is a hard error because
    // `LoroBlockOrdering: !OrderKeyMinting`.
    //
    // fn _is_not_a_minter(x: &LoroBlockOrdering) -> &dyn OrderKeyMinting { x }

    // Referenced so the import can't rot into a warning if the negative witness
    // above is edited; the trait is intentionally never coerced-to here.
    const _: fn() = || {
        fn _assert_object_safe(_: &dyn OrderKeyMinting) {}
    };
}
