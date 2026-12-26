//! `EntityCellRegistry` — per-entity-type lookup of [`Cell<T>`] handles.
//!
//! Each entity type (block, todoist-task, jira-issue, …) wires its own
//! registry. The registry decides how to construct the backing for a
//! given `(EntityUri, field)` (Loro container, `set_field`, external API,
//! …) and caches the resulting cell with `Weak`-keyed eviction so
//! consumer-released cells fall out automatically.
//!
//! Phase 1 only ships [`crate::cell::Cell<String>`] for `block.content`.
//! The trait surface is generic so Phase 2 can add scalar/meta backings
//! without breaking the API.

use std::any::Any;
use std::any::TypeId;
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;

use anyhow::Result;
use anyhow::anyhow;
use async_trait::async_trait;
use holon_api::BlockContent;
use holon_api::EntityUri;
use holon_api::MarkedText;
use holon_api::Value;

use crate::block_ordering::BlockCreateRequest;
use crate::cell::Cell;
use crate::cell::CellBacking;
use crate::consolidator::Seen;
use crate::traits::FieldDelta;

/// An op that would remove a shared page, on either side of its share.
///
/// Removing such a page takes its share off this device, which is
/// irreversible, so only a delete may do it
/// ([`EntityCellRegistry::delete_exiting_shares`]). Any other op removing it
/// would leave the share behind an inverse that cannot bring the share back.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "{page} is a shared page, so {action} would take it off this device without its share. \
     Delete {page} instead: that leaves a share you received, keeping the owner's page, or \
     revokes a share you made."
)]
pub struct ShareExitRefused {
    pub page: EntityUri,
    pub action: RemovingAction,
}

/// A write on a block the write authority does not hold: the block was just
/// deleted, or the vault was never seeded into its authority.
///
/// One authority decides each write (D64.b) and takes every write (D69.a), so
/// the op is refused instead of deciding from, or writing to, the projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockNotInWriteAuthority {
    pub block: EntityUri,
    pub seen: ProjectionRead,
    /// The field the refused write targeted, when it targeted one.
    pub field: Option<String>,
}

impl BlockNotInWriteAuthority {
    pub fn new(block: EntityUri, seen: ProjectionRead) -> Self {
        Self {
            block,
            seen,
            field: None,
        }
    }

    pub fn on_field(mut self, field: &str) -> Self {
        self.field = Some(field.to_string());
        self
    }
}

impl fmt::Display for BlockNotInWriteAuthority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(field) = &self.field {
            write!(f, "The write of `{field}` on ")?;
        }
        write!(f, "{} {}", self.block, self.seen)
    }
}

impl std::error::Error for BlockNotInWriteAuthority {}

/// What the refuser of a [`BlockNotInWriteAuthority`] learned from the SQL
/// projection about the block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectionRead {
    /// The projection holds the block.
    Holds,
    /// The refuser read only the write authority.
    NotRead,
}

impl fmt::Display for ProjectionRead {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ProjectionRead::Holds => {
                "is in the SQL projection but not in the write authority, so no write may land \
                 on it. It was deleted, or this vault was never seeded (then re-create it from \
                 its org files)."
            }
            ProjectionRead::NotRead => {
                "is not in the write authority (unknown id, deleted, or this vault was never \
                 seeded), so no write may land on it."
            }
        })
    }
}

/// A registry error as a boxed error, keeping a [`BlockNotInWriteAuthority`]
/// refusal downcastable (anyhow's own conversion boxes its wrapper).
pub fn registry_error(e: anyhow::Error) -> Box<dyn std::error::Error + Send + Sync> {
    match e.downcast::<BlockNotInWriteAuthority>() {
        Ok(refusal) => refusal.into(),
        Err(e) => format!("{e:#}").into(),
    }
}

/// What [`EntityCellRegistry::delete_exiting_shares`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeDelete {
    /// No cell route holds the entity; the caller deletes it elsewhere.
    NotInTree,
    Deleted,
    /// Deleted, and each of these shares, at least one, went through its exit.
    DeletedExitingShares(Vec<ExitedShare>),
}

