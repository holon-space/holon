//! [`EntityCellRegistry`] for the `block` entity type.
//!
//! Phase 1 wired `block.content` to a [`LoroTextCellBacking`] when a Loro
//! doc was configured (Full mode). Phase 2 extends this with a
//! [`BlockCellRegistry::write_field`] dispatcher: every block field write
//! is offered to the registry first, which routes it through the Loro
//! authority (LoroText for `content`, LoroTree `tree.mov` for `parent_id`,
//! LoroMap meta entries for everything else). On `Ok(false)` the caller
//! falls through to direct SQL — that branch only runs in SqlOnly mode or
//! for fields without a clean Loro encoding (`sort_key`, `depth`, ...).
//!
//! Caching for the `content` cell is delegated to
//! [`holon_core::cell_registry::CellCache`] — `Weak`-keyed natural eviction
//! plus an `on_entity_deleted` proactive prune so a same-id re-create
//! can't observe a stale cell wrapping an orphaned `LoroText` container.

use std::any::Any;
use std::any::TypeId;
use std::sync::Arc;

use anyhow::Result;
use anyhow::anyhow;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::repository::CoreOperations;
use holon_core::BlockNotInWriteAuthority;
use holon_core::WriteTierAuthority;
use holon_core::block_ordering::BlockCreateRequest;
use holon_core::cell::CellBacking;
use holon_core::cell_registry::CellCache;
use holon_core::cell_registry::EntityCellRegistry;
use holon_core::cell_registry::EntityCellRegistryExt;
use holon_core::cell_registry::TreeDelete;
use holon_core::consolidator::Seen;
use loro::LoroDoc;
use loro::LoroText;

use crate::loro_backend::CONTENT_RAW;
use crate::loro_backend::LoroBackend;
use crate::loro_backend::NewBlockWithProperties;
use crate::loro_backend::TREE_NAME;
use crate::loro_document::LoroDocument;
use crate::loro_meta_cell_backing::LoroMetaCellBacking;
use crate::loro_text_cell_backing::LoroTextCellBacking;

/// Registry of [`Cell<T>`](holon_core::cell::Cell)s for `block` entity
/// fields.
///
/// Loro-backed only: `content` resolves to a `LoroText` container and
/// non-content writes dispatch through the wrapped [`LoroBackend`]. The SqlOnly
/// twin is [`holon_core::SqlOnlyCellRegistry`]; both implement
/// [`EntityCellRegistry`], and the composition root picks one.
pub struct BlockCellRegistry {
    cache: CellCache,
    doc: Arc<LoroDoc>,
    /// The device-local layout doc. Cell resolution probes it alongside the
    /// global doc: a layout block's `content` container lives there, and a
    /// registry that only knew the global doc would report it missing.
    layout_doc: Option<Arc<LoroDoc>>,
    backend: Arc<LoroBackend>,
    /// The dispatcher's write-tier authority.
    ///
    /// A content cell and `create_entity_sync` write the Loro doc directly, so
    /// they are writers in the sense of Model.md invariant 4 and must carry the
    /// same decision the dispatcher carries — not a second rule
    /// (`ReadOnlyDocuments` answers both).
    write_tier: Arc<dyn WriteTierAuthority>,
    /// Where an editor cell discloses a keystroke the doc's write lock
    /// refused. Absent in the SqlOnly and test registries, whose cells then
    /// return the error without raising a condition.
    bus: Option<Arc<holon_conditions::ConditionBus>>,
    /// Arms the vault's text-undo manager the first time an EDITOR cell is
    /// handed out, and a runtime to do it on.
    ///
    /// An editor cell is live exactly when typing becomes possible, which is
    /// the first moment a manager can have anything to record. Arming at
    /// document-open instead would put a Loro subscriber on the whole boot
    /// ingest, where there is no typing — measured as roughly double the
    /// vault-scale wall time (see `LoroDocumentStore::ensure_text_undo`).
    text_undo_arm: Option<(
        crate::loro_document_store::LoroDocumentStore,
        tokio::runtime::Handle,
    )>,
}

impl BlockCellRegistry {
    /// Construct a Loro-backed registry from the shared `LoroDocument`. The
    /// registry walks the tree on demand to resolve `(block_id, "content")`
    /// to a `LoroText` container, and dispatches non-content writes through
    /// the wrapped [`LoroBackend`] (Phase 2 authority flip).
    pub fn with_loro(
        loro_doc: Arc<LoroDocument>,
        layout: Arc<LoroDocument>,
        write_tier: Arc<dyn WriteTierAuthority>,
        clock: Arc<dyn holon_api::Clock>,
    ) -> Self {
        // ALLOW(loro_doc_escape): the cell backings' retained container handles
        // read single containers of already-born blocks; the scoped-capability
        // ruling keeps them outside the doc-boundary lock.
        let doc = loro_doc.doc();
        // ALLOW(loro_doc_escape): same scoped-capability ruling, layout doc.
        let layout_doc = layout.doc();
        let backend = Arc::new(LoroBackend::from_document(loro_doc, clock).with_layout_doc(layout));
        Self {
            cache: CellCache::new(),
            doc,
            layout_doc: Some(layout_doc),
            backend,
            write_tier,
            text_undo_arm: None,
            bus: None,
        }
    }

    /// Follow mounts into the shares loaded on this device. Without it every
    /// structural write through this registry misses shared content — the
    /// block is not in the global tree — and falls through to a SQL-only write
    /// that the share never sees.
    pub fn with_shared_trees(
        mut self,
        store: Arc<dyn crate::shared_tree::SharedTreeStore>,
    ) -> Self {
        Arc::get_mut(&mut self.backend)
            .expect("the registry's backend is shared only once construction ends")
            .set_shared_trees(store);
        self
    }

    /// Disclose a keystroke the document's write lock refuses. Without this
    /// an editor cell returns the error and the frontends log it, so the user
    /// keeps text the store never took.
    pub fn with_condition_bus(mut self, bus: Arc<holon_conditions::ConditionBus>) -> Self {
        self.bus = Some(bus);
        self
    }

    /// Arm the vault's text-undo manager when the first editor cell is handed
    /// out. Without this the registry hands out editable cells and nothing
    /// records the typing.
    pub fn with_text_undo_arming(
        mut self,
        store: crate::loro_document_store::LoroDocumentStore,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        self.text_undo_arm = Some((store, runtime));
        self
    }

    /// Build the manager if it is not built yet. Idempotent and cheap after
    /// the first call (one read lock).
    fn arm_text_undo(&self) {
        let Some((store, runtime)) = self.text_undo_arm.as_ref() else {
            return;
        };
        let store = store.clone();
        // Own thread: this runs on a reactor worker, where a bare `block_on`
        // panics.
        let armed = std::thread::scope(|s| {
            s.spawn(|| runtime.block_on(store.ensure_text_undo()))
                .join()
                .expect("the text-undo arming thread panicked")
        });
        if let Err(e) = armed {
            // Disclosed, not swallowed: typing still works, undo does not.
            tracing::error!(
                error = %format!("{e:#}"),
                "[BlockCellRegistry] could not arm the text-undo manager; typing will not be \
                 undoable in this session"
            );
        }
    }

    /// The refusal a USER's write to `uri` earns, per the dispatcher's own
    /// authority.
    fn write_tier_refusal(&self, uri: &EntityUri) -> Result<Option<holon_core::EditRefused>> {
        let authority = &self.write_tier;
        if !authority.any_read_only_documents() {
            return Ok(None);
        }
        authority
            .refusal_for(uri.as_str())
            .map_err(|e| anyhow!("write-tier lookup for {uri}: {e}"))
    }

    /// The one write-tier check every create leg runs before touching the tree.
    fn refuse_create_under(&self, parent_id: &EntityUri) -> Result<()> {
        match self.write_tier_refusal(parent_id)? {
            Some(refusal) => Err(anyhow::Error::new(refusal)),
            None => Ok(()),
        }
    }

    /// Convenience constructor that takes a raw `Arc<LoroDoc>`. Used by
    /// tests and integration test fixtures (`pbt/sut.rs`) that build a
    /// `LoroDoc` directly via the `loro` crate without going through
    /// `LoroDocumentStore`. Production callers should prefer
    /// [`Self::with_loro`].
    pub fn with_loro_doc(
        doc: Arc<LoroDoc>,
        write_tier: Arc<dyn WriteTierAuthority>,
        clock: Arc<dyn holon_api::Clock>,
    ) -> Self {
        let loro_doc = LoroDocument::from_existing(doc.clone(), "test");
        let backend = Arc::new(LoroBackend::from_document(Arc::new(loro_doc), clock));
        Self {
            cache: CellCache::new(),
            doc,
            layout_doc: None,
            backend,
            write_tier,
            text_undo_arm: None,
            bus: None,
        }
    }

    /// The docs cell resolution walks, in probe order.
    fn docs(&self) -> impl Iterator<Item = &Arc<LoroDoc>> {
        std::iter::once(&self.doc).chain(self.layout_doc.iter())
    }

    /// The meta map of the canonical node carrying `block_id`, from the
    /// stable-id index of each doc in probe order — the read/write root shared
    /// by the content container and every scalar property. Errors loudly if the
    /// block isn't in the tree (inbound consumer hasn't applied the create yet,
    /// or it was never imported), never silently falling to SQL.
    fn resolve_node_meta(&self, block_id: &str) -> Result<(Arc<LoroDoc>, loro::LoroMap)> {
        let bare_id = block_id.strip_prefix("block:").unwrap_or(block_id);
        for doc in self.docs() {
            let Some(node) = LoroDocument::from_existing(doc.clone(), "cell-registry")
                .find_by_stable_id(bare_id)?
            else {
                continue;
            };
            let meta = doc
                .get_tree(TREE_NAME)
                .get_meta(node)
                .map_err(|e| anyhow!("tree.get_meta({node:?}) for {block_id}: {e:#}"))?;
            return Ok((doc.clone(), meta));
        }
        Err(anyhow!(
            "Block {block_id} not found in Loro tree (inbound consumer hasn't applied the create \
             event yet, or the block was never imported)"
        ))
    }

    fn resolve_loro_text_container(&self, block_id: &str) -> Result<(Arc<LoroDoc>, LoroText)> {
        let (doc, meta) = self.resolve_node_meta(block_id)?;
        // Source blocks keep their content in the SOURCE_CODE container
        // (`write_content_to_meta`), text blocks in CONTENT_RAW. Binding
        // CONTENT_RAW unconditionally silently forked source-block content:
        // `set_field("content")` (org re-ingest of an index.org swap) wrote a
        // container that `read_content_from_meta` never reads — the update was
        // lost and Loro kept serving the stale source text.
        let content_key = match meta.get(crate::loro_backend::CONTENT_TYPE) {
            Some(loro::ValueOrContainer::Value(v))
                if v.as_string().is_some_and(|s| s.as_str() == "source") =>
            {
                crate::loro_backend::SOURCE_CODE
            }
            _ => CONTENT_RAW,
        };
        let text = crate::mergeable_child::ensure_text(&meta, content_key)
            .map_err(|e| anyhow!("content child {content_key} for {block_id}: {e:?}"))?;
        Ok((doc, text))
    }

    /// Parse an edge-field write value (`Value::Array` of strings, or
    /// `Value::Null` for the empty set) into owned strings — the on-the-wire
    /// shape every edge field shares (tag strings or id strings), stored as a
    /// JSON string array. Fails loud on any non-string entry.
    fn parse_edge_string_targets(field: &str, value: &Value) -> Result<Vec<String>> {
        match value {
            Value::Array(items) => items
                .iter()
                .map(|v| {
                    v.as_string().map(String::from).ok_or_else(|| {
                        anyhow!("write_field({field}): edge target entry not a string: {v:?}")
                    })
                })
                .collect(),
            Value::Null => Ok(Vec::new()),
            other => Err(anyhow!(
                "write_field({field}): expected Array of strings, got {other:?}"
            )),
        }
    }
}

/// The refusal of a write on `block`, which the tree does not hold (D69.a).
fn not_held(block: &EntityUri) -> anyhow::Error {
    BlockNotInWriteAuthority::new(block.clone(), holon_core::ProjectionRead::NotRead).into()
}

/// Resolve `parent_id` to a node that exists in the Loro tree, standing up a
/// placeholder root for it when it does not — a child reached before its own
/// parent's create, which the org scan does routinely.
///
/// The placeholder carries NO content and NO tags, so its outbound projection
/// writes an empty, untagged row over whatever the parent already had in SQL.
/// That is why it is disclosed here and why the create path COMPLETES such a
/// node (content + home) the moment the real create for it arrives.
async fn resolve_parent_or_placeholder(
    backend: &Arc<LoroBackend>,
    parent_id: &EntityUri,
    child_id: &EntityUri,
) -> Result<EntityUri> {
    if parent_id.is_no_parent()
        || parent_id.is_sentinel()
        || backend.is_live_anywhere(parent_id.id()).await
    {
        return Ok(parent_id.clone());
    }
    tracing::warn!(
        child = %child_id,
        parent = %parent_id,
        "standing up an EMPTY placeholder root for a parent not yet in the Loro tree"
    );
    let placeholder = backend
        .create_placeholder_root(parent_id.id())
        .await
        .map_err(|e| anyhow!("create_placeholder_root({parent_id}): {e:#}"))?;
    // ALLOW(entity_uri_from_raw): placeholder id String from
    // backend.create_placeholder_root() (Loro adapter output)
    Ok(EntityUri::from_raw(&placeholder))
}

#[async_trait::async_trait]
impl EntityCellRegistry for BlockCellRegistry {
    fn live_field_any(
        &self,
        uri: &EntityUri,
        field: &str,
        type_id: TypeId,
    ) -> Result<Arc<dyn Any + Send + Sync>> {
        let block_id_owned = uri.id().to_string();

        // `content` is rich text on its own LoroText container.
        if field == "content" {
            if type_id != TypeId::of::<String>() {
                return Err(anyhow!(
                    "BlockCellRegistry::live_field_any: field \"content\" requires T=String \
                     (caller asked for a different type)"
                ));
            }
            return self.cache.get_or_construct::<String, _>(uri, field, || {
                let (doc, text) = self.resolve_loro_text_container(&block_id_owned)?;
                let backing =
                    LoroTextCellBacking::disclosing(doc, text, self.bus.clone(), uri.to_string())?;
                Ok(Arc::new(backing) as Arc<dyn CellBacking<String>>)
            });
        }

        // Every other field is a scalar, resolved on the node meta map.
        let backend = self.backend.clone();
        let (doc, meta) = self.resolve_node_meta(&block_id_owned)?;
        let schemed_id = uri.to_string();
        let make = |m: loro::LoroMap| (doc.clone(), backend.clone(), m, schemed_id.clone());

        if type_id == TypeId::of::<bool>() {
            let mk = make(meta);
            self.cache.get_or_construct::<bool, _>(uri, field, || {
                Ok(Arc::new(LoroMetaCellBacking::<bool>::new(
                    mk.0,
                    mk.1,
                    mk.2,
                    mk.3,
                    field.to_string(),
                )?) as Arc<dyn CellBacking<bool>>)
            })
        } else if type_id == TypeId::of::<i64>() {
            let mk = make(meta);
            self.cache.get_or_construct::<i64, _>(uri, field, || {
                Ok(Arc::new(LoroMetaCellBacking::<i64>::new(
                    mk.0,
                    mk.1,
                    mk.2,
                    mk.3,
                    field.to_string(),
                )?) as Arc<dyn CellBacking<i64>>)
            })
        } else if type_id == TypeId::of::<String>() {
            let mk = make(meta);
            self.cache.get_or_construct::<String, _>(uri, field, || {
                Ok(Arc::new(LoroMetaCellBacking::<String>::new(
                    mk.0,
                    mk.1,
                    mk.2,
                    mk.3,
                    field.to_string(),
                )?) as Arc<dyn CellBacking<String>>)
            })
        } else if type_id == TypeId::of::<Value>() {
            let mk = make(meta);
            self.cache.get_or_construct::<Value, _>(uri, field, || {
                Ok(Arc::new(LoroMetaCellBacking::<Value>::new(
                    mk.0,
                    mk.1,
                    mk.2,
                    mk.3,
                    field.to_string(),
                )?) as Arc<dyn CellBacking<Value>>)
            })
        } else {
            Err(anyhow!(
                "BlockCellRegistry::live_field_any: scalar field {field:?} has no cell for the \
                 requested type (supported: bool, i64, String, Value)"
            ))
        }
    }

    /// The editor's cell. `content` is the only field a user types into, so it
    /// is the only one the write tier can refuse; the rest are the same cells
    /// the store's own legs take.
    fn editable_field_any(
        &self,
        uri: &EntityUri,
        field: &str,
        type_id: TypeId,
    ) -> Result<Arc<dyn Any + Send + Sync>> {
        let cell_any = self.live_field_any(uri, field, type_id)?;
        if field != "content" {
            return Ok(cell_any);
        }
        // A content cell was asked for by the EDITOR, so typing is now
        // possible: this is the moment the undo manager must exist.
        self.arm_text_undo();
        let Some(refusal) = self.write_tier_refusal(uri)? else {
            return Ok(cell_any);
        };
        let authority = &self.write_tier;
        let cell = cell_any
            .downcast::<holon_core::cell::Cell<String>>()
            .map_err(|_| anyhow!("the `content` cell for {uri} is not a Cell<String>"))?;
        // NOT cached: the cache holds the container handle every writer shares,
        // and only this one is refused.
        let guarded = holon_core::cell::ReadOnlyTextCellBacking::new(
            cell.inner_arc().clone(),
            authority.clone(),
            refusal,
        )?;
        Ok(Arc::new(holon_core::cell::Cell::from_backing(
            Arc::new(guarded) as Arc<dyn CellBacking<String>>
        )) as Arc<dyn Any + Send + Sync>)
    }