/// A share a delete took off this device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitedShare {
    /// What the user knows the share by.
    pub handle: EntityUri,
    pub shared_tree_id: String,
}

/// The history rows of a delete of `deleted` that exited `exited`: the
/// deleted block, and each share's `shared-tree-id` going to NULL.
pub fn share_exiting_delete_changes(deleted: &str, exited: &[ExitedShare]) -> Vec<FieldDelta> {
    let mut changes = vec![FieldDelta::new(
        deleted,
        "id",
        Value::String(deleted.to_string()),
        Value::Null,
    )];
    changes.extend(exited.iter().map(|share| {
        FieldDelta::history_only(
            share.handle.as_str(),
            holon_api::share_props::SHARED_TREE_ID_PROPERTY,
            Value::String(share.shared_tree_id.clone()),
            Value::Null,
        )
    }));
    changes
}

/// The second line of a step that joins two lines or parts one.
pub enum OtherLine<'a> {
    Put {
        line: &'a holon_api::Block,
        to: &'a holon_api::render_types::Placement,
    },
    /// The lines below it, all named, go behind the lines below the target.
    Remove {
        id: &'a EntityUri,
        below: &'a [EntityUri],
    },
}

/// The op a [`ShareExitRefused`] refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemovingAction {
    JoinIntoBlockAbove,
    DeleteKeepingChildren,
    MergeIntoAnotherBlock,
    UndoSplit,
}

impl std::fmt::Display for RemovingAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::JoinIntoBlockAbove => "joining it into the block above",
            Self::DeleteKeepingChildren => "deleting it while keeping its children",
            Self::MergeIntoAnotherBlock => "merging it into another block",
            Self::UndoSplit => "undoing the split that made it",
        })
    }
}

/// Turns a block's current text into its new text, or `None` to leave it. Runs
/// under the write lock of the text, so it must not touch the store.
pub type ContentMerge<'a> = dyn FnMut(&MarkedText) -> Result<Option<MarkedText>> + Send + 'a;

/// Registry surface used by chord ops, frontend handlers, and sync
/// providers. Implementations live per entity type
/// (e.g. `BlockCellRegistry`).
#[async_trait]
pub trait EntityCellRegistry: Send + Sync {
    /// Type-erased cell lookup. Returns the cached cell if alive, or
    /// constructs a fresh one if expired/missing. The returned
    /// `Arc<dyn Any + Send + Sync>` actually holds an [`Cell<T>`] for the
    /// requested `T`; callers should use the [`EntityCellRegistryExt`]
    /// extension method [`live_field`](EntityCellRegistryExt::live_field)
    /// rather than calling this directly.
    fn live_field_any(
        &self,
        uri: &EntityUri,
        field: &str,
        type_id: TypeId,
    ) -> Result<Arc<dyn Any + Send + Sync>>;

    /// The cell a USER types into, as opposed to the container handle the
    /// store's own write leg takes.
    ///
    /// Same backing, wrapped in whatever refusal the block's write tier earns
    /// (Model.md invariant 4): a keystroke ORIGINATES in the store, so it is
    /// judged, while the ingest and sync legs reach [`Self::live_field_any`]
    /// with an origin the dispatcher already judged. Defaults to the unjudged
    /// cell for registries with no tier to apply.
    fn editable_field_any(
        &self,
        uri: &EntityUri,
        field: &str,
        type_id: TypeId,
    ) -> Result<Arc<dyn Any + Send + Sync>> {
        self.live_field_any(uri, field, type_id)
    }

    /// Drop cached cells for `uri`. Called by chord ops on `delete` /
    /// `join_block`-deletes-id to prevent a same-id re-create from
    /// observing a stale cell wrapping an orphaned backing.
    fn on_entity_deleted(&self, uri: &EntityUri);