    fn on_entity_deleted(&self, uri: &EntityUri) {
        self.cache.evict_uri(uri);
    }

    /// Typed positional write: routes a (parent, after_id) intent straight to
    /// `LoroBackend::update_block_position`. A block the tree does not hold is
    /// refused with [`BlockNotInWriteAuthority`].
    async fn write_position(
        &self,
        uri: &EntityUri,
        parent_id: &str,
        after_id: Option<&str>,
    ) -> Result<bool> {
        let backend = self.backend.clone();
        if !backend.is_live_anywhere(uri.id()).await {
            return Err(not_held(uri));
        }
        backend
            .update_block_position(uri.id(), parent_id, after_id)
            .await
            .map_err(|e| anyhow!("update_block_position({}): {e:#}", uri.id()))?;
        Ok(true)
    }

    /// Authoritative block create through `LoroBackend::create_block` +
    /// `update_block_position`. The chord-op (`split_block`) drives this
    /// instead of `BlockOperations::create` so the new block lands in the
    /// Loro tree first; the outbound projector then emits the SQL INSERT
    /// tagged `EventOrigin::Loro`, which the inbound gate `EchoSuppress`es
    /// rather than dropping as an unmigrated SQL-direct write. SqlOnly
    /// mode returns `Ok(false)` so the caller falls back to the SQL path.
    fn create_entity_sync(
        &self,
        parent_id: &EntityUri,
        after_id: Option<&EntityUri>,
        new_id: &EntityUri,
        content: holon_api::BlockContent,
        properties: &std::collections::HashMap<String, holon_api::Value>,
        edges: &holon_api::BlockEdges,
    ) -> Result<bool> {
        // Narrow on purpose: this path exists for the creation-slot keystroke,
        // where the parent is the page the caret is in and is already in the
        // tree. Anything else — an anchor or parent that is not live, an id
        // that already exists — DECLINES to `Ok(false)` and takes the async
        // path, rather than growing a second implementation of the exotic
        // cases (placeholder roots, positional re-anchoring) that would then
        // have to be kept in step.
        self.refuse_create_under(parent_id)?;
        let backend = &self.backend;
        if after_id.is_some() || backend.is_live_anywhere_sync(new_id.id()) {
            return Ok(false);
        }
        if !(parent_id.is_no_parent()
            || parent_id.is_sentinel()
            || backend.is_live_anywhere_sync(parent_id.id()))
        {
            return Ok(false);
        }
        backend
            .create_block_with_properties_sync(
                parent_id.clone(),
                content,
                Some(new_id.clone()),
                properties,
                edges,
            )
            .map_err(|e| anyhow!("create_block_sync({new_id}): {e:#}"))?;
        Ok(true)
    }

    async fn create_entity(
        &self,
        parent_id: &EntityUri,
        after_id: Option<&EntityUri>,
        new_id: &EntityUri,
        content: holon_api::BlockContent,
        properties: &std::collections::HashMap<String, holon_api::Value>,
        edges: &holon_api::BlockEdges,
    ) -> Result<bool> {
        self.refuse_create_under(parent_id)?;
        let backend = self.backend.clone();
        // Refused BEFORE touching the tree: a create that fails on its anchor
        // after `create_block` leaves placeholder roots and empty-text nodes
        // behind.
        if let Some(after) = after_id
            && !backend.is_live_anywhere(after.id()).await
        {
            return Err(not_held(after));
        }
        // Idempotent: if the node already exists in the tree (e.g. the org
        // initial scan calls this for a block a prior scan/seed already
        // placed), skip the create — `create_block` would mint a duplicate
        // node for the same stable id. Still apply the requested position.
        if backend.is_live_anywhere(new_id.id()).await {
            if let Some(after) = after_id {
                backend
                    .update_block_position(new_id.id(), parent_id.as_str(), Some(after.id()))
                    .await
                    .map_err(|e| anyhow!("update_block_position({new_id}): {e:#}"))?;
            }
            // Reconcile the requested edge fields against the existing node —
            // but only WRITE when the tree's current value differs from the
            // request.
            //
            // The existing node may be a tagless placeholder root, auto-created
            // (below) when a child's `create_in_tree` reached this id before
            // its own create call: reconciling its tags keeps a page document's
            // `Page` marker in Loro (otherwise the outbound projector diffs
            // Loro(no tag) against SQL(Page) and wipes the SQL tag). But
            // re-asserting a value the node ALREADY carries still emits a Loro
            // op → DiffEvent → SQL junction DELETE+INSERT: gratuitous churn on
            // every boot re-seed and org re-scan, and — on a restart, where the
            // persisted matview keeps a tag its emptied base table no longer
            // holds — the delta that DOUBLES the matview tag row. Comparing
            // against the Loro tree (the authority, fully loaded before the
            // seed runs) makes the skip deterministic, unlike diffing the
            // lagging SQL projection during boot.
            let current = backend
                .get_block(new_id.id())
                .await
                .map_err(|e| anyhow!("get_block({new_id}) for edge reconcile: {e:#}"))?;
            // Content half of the same placeholder reconcile. A placeholder
            // root is created with NO content, and its outbound projection
            // writes that "" over the parent's real SQL row — permanently,
            // because no later call ever gave the node its content. Completing
            // it here is clobber-free by construction (an empty node has
            // nothing to lose) and re-homes it off the tree root, where it was
            // parked. The re-home resolves its own parent through the SAME
            // placeholder-standing-up path, so a whole ancestor chain reached
            // bottom-up (the folder-companion vault shape) still lands homed
            // instead of stranding pages at the root — where write-back would
            // RELOCATE their org files out of their folders.
            let requested_is_empty = matches!(
                &content, holon_api::BlockContent::Text { raw } if raw.trim().is_empty()
            );
            if !requested_is_empty && current.content.trim().is_empty() {
                tracing::warn!(
                    id = %new_id,
                    "completing an empty placeholder root with this create's content"
                );
                backend
                    .complete_placeholder_content(new_id.id(), &content)
                    .await
                    .map_err(|e| anyhow!("complete_placeholder_content({new_id}): {e:#}"))?;
                let home = resolve_parent_or_placeholder(&backend, parent_id, new_id).await?;
                backend
                    .update_block_position(new_id.id(), home.as_str(), after_id.map(|a| a.id()))
                    .await
                    .map_err(|e| anyhow!("update_block_position({new_id}) placeholder: {e:#}"))?;
            }
            if !edges.tags.is_empty() && current.tags != edges.tags {
                backend
                    .set_block_tags(new_id.id(), &edges.tags.to_vec())
                    .await
                    .map_err(|e| anyhow!("set_block_tags({new_id}): {e:#}"))?;
            }
            // A non-tag edge set is skipped when empty, so a reconcile cannot
            // clobber targets set elsewhere; otherwise written only when it
            // differs. Iterating `EdgeField::ALL` is what keeps a newly added
            // edge field from being dropped on this path.
            let mut desired = current.clone();
            edges.apply_to(&mut desired);
            for field in holon_api::EdgeField::ALL {
                if field == holon_api::EdgeField::Tags
                    || field.is_empty(&desired)
                    || !field.differs(&current, &desired)
                {
                    continue;
                }
                let holon_api::Value::Array(targets) = field.param_value(&desired) else {
                    unreachable!("EdgeField::param_value is always an Array");
                };
                let plain: Vec<String> = targets
                    .iter()
                    .map(|v| {
                        v.as_string()
                            .expect("EdgeField::param_value yields string entries")
                            .to_string()
                    })
                    .collect();
                backend
                    .set_block_edge_field(new_id.id(), field.column(), &plain)
                    .await
                    .map_err(|e| {
                        anyhow!("set_block_edge_field({new_id}, {}): {e:#}", field.column())
                    })?;
            }
            return Ok(true);
        }
        let resolved_parent = resolve_parent_or_placeholder(&backend, parent_id, new_id).await?;
        backend
            .create_block_with_properties(
                resolved_parent,
                content,
                Some(new_id.clone()),
                properties,
                edges,
            )
            .await
            .map_err(|e| anyhow!("create_block({new_id}): {e:#}"))?;
        if let Some(after) = after_id {
            backend
                .update_block_position(new_id.id(), parent_id.as_str(), Some(after.id()))
                .await
                .map_err(|e| anyhow!("update_block_position({new_id}): {e:#}"))?;
        }
        Ok(true)
    }

    /// Authoritative block delete through `LoroBackend::delete_block`. Mirrors
    /// [`create_entity`](EntityCellRegistry::create_entity): the block leaves
    /// the Loro tree first and the outbound projector emits the SQL DELETE.
    /// Drivers: the org reconciler and `join_block`'s merged-away-block
    /// delete. A block the tree does not hold is refused with
    /// [`BlockNotInWriteAuthority`].
    async fn delete_entity(&self, uri: &EntityUri) -> Result<bool> {
        let backend = self.backend.clone();
        if !backend.is_live_anywhere(uri.id()).await {
            return Err(not_held(uri));
        }
        backend
            .delete_block(uri.id())
            .await
            .map_err(|e| anyhow!("delete_block({uri}): {e:#}"))?;
        self.cache.evict_uri(uri);
        Ok(true)
    }

    async fn is_share_root(&self, uri: &EntityUri) -> Result<bool> {
        self.backend
            .is_page_share_root(uri.as_str())
            .await
            .map_err(|e| anyhow!("classify {uri}: {e:#}"))
    }

    async fn delete_exiting_shares(&self, uri: &EntityUri) -> Result<TreeDelete> {
        if !self.backend.is_live_anywhere(uri.id()).await {
            return Err(not_held(uri));
        }
        let exited = self
            .backend
            .delete_exiting_shares(uri.as_str(), crate::shared_tree::ExitRoot::WithSubtree)
            .await
            .map_err(|e| anyhow!("delete {uri} with the shares it removes: {e:#}"))?;
        for share in &exited {
            self.cache.evict_uri(&share.handle);
        }
        self.cache.evict_uri(uri);
        Ok(if exited.is_empty() {
            TreeDelete::Deleted
        } else {
            TreeDelete::DeletedExitingShares(
                exited
                    .iter()
                    .map(crate::loro_backend::RemovedShare::exited)
                    .collect(),
            )
        })
    }

    /// [`create_entity`](EntityCellRegistry::create_entity) for a whole chunk
    /// of creates, in ONE Loro commit — the cold-boot ingest's dominant cost.
    ///
    /// Per-block `create_entity` pays an existence probe
    /// (`is_live_anywhere`) that MISSES for every genuinely-new block and
    /// therefore walks all live nodes: O(nodes) per create, i.e. quadratic in
    /// one file's block count. Here the id cache is warmed ONCE per chunk, so
    /// the same existence question is answered from the cache and only the
    /// blocks that really do exist take the per-block reconcile path (which is
    /// `create_entity` verbatim — no second implementation of it).
    ///
    /// Returns one `persisted` flag per request, in request order, with the
    /// same meaning as `create_entity`: `false` = the caller owns the create
    /// (SqlOnly mode).
    async fn create_entities(&self, requests: &[BlockCreateRequest]) -> Result<Vec<bool>> {
        let backend = self.backend.clone();
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = vec![false; requests.len()];
        let mut fresh: Vec<(usize, NewBlockWithProperties)> = Vec::new();
        // Ids this chunk is about to create. A parent in here is NOT absent —
        // it is created earlier in this same batch (requests arrive in document
        // order, parents first) and the write loop resolves it through the
        // stable-id index, which hears each node the batch writes. Standing up
        // a placeholder root for one would mint a SECOND node for the same
        // stable id, which is how a batched ingest lost blocks.
        let will_create: std::collections::HashSet<&str> =
            requests.iter().map(|r| r.id.id()).collect();
        for (idx, request) in requests.iter().enumerate() {
            // The global lookup knows the global tree only; a block of a loaded
            // share (a received page an org file names) is in the tree too.
            if backend
                .find_tree_id_by_stable_id_sync(request.id.id())
                .is_some()
                || backend
                    .is_live_in_a_share(request.id.id())
                    .map_err(|e| anyhow!("create_entities({}): {e}", request.id))?
            {
                // Already in the tree: the idempotent reconcile path
                // (placeholder completion, edge-field reconcile) is subtle and
                // rare on a cold boot — run the single-block seam unchanged.
                out[idx] = self
                    .create_entity(
                        &request.parent_id,
                        None,
                        &request.id,
                        request.content.clone(),
                        &request.properties,
                        &request.edges,
                    )
                    .await?;
                continue;
            }
            let resolved_parent = if will_create.contains(request.parent_id.id()) {
                request.parent_id.clone()
            } else {
                resolve_parent_or_placeholder(&backend, &request.parent_id, &request.id).await?
            };
            fresh.push((
                idx,
                NewBlockWithProperties {
                    parent_id: resolved_parent,
                    id: request.id.clone(),
                    content: request.content.clone(),
                    properties: request.properties.clone(),
                    edges: request.edges.clone(),
                },
            ));
        }
        if !fresh.is_empty() {
            let payload: Vec<NewBlockWithProperties> =
                fresh.iter().map(|(_, r)| r.clone()).collect();
            let n = payload.len();
            backend
                .create_blocks_with_properties(payload)
                .await
                .map_err(|e| anyhow!("create_blocks_with_properties({n} block(s)): {e:#}"))?;
            for (idx, _) in fresh {
                out[idx] = true;
            }
        }
        Ok(out)
    }

    async fn entity_ever_seen(&self, id: &EntityUri) -> Result<Seen> {
        self.backend
            .ever_seen(id)
            .await
            .map_err(|e| anyhow!("entity_ever_seen({id}): {e}"))
    }

    /// Children of `parent_id` in authoritative Loro tree order (full-URI
    /// form, e.g. `"block:foo"`). Returns `None` in SqlOnly mode, where the
    /// SQL cache is the order authority. Used by `BlockOrdering::children`
    /// so the org-scan place loop can observe blocks the instant they enter
    /// the Loro tree via `create_in_tree` — during the initial scan the
    /// outbound projector is not running yet, so the SQL cache is empty for
    /// freshly-created blocks and a cache read would spuriously time out.
    async fn live_children(&self, parent_id: &str) -> Result<Option<Vec<String>>> {
        let backend = self.backend.clone();
        // Unseeded-vault guard (same family as the `create_entity`
        // after-anchor and `write_field` guards): a parent present in SQL but
        // absent from the Loro tree is a pre-Loro vault opened without a seed
        // pass. Loro has no opinion on that subtree's order, so answer `None`
        // and let the SQL cache own it — ALLOW(fallback): disclosed via warn;
        // erroring here aborted the whole OrgMode initial scan ("Cannot
        // resolve parent_id to TreeID") and the app never started on
        // upgraded vaults. Sentinel/no-parent parents read `tree.roots()`
        // and need no node, so they go straight through.
        // ALLOW(entity_uri_from_raw): parent_id &str backend API param (accepts
        // both id formats)
        let parent_uri = EntityUri::from_raw(parent_id);
        if !parent_uri.is_no_parent()
            && !parent_uri.is_sentinel()
            && !backend.is_live_anywhere(parent_id).await
        {
            tracing::warn!(
                parent_id,
                "live_children: parent has no Loro tree node (unseeded vault) — SQL cache owns \
                 this subtree's order"
            );
            return Ok(None);
        }
        // Only a share whose load FAILED: one not loaded yet still refuses.
        // ALLOW(fallback): disclosed by the boot's RehydrationFailed condition.
        if backend
            .mounts_failed_share(parent_id)
            .await
            .map_err(|e| anyhow!("live_children({parent_id}): {e:#}"))?
        {
            tracing::warn!(
                parent_id,
                "live_children: this block mounts a share whose document failed to load — SQL \
                 cache owns its children"
            );
            return Ok(None);
        }
        let kids = backend
            .list_row_children(parent_id)
            .await
            .map_err(|e| anyhow!("live_children({parent_id}): {e:#}"))?;
        Ok(Some(kids))
    }

    /// True when this registry is backed by a Loro doc (the outbound projector
    /// owns the SQL `block_raw` row). This is the concrete capability-detection
    /// boundary: the composition root feeds it to
    /// [`CapabilityProfile::detect`](holon_api::capability::CapabilityProfile::detect)
    /// to resolve the mechanism profile. The one place "Loro" is named in the
    /// order/consolidator axis — everything downstream branches on
    /// `Consolidator`. False in the direct-store mode.
    fn has_loro_backing(&self) -> bool {
        true
    }