    /// Typed positional write: place `uri` under `parent_id`, immediately
    /// after `after_id` (or first when `None`). Replaces the legacy
    /// `set_field("sort_key", gen_key_between(...))` round-trip — callers
    /// pass a typed predecessor block id directly and the registry routes
    /// to the backend's positioned-move primitive.
    ///
    /// Returns `Ok(true)` when handled (the registry executed the move).
    /// Returns `Ok(false)` when this registry has no authority to move it in
    /// (SqlOnly mode) — the caller then orders the block in SQL. A registry
    /// over an authority refuses a block it does not hold with
    /// [`BlockNotInWriteAuthority`].
    ///
    /// Default impl returns `Ok(false)` so registries that don't model
    /// positional intent (most non-block entity types) opt out for free.
    async fn write_position(&self, _: &EntityUri, _: &str, _: Option<&str>) -> Result<bool> {
        Ok(false)
    }

    /// Create a new entity authoritatively through this registry's backing
    /// store (e.g. `LoroBackend::create_block`). The backend then emits an
    /// outbound `Loro`-origin SQL INSERT via the sync controller, so the
    /// inbound CDC gate sees `EventOrigin::Loro` and applies `EchoSuppress`
    /// instead of dropping the event as an unmigrated SQL-direct write.
    ///
    /// Returns `Ok(true)` when the create landed via the cell route;
    /// `Ok(false)` when this registry has no cell-routed create path
    /// (SqlOnly mode, synthetic test stores, non-block entity types).
    /// Callers fall back to `BlockOperations::create` on `Ok(false)`. An
    /// `after` anchor the authority does not hold is refused with
    /// [`BlockNotInWriteAuthority`].
    ///
    /// Default impl returns `Ok(false)` so registries that don't support
    /// authoritative creates opt out for free.
    async fn create_entity(
        &self,
        _: &EntityUri,
        _: Option<&EntityUri>,
        _: &EntityUri,
        _: BlockContent,
        _: &std::collections::HashMap<String, holon_api::Value>,
        _: &holon_api::BlockEdges,
    ) -> Result<bool> {
        Ok(false)
    }

    /// Create an entity WITHOUT yielding — the same authoritative create as
    /// [`create_entity`](Self::create_entity), on the caller's own thread.
    ///
    /// Exists because one caller genuinely cannot yield: a keystroke into a
    /// creation slot must have the node before it writes the character, and
    /// the two must not become separate tasks (the reordering D112 records).
    /// Creating a Loro node is synchronous work, so this is the honest shape
    /// rather than blocking on a future that never pends.
    ///
    /// `Ok(false)` means "not routed here" and the caller falls back exactly as
    /// for [`create_entity`](Self::create_entity) — including every case this
    /// narrow path declines to handle, such as a parent that is not yet in the
    /// tree. Default impl declines, so a registry opts in deliberately.
    ///
    /// A registry that writes directly is a writer under Model.md invariant 4:
    /// a parent the write tier refuses yields `Err` wrapping
    /// [`EditRefused`](crate::EditRefused), which a caller can tell apart from
    /// a defect with `downcast_ref`.
    fn create_entity_sync(
        &self,
        _: &EntityUri,
        _: Option<&EntityUri>,
        _: &EntityUri,
        _: BlockContent,
        _: &std::collections::HashMap<String, holon_api::Value>,
        _: &holon_api::BlockEdges,
    ) -> Result<bool> {
        Ok(false)
    }

    /// Write the text and marks of `target` and make or remove `other`, all in
    /// one commit. `Ok(false)` when this registry holds no write authority.
    async fn rewrite_lines(
        &self,
        _: &EntityUri,
        _: &str,
        _: &[holon_api::MarkSpan],
        _: &OtherLine<'_>,
    ) -> Result<bool> {
        Ok(false)
    }