    /// Copy-on-write seed refresh. For each `(id, content)` whose block already
    /// exists in the Loro authority with DIFFERENT content, rewrite the content
    /// to the current shipped-asset value via `update_block_text` (which routes
    /// Source → `SOURCE_CODE`, Text → `CONTENT_RAW` by the block's stored
    /// content_type). Compares against the authority FIRST, so re-seeding an
    /// UNCHANGED default layout emits NO Loro op — boot re-seed is churn-free.
    /// A block with no tree node yet is skipped (the create pass seeds it
    /// fresh). Returns how many blocks were refreshed. SqlOnly: `Ok(0)` — there
    /// is no separate Loro authority to reconcile against.
    async fn reseed_content(&self, blocks: &[(EntityUri, String)]) -> Result<usize> {
        let backend = self.backend.clone();
        let mut refreshed = 0usize;
        for (id, content) in blocks {
            if !backend.is_live_anywhere(id.id()).await {
                continue;
            }
            let current = backend
                .get_block(id.id())
                .await
                .map_err(|e| anyhow!("reseed_content get_block({id}): {e:#}"))?;
            if &current.content != content {
                backend
                    .update_block_text(id.id(), content)
                    .await
                    .map_err(|e| anyhow!("reseed_content update_block_text({id}): {e:#}"))?;
                tracing::info!(
                    "[seed] copy-on-write refresh: {id} default-layout content updated from the                      shipped asset ({} -> {} chars)",
                    current.content.len(),
                    content.len()
                );
                refreshed += 1;
            }
        }
        Ok(refreshed)
    }

    /// Write a single block field through the Loro authority. Returns
    /// `Ok(true)` when the write landed via Loro; `Ok(false)` when this
    /// registry can't handle the field (one whose Loro encoding doesn't
    /// round-trip cleanly to SQL today — `depth` is derived from tree
    /// structure; the `_expected_*` watermark fields produced by the outbound
    /// projector are control metadata, not field writes). On `Ok(false)` the
    /// caller falls through to the SQL `set_field` path. A block the tree does
    /// not hold is refused with [`BlockNotInWriteAuthority`], whatever the
    /// field.
    async fn write_field(&self, uri: &EntityUri, field: &str, value: Value) -> Result<bool> {
        let backend = self.backend.clone();

        // Watermark / control fields produced by `LoroSyncController`'s
        // outbound diff. They're not field writes; they're WHERE-clause
        // hints for the SQL UPDATE the projector emits. Pass straight
        // through to SQL.
        if field.starts_with("_expected_") {
            return Ok(false);
        }
        if !backend.is_live_anywhere(uri.id()).await {
            return Err(not_held(uri));
        }

        // Fields without a clean Loro encoding today. Keep them on the
        // SQL path; the inbound consumer (when it sees a non-Loro origin
        // CDC event) reflects them back into Loro where applicable.
        // - `id`: the row's primary key, never reassigned
        // - `depth`: no SQL column; consumers derive depth from the tree
        // - `content_type`, `source_name`: stored in Loro but written by
        //   `update_block_text` / chord-time content create paths, not by
        //   `set_field` callers
        // (`source_language` IS handled below: the org re-ingest of an
        // `index.org` swap legitimately changes a src block's language via
        // `set_field`, and an SQL-direct write would fork the authority.)
        if matches!(field, "id" | "depth" | "content_type" | "source_name") {
            return Ok(false);
        }

        let id = uri.to_string();
        match field {
            "content" => {
                let s = value.as_string().map(String::from).ok_or_else(|| {
                    anyhow!("write_field(content): expected String, got {value:?}")
                })?;
                let cell =
                    (self as &dyn EntityCellRegistry).live_field::<String>(uri, "content")?;
                let debug = std::env::var("HOLON_CELL_WRITE_DEBUG").is_ok();
                let before = debug.then(|| cell.current());
                cell.set(s.clone()).await?;
                if debug {
                    tracing::warn!(
                        "[CELL_WRITE] content {uri}: {:?} -> {:?} (now {:?})",
                        before,
                        s,
                        cell.current()
                    );
                }
                Ok(true)
            }
            "source_language" => {
                let s = value.as_string().map(String::from).ok_or_else(|| {
                    anyhow!("write_field(source_language): expected String, got {value:?}")
                })?;
                backend
                    .set_source_language(&id, &s)
                    .await
                    .map_err(|e| anyhow!("set_source_language({id}): {e:#}"))?;
                Ok(true)
            }
            "parent_id" => {
                let s = value.as_string().map(String::from).ok_or_else(|| {
                    anyhow!("write_field(parent_id): expected String, got {value:?}")
                })?;
                backend
                    .update_parent_id(&id, s)
                    .await
                    .map_err(|e| anyhow!("update_parent_id({id}): {e:#}"))?;
                Ok(true)
            }
            _ if holon_api::EdgeField::is_edge_column(field) => {
                // Set-valued edge field
                // (`tags`/`requires`/`advice_suppressed`): write the tree
                // node's dedicated meta key so the Loro→SQL projector reads it
                // into the matching junction table. Generic over every
                // `EdgeField` member — routing to `properties` (the
                // `_` cell arm) would drop it from the junction.
                let targets = Self::parse_edge_string_targets(field, &value)?;
                holon_api::EdgeField::from_drawer_key(field)
                    .expect("is_edge_column matched an EdgeField")
                    .refuse_malformed_targets(&targets)?;
                backend
                    .set_block_edge_field(&id, field, &targets)
                    .await
                    .map_err(|e| anyhow!("set_block_edge_field({id}, {field}): {e:#}"))?;
                Ok(true)
            }
            "sort_key" => {
                // Sibling order is owned by `place()`/`tree.mov_after` and
                // projected to SQL from the Loro fractional index by the
                // outbound snapshot projection — a block's `sort_key` is never
                // written through `set_field`. The org sync path explicitly
                // omits it (`build_block_params`). A `set_field("sort_key")`
                // reaching here is a bug, not a positional intent — fail loud
                // rather than silently mis-route it to the meta `properties`
                // map (which `read_block_from_tree` ignores in favour of the
                // fractional index).
                Err(anyhow!(
                    "write_field(sort_key) is unsupported: order is owned by place()/mov_after \
                     and projected from the fractional index; a set_field(\"sort_key\") reached \
                     the cell registry for {id} — bug"
                ))
            }
            "task_state" => {
                // `task_state` travels with the category the engine classified
                // from the document's ring; both keys land in ONE
                // `update_block_properties` commit (per-key LWW merge, H3).
                let (keyword, category) = match holon_api::TaskStateWrite::parse(&value)
                    .map_err(|e| anyhow!("write_field(task_state): {e}"))?
                {
                    holon_api::TaskStateWrite::Clear => (Value::REMOVED, Value::REMOVED),
                    holon_api::TaskStateWrite::Set(state) => (
                        Value::String(state.keyword),
                        Value::String(state.category.as_str().to_string()),
                    ),
                };
                let mut props = std::collections::HashMap::new();
                props.insert("task_state".to_string(), keyword);
                props.insert("task_state_category".to_string(), category);
                backend
                    .update_block_properties(&id, &props)
                    .await
                    .map_err(|e| anyhow!("update_block_properties(task_state) for {id}: {e:#}"))?;
                Ok(true)
            }
            "marks" => {
                // Phase 3.2: marks go through the Peritext write path
                // (`update_block_marked`). The marks live on the LoroText
                // container; we re-assert the current text alongside the new
                // mark set so the existing helper's "wholesale replace" stays
                // tight. `Value::Null` clears all marks.
                let marks: Vec<holon_api::MarkSpan> = match &value {
                    Value::Null => Vec::new(),
                    Value::String(s) => holon_api::marks_from_json(s)
                        .map_err(|e| anyhow!("write_field(marks): marks JSON parse error: {e}"))?,
                    other => {
                        return Err(anyhow!(
                            "write_field(marks): expected String (JSON) or Null, got {other:?}"
                        ));
                    }
                };
                let current = backend
                    .get_block(&id)
                    .await
                    .map_err(|e| anyhow!("write_field(marks): get_block({id}): {e:#}"))?;
                backend
                    .update_block_marked(&id, &current.content, &marks)
                    .await
                    .map_err(|e| anyhow!("update_block_marked({id}): {e:#}"))?;
                Ok(true)
            }
            // Other scalars (collapsed, widget_only, block_type, properties,
            // created_at, updated_at, …) resolve a `LoroMetaCellBacking` cell
            // and write through it (invariant 12). The cell's `apply_replace`
            // still lands via `update_block_fields` — touching only this key
            // (per-key LWW, H3) and bumping `updated_at` — so the projection is
            // unchanged; the difference is the write now shares the exact
            // backing a live reader observes, instead of a parallel dispatch.
            _ => {
                let cell = (self as &dyn EntityCellRegistry).live_field::<Value>(uri, field)?;
                cell.set(value).await?;
                Ok(true)
            }
        }
    }
}

impl BlockCellRegistry {
    /// What the Loro tree knows about `id` — the distinction a differential
    /// oracle needs to name the cause of a SQL/Loro disagreement.
    ///
    /// `Tombstoned` and `Never` look identical to every "is it live" query,
    /// yet they mean opposite things: a tombstone with a surviving
    /// `block_raw` row is a withheld or lost DELETE (an index fault), while
    /// `Never` is the declared unseeded-vault class where SQL owns the row
    /// (`live_children`'s warn above, and its twin in
    /// `FileSyncController::on_file_changed`).
    pub async fn loro_node_state(&self, id: &EntityUri) -> Result<LoroNodeState> {
        if self.backend.is_live_anywhere(id.as_str()).await {
            return Ok(LoroNodeState::Live);
        }
        if self.backend.has_tombstoned_node(id)? {
            return Ok(LoroNodeState::Tombstoned);
        }
        Ok(LoroNodeState::Never)
    }

    /// Read a block's authoritative Loro fractional index — the value the
    /// outbound snapshot projection writes to SQL `sort_key`. Returns `None` in
    /// SqlOnly mode, where SQL itself owns `sort_key`. A read accessor for
    /// diagnostics / order-verification (e.g. comparing the live fi against the
    /// projected `block_raw.sort_key`); the projection itself writes every
    /// sibling's key each pass, so no separate writeback pass is needed.
    pub async fn live_sort_key(&self, id: &str) -> Result<Option<String>> {
        let backend = self.backend.clone();
        backend
            .block_sort_key(id)
            .await
            .map_err(|e| anyhow!("live_sort_key({id}): {e:#}"))
    }
}

/// What the Loro tree knows about a block id. See
/// [`BlockCellRegistry::loro_node_state`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoroNodeState {
    /// A live node: the authority holds the block.
    Live,
    /// A node the tree once had and DELETED. A surviving `block_raw` row is
    /// then a withheld or lost delete, not an ownership class.
    Tombstoned,
    /// No node, live or dead, has ever carried this id in this tree.
    Never,
}

#[cfg(test)]
mod tests {
    use holon_api::Tags;
    use holon_core::cell::Cell;
    use holon_core::cell_registry::EntityCellRegistryExt;

    use super::*;
    use crate::loro_backend::STABLE_ID;

    fn make_loro_doc_with_block(block_id: &str) -> Arc<LoroDoc> {
        let doc = Arc::new(LoroDoc::new());
        doc.set_peer_id(1).unwrap();
        let tree = doc.get_tree(TREE_NAME);
        tree.enable_fractional_index(0);
        let node = tree.create(None).unwrap();
        let meta = tree.get_meta(node).unwrap();
        meta.insert(STABLE_ID, block_id.to_string()).unwrap();
        meta.ensure_mergeable_text(CONTENT_RAW).unwrap();
        doc.commit();
        doc
    }

    #[test]
    fn loro_mode_resolves_content_cell() -> Result<()> {
        let doc = make_loro_doc_with_block("abc");
        let registry: Box<dyn EntityCellRegistry> = Box::new(BlockCellRegistry::with_loro_doc(
            doc,
            Arc::new(holon_core::NoReadOnlyDocuments),
            std::sync::Arc::new(holon_api::SystemClock),
        ));
        let uri = EntityUri::block("abc");
        let cell: Cell<String> = registry.as_ref().live_field::<String>(&uri, "content")?;
        assert_eq!(cell.current(), "");
        Ok(())
    }

    #[test]
    fn loro_mode_resolves_scalar_widget_only_cell() -> Result<()> {
        let doc = make_loro_doc_with_block("abc");
        let registry: Box<dyn EntityCellRegistry> = Box::new(BlockCellRegistry::with_loro_doc(
            doc,
            Arc::new(holon_core::NoReadOnlyDocuments),
            std::sync::Arc::new(holon_api::SystemClock),
        ));
        let uri = EntityUri::block("abc");
        let cell: Cell<bool> = registry.as_ref().live_field::<bool>(&uri, "widget_only")?;
        assert!(!cell.current(), "absent property decodes to false");
        Ok(())
    }

    #[tokio::test]
    async fn write_field_widget_only_round_trips_through_cell() -> Result<()> {
        let doc = make_loro_doc_with_block("abc");
        let registry = BlockCellRegistry::with_loro_doc(
            doc,
            Arc::new(holon_core::NoReadOnlyDocuments),
            std::sync::Arc::new(holon_api::SystemClock),
        );
        let uri = EntityUri::block("abc");
        let routed = registry
            .write_field(&uri, "widget_only", Value::Boolean(true))
            .await?;
        assert!(routed, "scalar write must route through the Loro cell");
        let cell: Cell<bool> =
            (&registry as &dyn EntityCellRegistry).live_field::<bool>(&uri, "widget_only")?;
        assert!(cell.current(), "the write is visible through the cell");
        Ok(())
    }

    #[test]
    fn loro_mode_unsupported_scalar_type_errs() {
        let doc = make_loro_doc_with_block("abc");
        let registry: Box<dyn EntityCellRegistry> = Box::new(BlockCellRegistry::with_loro_doc(
            doc,
            Arc::new(holon_core::NoReadOnlyDocuments),
            std::sync::Arc::new(holon_api::SystemClock),
        ));
        let uri = EntityUri::block("abc");
        let res = registry.as_ref().live_field::<f64>(&uri, "widget_only");
        let err = res
            .err()
            .expect("expected an error for an unsupported scalar type");
        let msg = format!("{:#}", err);
        assert!(
            msg.contains("no cell for the requested type"),
            "msg = {msg}"
        );
    }

    /// The Loro arm of a position-0 split of a PARENTLESS block: `split_block`
    /// anchors the minted empty block on the origin's predecessor, and a
    /// parentless origin has none, so `create_block_via_cells` creates it and
    /// then asserts the first slot with `write_position(new, no_parent, None)`.
    /// Tree roots must accept that — a refusal there is a fail-loud abort of an
    /// ordinary Enter-at-start, and the minted block landing anywhere but first
    /// puts the empty block BELOW the text it was inserted above.
    #[test]
    fn first_slot_position_among_roots_is_expressible_for_a_parentless_split() -> Result<()> {
        let doc = make_loro_doc_with_block("root-a");
        let registry = BlockCellRegistry::with_loro_doc(
            doc.clone(),
            Arc::new(holon_core::NoReadOnlyDocuments),
            std::sync::Arc::new(holon_api::SystemClock),
        );
        let rt = tokio::runtime::Runtime::new()?;
        let no_parent = EntityUri::no_parent();
        let minted = EntityUri::block("minted-empty");

        let wrote = rt.block_on(registry.create_entity(
            &no_parent,
            None,
            &minted,
            holon_api::BlockContent::text(""),
            &std::collections::HashMap::new(),
            &holon_api::BlockEdges::default(),
        ))?;
        assert!(wrote, "a root create must take the Loro route");

        let placed = rt.block_on(registry.write_position(&minted, no_parent.as_str(), None))?;
        assert!(
            placed,
            "the first slot among roots must be expressible — `create_block_via_cells` treats a \
             refusal as a hard error"
        );

        use crate::loro_backend::LoroMapExt;
        let tree = doc.get_tree(TREE_NAME);
        let roots: Vec<String> = tree
            .roots()
            .into_iter()
            .map(|node| {
                tree.get_meta(node)
                    .expect("root node has meta")
                    .get_typed(STABLE_ID, |v| v.as_string().map(|s| s.to_string()))
                    .expect("root node carries a stable id")
            })
            .collect();
        assert_eq!(roots.len(), 2, "one root per block: {roots:?}");
        assert!(
            roots[0].ends_with("minted-empty"),
            "the minted block must sit FIRST among the roots, above the text it split off: \
             {roots:?}"
        );
        assert!(roots[1].ends_with("root-a"), "{roots:?}");
        Ok(())
    }