    /// Delete an entity authoritatively through this registry's backing
    /// store (e.g. `LoroBackend::delete_block`); the outbound projector then
    /// emits the SQL DELETE tagged `EventOrigin::Loro`. Mirrors
    /// [`create_entity`](Self::create_entity): deleting only from SQL leaves
    /// the still-present Loro node alive (observed: `join_block` merged the
    /// content via cells but the SQL-direct delete left the joined-away
    /// block in the Loro tree).
    ///
    /// Returns `Ok(true)` when the delete landed via the cell route;
    /// `Ok(false)` when this registry has no cell-routed delete path
    /// (SqlOnly mode, synthetic test stores). Callers fall back to the
    /// SQL delete on `Ok(false)`. A registry over an authority refuses a
    /// block it does not hold with [`BlockNotInWriteAuthority`].
    async fn delete_entity(&self, _: &EntityUri) -> Result<bool> {
        Ok(false)
    }

    /// Whether `uri` is the root of a page share on this device, of either
    /// side. Only [`Self::delete_exiting_shares`] removes such a page;
    /// [`Self::delete_entity`] refuses it.
    async fn is_share_root(&self, _: &EntityUri) -> Result<bool> {
        Ok(false)
    }

    /// [`Self::delete_entity`], taking every share whose mount the delete
    /// removes off this device first: a share received is left (the owner's
    /// data stays), a share made here is revoked (its recipients lose it).
    /// Exiting a share is irreversible.
    async fn delete_exiting_shares(&self, uri: &EntityUri) -> Result<TreeDelete> {
        Ok(if self.delete_entity(uri).await? {
            TreeDelete::Deleted
        } else {
            TreeDelete::NotInTree
        })
    }

    /// Batch twin of [`create_entity`](Self::create_entity): one warm + one
    /// commit for a whole chunk instead of a create per block.
    ///
    /// Returns one `handled` flag per request, positionally. The default
    /// reports "handled none", so the caller falls back to its per-block path
    /// for every request — the same contract as `create_entity`.
    async fn create_entities(&self, requests: &[BlockCreateRequest]) -> Result<Vec<bool>> {
        Ok(vec![false; requests.len()])
    }

    /// What the authoritative tree's history says about this entity.
    /// [`Seen::NoHistory`] means this registry holds no tree to answer from
    /// and the caller must decide from SQL — it is NOT "no".
    async fn entity_ever_seen(&self, _: &EntityUri) -> Result<Seen> {
        Ok(Seen::NoHistory)
    }

    /// The authoritative children of `parent_id`, in order. `None` means this
    /// registry holds no tree to answer from — distinct from `Some(vec![])`,
    /// which asserts the parent really has no children.
    async fn live_children(&self, _: &str) -> Result<Option<Vec<String>>> {
        Ok(None)
    }

    /// Does this registry sit on a CRDT authority? Callers use it only to
    /// decide whether a fall-through to SQL is the normal path (`false`) or a
    /// disclosed degraded one (`true`).
    fn has_loro_backing(&self) -> bool {
        false
    }

    /// Copy-on-write seed refresh against the authority. Returns how many
    /// blocks were rewritten.
    ///
    /// Default `Ok(0)` — "no separate authority to reconcile", the same
    /// contract the outer
    /// [`crate::block_ordering::BlockOrdering::reseed_content`]
    /// seam already documents and defaults to. A registry with no authority has
    /// genuinely nothing to reconcile: the SQL rows the caller would reseed
    /// FROM are already the only copy.
    async fn reseed_content(&self, _: &[(EntityUri, String)]) -> Result<usize> {
        Ok(0)
    }

    /// Replace the text and marks of `uri` by what `merge` makes of the current
    /// ones, with no write of the block between the read and the write. Only an
    /// authority that holds live text can do this.
    async fn merge_content(&self, uri: &EntityUri, _: &mut ContentMerge<'_>) -> Result<()> {
        Err(anyhow!(
            "{uri}: this cell registry holds no live text to merge into"
        ))
    }

    /// Write one field through the authority. `Ok(true)` when the write landed
    /// here; `Ok(false)` when this registry does not own the `(uri, field)`
    /// pair and the caller should run its SQL `set_field` path. On `Err` the
    /// error is loud and the SQL path is NOT tried.
    async fn write_field(&self, _: &EntityUri, _: &str, _: Value) -> Result<bool> {
        Ok(false)
    }
}