    /// D69.a: every write on a block the tree does not hold is refused by
    /// name and leaves the tree as it was. Only the SQL projection could take
    /// such a write, and it is not the authority.
    #[tokio::test]
    async fn writes_on_a_block_the_tree_does_not_hold_are_refused_by_name() -> Result<()> {
        let doc = make_loro_doc_with_block("parent");
        let registry = BlockCellRegistry::with_loro_doc(
            doc.clone(),
            Arc::new(holon_core::NoReadOnlyDocuments),
            std::sync::Arc::new(holon_api::SystemClock),
        );
        let unheld = EntityUri::block("unheld");
        let frontier = doc.oplog_frontiers();
        let refused = |what: &str, result: Result<()>| {
            let err = result.expect_err(&format!("{what} must be refused"));
            assert_eq!(
                err.downcast_ref::<holon_core::BlockNotInWriteAuthority>(),
                Some(&holon_core::BlockNotInWriteAuthority::new(
                    unheld.clone(),
                    holon_core::ProjectionRead::NotRead
                )),
                "{what} must be refused by name, got: {err:#}"
            );
        };
        refused(
            "write_position",
            registry
                .write_position(&unheld, "block:parent", None)
                .await
                .map(|_| ()),
        );
        refused(
            "create_entity after an unheld anchor",
            registry
                .create_entity(
                    &EntityUri::block("parent"),
                    Some(&unheld),
                    &EntityUri::block("new-block"),
                    holon_api::BlockContent::text("x"),
                    &std::collections::HashMap::new(),
                    &holon_api::BlockEdges::default(),
                )
                .await
                .map(|_| ()),
        );
        for (field, value) in [
            ("content", Value::String("x".into())),
            ("content_type", Value::String("text".into())),
            ("collapsed", Value::Boolean(true)),
        ] {
            refused(
                &format!("write_field({field})"),
                registry
                    .write_field(&unheld, field, value)
                    .await
                    .map(|_| ()),
            );
        }
        refused(
            "delete_entity",
            registry.delete_entity(&unheld).await.map(|_| ()),
        );
        refused(
            "delete_exiting_shares",
            registry.delete_exiting_shares(&unheld).await.map(|_| ()),
        );
        assert_eq!(
            doc.oplog_frontiers(),
            frontier,
            "a refused write commits no op"
        );
        assert_eq!(doc.get_tree(TREE_NAME).get_nodes(false).len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_malformed_edge_target_is_refused_by_name() -> Result<()> {
        let doc = make_loro_doc_with_block("held");
        let registry = BlockCellRegistry::with_loro_doc(
            doc.clone(),
            Arc::new(holon_core::NoReadOnlyDocuments),
            std::sync::Arc::new(holon_api::SystemClock),
        );
        let frontier = doc.oplog_frontiers();
        for field in ["requires", "advice_suppressed", "contributes_to"] {
            for target in ["a b", ""] {
                let err = registry
                    .write_field(
                        &EntityUri::block("held"),
                        field,
                        Value::Array(vec![Value::String(target.into())]),
                    )
                    .await
                    .expect_err("a malformed edge target must be refused");
                assert!(
                    err.to_string().contains(&format!("edge field '{field}'"))
                        && err.to_string().contains(&format!("{target:?}")),
                    "write_field({field}, [{target:?}]): {err:#}"
                );
            }
        }
        assert_eq!(
            doc.oplog_frontiers(),
            frontier,
            "a refused write commits no op"
        );
        Ok(())
    }

    /// Refuses every write under `block:recipe`.
    struct RecipeTier;

    #[async_trait::async_trait]
    impl WriteTierAuthority for RecipeTier {
        fn any_read_only_documents(&self) -> bool {
            true
        }
        fn refusal_for(
            &self,
            block_id: &str,
        ) -> holon_core::Result<Option<holon_core::EditRefused>> {
            Ok(
                (block_id == "block:recipe").then(|| holon_core::EditRefused::ReadOnlyFormat {
                    format: "cooklang".into(),
                    path: std::path::PathBuf::from("/vault/Pancakes.cook"),
                }),
            )
        }
        async fn adopt_sync_import(&self, _: &str, _: &str) -> holon_core::Result<bool> {
            unreachable!("a create never imports")
        }
        fn disclose(&self, _: &holon_core::EditRefused) {}
    }

    #[tokio::test]
    async fn create_entity_sync_under_a_read_only_parent_is_refused_typed() {
        let doc = make_loro_doc_with_block("recipe");
        let registry = BlockCellRegistry::with_loro_doc(
            doc.clone(),
            Arc::new(RecipeTier),
            std::sync::Arc::new(holon_api::SystemClock),
        );
        let err = registry
            .create_entity_sync(
                &EntityUri::block("recipe"),
                None,
                &EntityUri::block("newborn"),
                holon_api::BlockContent::text(""),
                &std::collections::HashMap::new(),
                &holon_api::BlockEdges::default(),
            )
            .expect_err("a create under a read-only-format parent must be refused");
        assert!(
            matches!(
                err.downcast_ref::<holon_core::EditRefused>(),
                Some(holon_core::EditRefused::ReadOnlyFormat { .. })
            ),
            "the refusal must reach the caller as a typed EditRefused, got: {err:#}"
        );
        assert_eq!(
            doc.get_tree(TREE_NAME).get_nodes(false).len(),
            1,
            "a refused create minted a tree node"
        );
    }

    #[tokio::test]
    async fn create_entity_under_a_read_only_parent_is_refused_typed() {
        let doc = make_loro_doc_with_block("recipe");
        let registry = BlockCellRegistry::with_loro_doc(
            doc.clone(),
            Arc::new(RecipeTier),
            std::sync::Arc::new(holon_api::SystemClock),
        );
        let err = registry
            .create_entity(
                &EntityUri::block("recipe"),
                None,
                &EntityUri::block("newborn"),
                holon_api::BlockContent::text(""),
                &std::collections::HashMap::new(),
                &holon_api::BlockEdges::default(),
            )
            .await
            .expect_err("a create under a read-only-format parent must be refused");
        assert!(
            matches!(
                err.downcast_ref::<holon_core::EditRefused>(),
                Some(holon_core::EditRefused::ReadOnlyFormat { .. })
            ),
            "the refusal must reach the caller as a typed EditRefused, got: {err:#}"
        );
        assert_eq!(
            doc.get_tree(TREE_NAME).get_nodes(false).len(),
            1,
            "a refused create minted a tree node"
        );
    }

    #[test]
    fn loro_mode_block_not_in_tree_errs() {
        let doc = make_loro_doc_with_block("present");
        let registry: Box<dyn EntityCellRegistry> = Box::new(BlockCellRegistry::with_loro_doc(
            doc,
            Arc::new(holon_core::NoReadOnlyDocuments),
            std::sync::Arc::new(holon_api::SystemClock),
        ));
        let uri = EntityUri::block("missing");
        let res = registry.as_ref().live_field::<String>(&uri, "content");
        let err = res.err().expect("expected an error for missing block");
        let msg = format!("{:#}", err);
        assert!(msg.contains("not found in Loro tree"), "msg = {msg}");
    }

    /// Task #65 (boot re-seed churn): re-running `create_entity` for a block
    /// that already exists with byte-identical edge fields must emit NO
    /// Loro op. The existing-node reconcile guards each `set_block_*`
    /// behind a compare against the tree's current value; an unconditional
    /// re-assert would commit an op (`set_block_tags` always `meta.insert`
    /// + `doc.commit()`) that projects to a junction DELETE+INSERT — the
    /// gratuitous boot/org-rescan churn, and the delta that doubles a
    /// persisted matview tag on restart. Observed at the Loro
    /// authority (deterministic) via the oplog frontier watermark.
    #[tokio::test]
    async fn create_entity_is_idempotent_for_unchanged_edge_fields() -> Result<()> {
        use std::collections::HashMap;

        let doc = make_loro_doc_with_block("parent");
        let registry = BlockCellRegistry::with_loro_doc(
            doc.clone(),
            Arc::new(holon_core::NoReadOnlyDocuments),
            std::sync::Arc::new(holon_api::SystemClock),
        );
        let parent = EntityUri::block("parent");
        let child = EntityUri::block("journals");
        let page_tags = Tags::from(vec!["Page".to_string()]);

        // First create: mints the node and sets the `Page` tag.
        let wrote = registry
            .create_entity(
                &parent,
                None,
                &child,
                holon_api::BlockContent::text("Journals"),
                &HashMap::new(),
                &holon_api::BlockEdges {
                    tags: page_tags.clone(),
                    ..Default::default()
                },
            )
            .await?;
        assert!(wrote, "loro-mode create must persist");

        // Re-seed with byte-identical edge fields → no new Loro op.
        let before = doc.oplog_frontiers();
        let wrote2 = registry
            .create_entity(
                &parent,
                None,
                &child,
                holon_api::BlockContent::text("Journals"),
                &HashMap::new(),
                &holon_api::BlockEdges {
                    tags: page_tags.clone(),
                    ..Default::default()
                },
            )
            .await?;
        assert!(wrote2, "existing-node reconcile still returns true");
        assert_eq!(
            before,
            doc.oplog_frontiers(),
            "re-seeding an unchanged block must emit NO Loro op (boot re-seed churn)"
        );

        // Control: a genuinely different tag set must still be written.
        let changed_tags = Tags::from(vec!["Page".to_string(), "Task".to_string()]);
        let after_noop = doc.oplog_frontiers();
        let wrote3 = registry
            .create_entity(
                &parent,
                None,
                &child,
                holon_api::BlockContent::text("Journals"),
                &HashMap::new(),
                &holon_api::BlockEdges {
                    tags: changed_tags.clone(),
                    ..Default::default()
                },
            )
            .await?;
        assert!(wrote3);
        assert_ne!(
            after_noop,
            doc.oplog_frontiers(),
            "a changed tag set must still be written through"
        );
        Ok(())
    }

    /// A batch whose blocks parent EACH OTHER (the org shape: a headline and
    /// its children ingested together) must land as ONE node per stable id,
    /// homed under the real parent.
    ///
    /// Resolving a parent that the same batch is about to create reports it
    /// absent — it does not exist yet — and the placeholder-root path then
    /// mints a SECOND node for that id. The keystone caught it as INGEST DATA
    /// LOSS (blocks parsed from disk missing from the projection), so the
    /// observable asserted here is the placeholder count and the child's home,
    /// not just "the call returned true".
    #[tokio::test]
    async fn create_entities_batch_homes_children_under_a_parent_from_the_same_batch() -> Result<()>
    {
        use std::collections::HashMap;

        let doc = make_loro_doc_with_block("root");
        let registry = BlockCellRegistry::with_loro_doc(
            doc.clone(),
            Arc::new(holon_core::NoReadOnlyDocuments),
            std::sync::Arc::new(holon_api::SystemClock),
        );
        let root = EntityUri::block("root");
        let parent = EntityUri::block("headline");
        let child = EntityUri::block("child");
        let request = |id: &EntityUri, parent_id: &EntityUri| BlockCreateRequest {
            parent_id: parent_id.clone(),
            id: id.clone(),
            content: holon_api::BlockContent::text(id.id()),
            properties: HashMap::new(),
            edges: holon_api::BlockEdges::default(),
        };

        let flags = registry
            .create_entities(&[request(&parent, &root), request(&child, &parent)])
            .await?;
        assert_eq!(flags, vec![true, true], "both creates must persist");

        // ONE tree node per stable id. A placeholder stood up for `headline`
        // and the batch's own create of `headline` are two live nodes carrying
        // the same STABLE_ID: reads resolve to one of them and the blocks under
        // the other vanish from the doc walk — the data loss the keystone saw.
        use crate::loro_backend::LoroMapExt;
        let tree = doc.get_tree(TREE_NAME);
        let mut nodes_per_id: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for node in tree.get_nodes(false) {
            if matches!(
                node.parent,
                loro::TreeParentId::Deleted | loro::TreeParentId::Unexist
            ) {
                continue;
            }
            if let Ok(meta) = tree.get_meta(node.id)
                && let Some(sid) =
                    meta.get_typed(STABLE_ID, |v| v.as_string().map(|s| s.to_string()))
            {
                *nodes_per_id.entry(sid).or_default() += 1;
            }
        }
        assert_eq!(
            nodes_per_id.get(parent.id()).copied(),
            Some(1),
            "one node per stable id; got {nodes_per_id:?}"
        );

        let backend = registry.backend.clone();
        let stored_parent = backend.get_block(parent.id()).await?;
        assert_eq!(
            stored_parent.content, "headline",
            "the parent node must carry its own content — a placeholder stood up for it is empty"
        );
        let stats = LoroDocument::from_existing(doc, "t").stable_id_index_stats()?;
        assert_eq!(
            stats.open_batch_scans, 0,
            "the batch resolved its own parent by a tree scan, not through the index"
        );
        Ok(())
    }

    /// Copy-on-write auto-update (F4 stale-seed remedy): `reseed_content`
    /// refreshes a virtual seed-layout block whose PERSISTED content drifted
    /// from the current bundled asset, is a genuine NO-OP (no Loro op) when the
    /// content already matches, and skips a block with no tree node. This is
    /// the engine behind `seed_default_layout`'s default-layout auto-update
    /// over a stale persisted Loro snapshot.
    #[tokio::test]
    async fn reseed_content_refreshes_drift_and_is_churn_free() -> Result<()> {
        use std::collections::HashMap;

        let doc = make_loro_doc_with_block("parent");
        let registry = BlockCellRegistry::with_loro_doc(
            doc.clone(),
            Arc::new(holon_core::NoReadOnlyDocuments),
            std::sync::Arc::new(holon_api::SystemClock),
        );
        let parent = EntityUri::block("parent");
        let child = EntityUri::block("root-layout");

        // First boot seeded the layout block with the THEN-current asset text.
        let wrote = registry
            .create_entity(
                &parent,
                None,
                &child,
                holon_api::BlockContent::text("OLD layout"),
                &HashMap::new(),
                &holon_api::BlockEdges::default(),
            )
            .await?;
        assert!(wrote, "loro-mode create must persist");
        let seeded = (&registry as &dyn EntityCellRegistry)
            .live_field::<String>(&child, "content")?
            .current();
        assert_eq!(seeded, "OLD layout", "create must write the seed content");

        // A NEWER shipped asset carries different content → reseed refreshes
        // it.
        let refreshed = registry
            .reseed_content(&[(child.clone(), "NEW layout".to_string())])
            .await?;
        assert_eq!(
            refreshed, 1,
            "drifted seed block must refresh from the asset"
        );
        let now = (&registry as &dyn EntityCellRegistry)
            .live_field::<String>(&child, "content")?
            .current();
        assert_eq!(now, "NEW layout", "content updated to the current asset");

        // Idempotent: re-seeding the SAME content emits NO Loro op (boot
        // churn).
        let before = doc.oplog_frontiers();
        let refreshed2 = registry
            .reseed_content(&[(child.clone(), "NEW layout".to_string())])
            .await?;
        assert_eq!(refreshed2, 0, "unchanged content must not be refreshed");
        assert_eq!(
            before,
            doc.oplog_frontiers(),
            "re-seeding unchanged content must emit NO Loro op (churn-free boot)"
        );

        // A block absent from the tree is skipped — the create pass owns it.
        let refreshed3 = registry
            .reseed_content(&[(EntityUri::block("not-seeded"), "x".to_string())])
            .await?;
        assert_eq!(refreshed3, 0, "untracked block must be skipped");
        Ok(())
    }

    #[test]
    fn on_entity_deleted_prunes_cache() -> Result<()> {
        let doc = make_loro_doc_with_block("zzz");
        let registry: Arc<dyn EntityCellRegistry> = Arc::new(BlockCellRegistry::with_loro_doc(
            doc,
            Arc::new(holon_core::NoReadOnlyDocuments),
            std::sync::Arc::new(holon_api::SystemClock),
        ));
        let uri = EntityUri::block("zzz");
        let _cell = registry.as_ref().live_field::<String>(&uri, "content")?;
        registry.on_entity_deleted(&uri);
        // The cache entry was pruned; a fresh lookup constructs again.
        // We can't directly observe construction without instrumentation,
        // but we can confirm the resolve still succeeds and returns a
        // working cell.
        let cell: Cell<String> = registry.as_ref().live_field::<String>(&uri, "content")?;
        assert_eq!(cell.current(), "");
        Ok(())
    }

    #[tokio::test]
    async fn ever_seen_separates_a_tombstone_from_a_never() -> Result<()> {
        let never_registry = BlockCellRegistry::with_loro_doc(
            make_loro_doc_with_block("seeded"),
            Arc::new(holon_core::NoReadOnlyDocuments),
            std::sync::Arc::new(holon_api::SystemClock),
        );
        assert_eq!(
            never_registry
                .entity_ever_seen(&EntityUri::block("unheard-of"))
                .await?,
            Seen::Never,
            "an id no node ever carried is Never"
        );
        assert_eq!(
            never_registry
                .entity_ever_seen(&EntityUri::block("seeded"))
                .await?,
            Seen::Live,
            "a created node is Live"
        );

        let doc = make_loro_doc_with_block("deleted");
        let registry = BlockCellRegistry::with_loro_doc(
            doc.clone(),
            Arc::new(holon_core::NoReadOnlyDocuments),
            std::sync::Arc::new(holon_api::SystemClock),
        );
        let tree_id = registry
            .backend
            .resolve_to_tree_id("deleted")
            .await
            .expect("precondition: the node exists, so the delete has something to tombstone");
        crate::multi_peer::delete_block(&doc, tree_id);

        match registry
            .entity_ever_seen(&EntityUri::block("deleted"))
            .await?
        {
            Seen::Deleted(version) => assert!(
                !version.as_str().is_empty(),
                "the tombstone is reported against a version, not a bare flag"
            ),
            other => panic!("a deleted id must report Deleted, got {other:?}"),
        }
        assert!(
            !registry
                .entity_ever_seen(&EntityUri::block("deleted"))
                .await?
                .admits_adoption(),
            "a tombstoned id is never an adoption candidate"
        );
        Ok(())
    }
}