/// Extension trait providing the typed `live_field<T>` surface on top of
/// [`EntityCellRegistry`]. Adds an `EntityCellRegistry`-shaped lookup with
/// compile-time `T` and a runtime type check via the `TypeId` round-trip.
pub trait EntityCellRegistryExt {
    fn live_field<T: 'static + Send + Sync + Clone>(
        &self,
        uri: &EntityUri,
        field: &str,
    ) -> Result<Cell<T>>;

    /// Typed [`EntityCellRegistry::editable_field_any`].
    fn editable_field<T: 'static + Send + Sync + Clone>(
        &self,
        uri: &EntityUri,
        field: &str,
    ) -> Result<Cell<T>>;
}

impl EntityCellRegistryExt for dyn EntityCellRegistry + '_ {
    fn live_field<T: 'static + Send + Sync + Clone>(
        &self,
        uri: &EntityUri,
        field: &str,
    ) -> Result<Cell<T>> {
        let any_arc = self.live_field_any(uri, field, TypeId::of::<T>())?;
        downcast_cell::<T>(any_arc, uri, field)
    }

    fn editable_field<T: 'static + Send + Sync + Clone>(
        &self,
        uri: &EntityUri,
        field: &str,
    ) -> Result<Cell<T>> {
        let any_arc = self.editable_field_any(uri, field, TypeId::of::<T>())?;
        downcast_cell::<T>(any_arc, uri, field)
    }
}

fn downcast_cell<T: 'static + Send + Sync + Clone>(
    any_arc: Arc<dyn Any + Send + Sync>,
    uri: &EntityUri,
    field: &str,
) -> Result<Cell<T>> {
    {
        // The registry stored an `Arc<Cell<T>>` for the requested `T`;
        // downcast to recover. If the registry returned a different
        // concrete type for this (uri, field, TypeId), that's a
        // registry-implementation bug and we surface it loudly.
        any_arc
            .downcast::<Cell<T>>()
            .map(|arc_cell| (*arc_cell).clone())
            .map_err(|_| {
                anyhow!(
                    "EntityCellRegistry returned a cell of an unexpected type for ({uri}, \
                     {field}). Expected Cell<{}>; this is a registry-impl bug.",
                    std::any::type_name::<T>()
                )
            })
    }
}

// ── Generic Weak-keyed cache helper ─────────────────────────────────────

/// Slot stored in the cache. Holds a `Weak<dyn CellBacking<T>>` for some
/// concrete `T`; we keep `T` opaque via `Box<dyn AnyCellSlot>` so the cache
/// is heterogeneous over `T`.
trait AnyCellSlot: Send + Sync {
    fn is_alive(&self) -> bool;
    fn upgrade_as_any(&self) -> Option<Arc<dyn Any + Send + Sync>>;
}

struct CellSlot<T: 'static + Send + Sync + Clone> {
    backing: Weak<dyn CellBacking<T>>,
}

impl<T: 'static + Send + Sync + Clone> AnyCellSlot for CellSlot<T> {
    fn is_alive(&self) -> bool {
        self.backing.strong_count() > 0
    }

    fn upgrade_as_any(&self) -> Option<Arc<dyn Any + Send + Sync>> {
        let backing = self.backing.upgrade()?;
        let cell = Cell::from_backing(backing);
        Some(Arc::new(cell) as Arc<dyn Any + Send + Sync>)
    }
}

/// Reusable Weak-keyed cell cache. Registries embed one of these and
/// supply a per-`(field, T)` constructor; the cache handles upgrade,
/// eviction, and same-id pruning.
type CellCacheKey = (EntityUri, String, TypeId);
type CellCacheMap = HashMap<CellCacheKey, Box<dyn AnyCellSlot>>;

pub struct CellCache {
    inner: Mutex<CellCacheMap>,
}

impl Default for CellCache {
    fn default() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }
}

impl CellCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Look up an existing live cell for `(uri, field, T)`, or construct
    /// one via `make_backing` and cache its `Weak` reference. The returned
    /// `Arc<dyn Any>` wraps a `Cell<T>` (so
    /// [`EntityCellRegistryExt::live_field`] can downcast).
    pub fn get_or_construct<T, F>(
        &self,
        uri: &EntityUri,
        field: &str,
        make_backing: F,
    ) -> Result<Arc<dyn Any + Send + Sync>>
    where
        T: 'static + Send + Sync + Clone,
        F: FnOnce() -> Result<Arc<dyn CellBacking<T>>>,
    {
        let key = (uri.clone(), field.to_string(), TypeId::of::<T>());
        {
            let map = self.inner.lock().unwrap();
            if let Some(slot) = map.get(&key) {
                if let Some(arc_any) = slot.upgrade_as_any() {
                    return Ok(arc_any);
                }
            }
        }
        // Either no entry, or its Weak expired. Construct fresh.
        let backing = make_backing()?;
        let weak = Arc::downgrade(&backing);
        let cell = Cell::from_backing(backing);
        let arc_any: Arc<dyn Any + Send + Sync> = Arc::new(cell);
        let slot: Box<dyn AnyCellSlot> = Box::new(CellSlot::<T> { backing: weak });
        let mut map = self.inner.lock().unwrap();
        map.insert(key, slot);
        Ok(arc_any)
    }

    /// Drop every cached entry for `uri`. Called by registries from their
    /// `on_entity_deleted` impl. Returns the number of entries pruned.
    pub fn evict_uri(&self, uri: &EntityUri) -> usize {
        let mut map = self.inner.lock().unwrap();
        let before = map.len();
        map.retain(|(k_uri, _, _), _| k_uri != uri);
        before - map.len()
    }

    /// Drop every cached entry whose backing has been released by all
    /// consumers. Useful for periodic maintenance; not required for
    /// correctness (lookups already check `is_alive`).
    pub fn evict_dead(&self) -> usize {
        let mut map = self.inner.lock().unwrap();
        let before = map.len();
        map.retain(|_, slot| slot.is_alive());
        before - map.len()
    }
}

#[cfg(test)]
mod tests {
    use futures::future::BoxFuture;
    use futures::stream::BoxStream;

    use super::*;
    use crate::cell::LwwTextCellBacking;

    fn dummy_text_backing() -> Arc<dyn CellBacking<String>> {
        Arc::new(LwwTextCellBacking::new(
            Arc::new(String::new),
            Arc::new(|_| -> BoxFuture<'static, Result<()>> { Box::pin(async { Ok(()) }) }),
            Arc::new(|| -> BoxStream<'static, String> { Box::pin(futures::stream::empty()) }),
        ))
    }

    #[test]
    fn cache_returns_same_cell_when_alive() {
        let cache = CellCache::new();
        let uri = EntityUri::block("a");
        let arc1 = cache
            .get_or_construct::<String, _>(&uri, "content", || Ok(dummy_text_backing()))
            .unwrap();
        let arc2 = cache
            .get_or_construct::<String, _>(&uri, "content", || {
                panic!("constructor should not be called when cache is warm")
            })
            .unwrap();
        // Both Arcs point to a Cell<String>; downcast and verify they're
        // the same backing (same Arc::ptr_eq via the inner Arc).
        let cell1 = arc1.downcast::<Cell<String>>().unwrap();
        let cell2 = arc2.downcast::<Cell<String>>().unwrap();
        assert!(Arc::ptr_eq(cell1.inner_arc(), cell2.inner_arc()));
    }

    #[test]
    fn cache_constructs_fresh_when_weak_expired() {
        let cache = CellCache::new();
        let uri = EntityUri::block("b");
        // First insert and immediately drop the cell
        let _ = cache
            .get_or_construct::<String, _>(&uri, "content", || Ok(dummy_text_backing()))
            .unwrap();
        // The Arc<Cell<String>> from above was dropped at the end of the
        // statement (no binding kept it alive), so the inner backing's
        // strong count is 0 now; the slot's Weak should fail upgrade.
        let mut constructed_again = false;
        let _arc = cache
            .get_or_construct::<String, _>(&uri, "content", || {
                constructed_again = true;
                Ok(dummy_text_backing())
            })
            .unwrap();
        assert!(constructed_again);
    }

    #[test]
    fn evict_uri_drops_entries_for_that_uri() {
        let cache = CellCache::new();
        let uri_a = EntityUri::block("c");
        let uri_b = EntityUri::block("d");
        let _kept_a = cache
            .get_or_construct::<String, _>(&uri_a, "content", || Ok(dummy_text_backing()))
            .unwrap();
        let _kept_b = cache
            .get_or_construct::<String, _>(&uri_b, "content", || Ok(dummy_text_backing()))
            .unwrap();
        let pruned = cache.evict_uri(&uri_a);
        assert_eq!(pruned, 1);
        // After eviction, looking up uri_a triggers a fresh construct;
        // uri_b's existing entry is still cached.
        let mut a_constructed = false;
        let _ = cache
            .get_or_construct::<String, _>(&uri_a, "content", || {
                a_constructed = true;
                Ok(dummy_text_backing())
            })
            .unwrap();
        assert!(a_constructed);
        let mut b_constructed = false;
        let _ = cache
            .get_or_construct::<String, _>(&uri_b, "content", || {
                b_constructed = true;
                Ok(dummy_text_backing())
            })
            .unwrap();
        assert!(!b_constructed);
    }

    #[test]
    fn evict_dead_removes_only_dead_slots() {
        let cache = CellCache::new();
        let live_uri = EntityUri::block("live");
        let dead_uri = EntityUri::block("dead");
        let kept = cache
            .get_or_construct::<String, _>(&live_uri, "content", || Ok(dummy_text_backing()))
            .unwrap();
        // Construct and immediately drop: this slot's backing dies.
        let _ = cache
            .get_or_construct::<String, _>(&dead_uri, "content", || Ok(dummy_text_backing()))
            .unwrap();

        assert_eq!(cache.evict_dead(), 1, "exactly the dead slot is pruned");
        assert_eq!(cache.evict_dead(), 0, "second pass has nothing to prune");

        // The live slot survives eviction: a warm lookup must not construct.
        let again = cache
            .get_or_construct::<String, _>(&live_uri, "content", || {
                panic!("live slot must survive evict_dead")
            })
            .unwrap();
        let cell_kept = kept.downcast::<Cell<String>>().unwrap();
        let cell_again = again.downcast::<Cell<String>>().unwrap();
        assert!(Arc::ptr_eq(cell_kept.inner_arc(), cell_again.inner_arc()));
    }

    /// Registry that implements only the required surface, to pin the
    /// default `Ok(false)` ("not handled — caller must use its SQL path")
    /// contracts of the optional write seams.
    struct MinimalRegistry;

    #[async_trait::async_trait]
    impl EntityCellRegistry for MinimalRegistry {
        fn live_field_any(
            &self,
            _uri: &EntityUri,
            _field: &str,
            _type_id: TypeId,
        ) -> Result<Arc<dyn Any + Send + Sync>> {
            unimplemented!("not exercised")
        }
        fn on_entity_deleted(&self, _uri: &EntityUri) {}
    }

    #[tokio::test]
    async fn optional_write_seams_default_to_not_handled() {
        let registry = MinimalRegistry;
        let uri = EntityUri::block("a");
        let parent = EntityUri::block("p");

        assert!(!registry.write_position(&uri, "p", None).await.unwrap());
        assert!(
            !registry
                .create_entity(
                    &parent,
                    None,
                    &uri,
                    holon_api::BlockContent::text("x"),
                    &std::collections::HashMap::new(),
                    &holon_api::BlockEdges::default(),
                )
                .await
                .unwrap()
        );
        assert!(!registry.delete_entity(&uri).await.unwrap());
    }
}
