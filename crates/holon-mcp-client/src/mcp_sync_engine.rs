use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use holon_api::Change;
use holon_api::ChangeOrigin;
use holon_api::DynamicEntity;
use holon_api::EntityUri;
use holon_api::StreamPosition;
use holon_api::Value;
use holon_core::EntityCache;
use holon_core::MatviewHook;
use holon_core::Result;
use holon_core::SyncTokenStore;
use holon_core::SyncableProvider;
use holon_turso::turso::DbHandle;
use tracing::Instrument;
use tracing::debug;
use tracing::info;
use tracing::info_span;
use tracing::warn;

use crate::entity_mirror::EntityMirror;
use crate::mcp_call_surface::McpCallSurface;
use crate::mcp_request::BudgetedPeer;
use crate::mcp_sidecar::McpSidecar;
use crate::mcp_sync_strategy::SyncStrategy;
use crate::mcp_sync_strategy::expand_uri_template;
use crate::mcp_sync_strategy::json_value_to_holon_value;
use crate::mcp_sync_strategy::match_uri_template;

/// Scheme-prefix a record id value. Single source of truth for id prefixing so
/// `record_to_entity` and `record_id` can never diverge (a divergence makes the
/// full-sync diff delete + recreate every row on every sync).
///
/// Public because the value it returns decides the SQL type a sidecar may
/// declare on its identity column, which
/// `crates/holon-mcp-client/tests/sidecar_id_column_is_text.rs` carries through
/// to a real cache table rather than restating.
pub fn prefixed_id(scheme: &str, value: &Value) -> Option<String> {
    match value {
        Value::String(raw) => Some(format!("{scheme}:{raw}")),
        Value::Integer(n) => Some(format!("{scheme}:{n}")),
        _ => None,
    }
}

/// Compare a freshly-fetched entity against a cached one.
///
/// Uses the fetched entity's fields as the canonical set — any field present in
/// `fetched` must exist and match in `cached`. Extra fields in `cached`
/// (e.g. `_change_origin`) are ignored.
fn fetched_matches_cached(fetched: &DynamicEntity, cached: &DynamicEntity) -> bool {
    for (k, v) in &fetched.fields {
        match cached.fields.get(k) {
            Some(cv) if cv == v => {}
            _ => return false,
        }
    }
    true
}

/// Convert a fetched JSON record into a `DynamicEntity`, prefixing the ID
/// column with the entity's URI scheme.
fn record_to_entity(
    entity_name: &str,
    id_col: &str,
    scheme: &str,
    obj: &serde_json::Map<String, serde_json::Value>,
) -> DynamicEntity {
    let mut entity = DynamicEntity::new(entity_name);
    for (key, json_val) in obj {
        let value = json_value_to_holon_value(json_val);
        if key == id_col {
            match prefixed_id(scheme, &value) {
                Some(prefixed) => entity.set(key.as_str(), Value::String(prefixed)),
                None => entity.set(key.as_str(), value),
            }
        } else {
            entity.set(key.as_str(), value);
        }
    }
    entity
}

/// Extract the prefixed ID from a fetched JSON record as an `EntityUri`.
fn record_id(
    id_col: &str,
    scheme: &str,
    obj: &serde_json::Map<String, serde_json::Value>,
) -> Option<EntityUri> {
    let val = obj.get(id_col)?;
    let raw = prefixed_id(scheme, &json_value_to_holon_value(val))?;
    // ALLOW(entity_uri_from_raw): remote MCP JSON record id at sync boundary
    Some(EntityUri::from_raw(&raw))
}

/// The cache did not land the batch the engine handed it.
///
/// `QueryableCache` writes every `Created` as `INSERT OR IGNORE`, and SQLite
/// skips — without erroring — any row violating a constraint, so a batch can
/// report success having written nothing. The engine therefore reads the ids
/// back and refuses, because the alternative is a mirror holding rows the
/// table never accepted and a later full-sync diff deleting rows the provider
/// still has.
#[derive(Debug)]
pub struct CacheDeclinedRows {
    pub entity: String,
    /// Rows the engine wrote that the table does not hold.
    pub missing_from_cache: Vec<String>,
    /// Rows the table holds that the engine never wrote — an external writer
    /// touched a table the sync engine owns.
    pub unexpected_in_cache: Vec<String>,
}

/// At most five ids, so a wholesale divergence does not produce an unreadable
/// error.
fn sample(ids: &[String]) -> String {
    let shown: Vec<&str> = ids.iter().take(5).map(String::as_str).collect();
    match ids.len().saturating_sub(shown.len()) {
        0 => shown.join(", "),
        rest => format!("{} (+{rest} more)", shown.join(", ")),
    }
}

impl std::fmt::Display for CacheDeclinedRows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "sync '{}': ", self.entity)?;
        if !self.missing_from_cache.is_empty() {
            write!(
                f,
                "the cache reported success but silently declined {} row(s) — {}; a NOT NULL, \
                 UNIQUE or CHECK violation is skipped by INSERT OR IGNORE, so check the entity's \
                 sidecar schema against what the provider actually sends",
                self.missing_from_cache.len(),
                sample(&self.missing_from_cache)
            )?;
        }
        if !self.unexpected_in_cache.is_empty() {
            if !self.missing_from_cache.is_empty() {
                write!(f, "; also ")?;
            }
            write!(
                f,
                "the table holds {} row(s) this engine never wrote — {}",
                self.unexpected_in_cache.len(),
                sample(&self.unexpected_in_cache)
            )?;
        }
        write!(
            f,
            ". The batch is refused and the mirror reset; the next sync re-seeds from the table."
        )
    }
}

impl std::error::Error for CacheDeclinedRows {}

/// The ids the engine believes this entity's table holds.
fn mirror_ids(id_col: &str, mirror: &EntityMirror) -> HashSet<EntityUri> {
    mirror
        .snapshot()
        .iter()
        .filter_map(|e| match e.get(id_col) {
            Some(Value::String(s)) => Some(s.clone()),
            Some(Value::Integer(n)) => Some(n.to_string()),
            _ => None,
        })
        // ALLOW(entity_uri_from_raw): mirror row id column, already scheme-prefixed
        .map(|s| EntityUri::from_raw(&s))
        .collect()
}

fn sorted(ids: impl Iterator<Item = EntityUri>) -> Vec<String> {
    let mut out: Vec<String> = ids.map(|u| u.to_string()).collect();
    out.sort();
    out
}

/// Full-sync diff: seed the mirror once, then diff the freshly fetched records
/// against the engine-owned mirror (never re-reading the `DatabaseActor`),
/// apply the resulting `Change` batch transactionally, and write the same batch
/// through to the mirror so it stays consistent with the cache table.
async fn apply_full_sync(
    entity_name: &str,
    id_col: &str,
    scheme: &str,
    records: &[serde_json::Map<String, serde_json::Value>],
    mirror: &EntityMirror,
    cache: &dyn EntityCache<DynamicEntity>,
) -> Result<usize> {
    // Lazily seed ONCE from the cache; every later full sync diffs the mirror.
    if !mirror.is_seeded() {
        let rows = cache.get_all().await?;
        mirror.seed(rows);
    }

    let snapshot = mirror.snapshot();
    let existing_by_id: HashMap<EntityUri, &DynamicEntity> = snapshot
        .iter()
        .filter_map(|e| {
            let id_str = match e.get(id_col) {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Integer(n)) => n.to_string(),
                _ => return None,
            };
            // ALLOW(entity_uri_from_raw): mirror row id column, already
            // scheme-prefixed
            Some((EntityUri::from_raw(&id_str), e.as_ref()))
        })
        .collect();
    let existing_ids: HashSet<EntityUri> = existing_by_id.keys().cloned().collect();

    let fetched_ids: HashSet<EntityUri> = records
        .iter()
        .filter_map(|obj| record_id(id_col, scheme, obj))
        .collect();

    let new_ids_count = fetched_ids.difference(&existing_ids).count();
    let overlapping_count = fetched_ids.len() - new_ids_count;
    let removed_ids: Vec<EntityUri> = existing_ids.difference(&fetched_ids).cloned().collect();

    let mut changes: Vec<Change<DynamicEntity>> = Vec::new();
    let mut updated_count = 0usize;

    for obj in records {
        let Some(id) = record_id(id_col, scheme, obj) else {
            continue;
        };
        let entity = record_to_entity(entity_name, id_col, scheme, obj);
        match existing_by_id.get(&id) {
            None => {
                changes.push(Change::Created {
                    data: entity,
                    origin: ChangeOrigin::local_with_current_span(),
                });
            }
            Some(cached) if !fetched_matches_cached(&entity, cached) => {
                updated_count += 1;
                changes.push(Change::Updated {
                    id: id.to_string(),
                    data: entity,
                    origin: ChangeOrigin::local_with_current_span(),
                });
            }
            Some(_) => {}
        }
    }

    let new_count = changes
        .iter()
        .filter(|c| matches!(c, Change::Created { .. }))
        .count();

    for id in &removed_ids {
        changes.push(Change::Deleted {
            id: id.to_string(),
            origin: ChangeOrigin::local_with_current_span(),
        });
    }

    // Sequence: apply_batch (transactional) → on Ok write the SAME batch
    // through to the mirror. On Err the mirror is left untouched (matches the
    // rollback).
    let applied = changes.len();
    if !changes.is_empty() {
        cache.apply_batch(&changes, None).await?;
        mirror.apply(&changes);
    }

    info!(
        entity = entity_name,
        new = new_count,
        updated = updated_count,
        removed = removed_ids.len(),
        unchanged = overlapping_count.saturating_sub(updated_count),
        "sync_entity: full sync diff"
    );

    // A write happened, so the table can have declined part of it. Reading the
    // ids back is the only way to learn that: `apply_batch` returns Ok either
    // way. A sync that changed nothing skips the read, which is what keeps the
    // steady state free of DatabaseActor traffic.
    if applied > 0 {
        let cache_ids: HashSet<EntityUri> = cache.get_all_ids().await?.into_iter().collect();
        let engine_ids = mirror_ids(id_col, mirror);
        if engine_ids != cache_ids {
            mirror.reset();
            return Err(CacheDeclinedRows {
                entity: entity_name.to_string(),
                missing_from_cache: sorted(engine_ids.difference(&cache_ids).cloned()),
                unexpected_in_cache: sorted(cache_ids.difference(&engine_ids).cloned()),
            }
            .into());
        }
    }

    Ok(applied)
}

/// Incremental (cursor) sync: the server already filtered to new/changed
/// records, so every record is a `Created`. Applies the batch to the cache and
/// — if the mirror is already seeded — writes the batch through so a later full
/// sync diffs correctly. If the mirror is not yet seeded, the eventual first
/// full sync seeds from the cache (which already holds these rows).
async fn apply_incremental(
    entity_name: &str,
    id_col: &str,
    scheme: &str,
    records: &[serde_json::Map<String, serde_json::Value>],
    mirror: &EntityMirror,
    cache: &dyn EntityCache<DynamicEntity>,
) -> Result<usize> {
    let changes: Vec<Change<DynamicEntity>> = records
        .iter()
        .map(|obj| Change::Created {
            data: record_to_entity(entity_name, id_col, scheme, obj),
            origin: ChangeOrigin::local_with_current_span(),
        })
        .collect();

    if !changes.is_empty() {
        cache.apply_batch(&changes, None).await?;

        // Every fetched record must now be in the table. Declining one here is
        // worse than on the full-sync path: the caller advances the cursor on
        // Ok, and the provider never offers those records again.
        let cache_ids: HashSet<EntityUri> = cache.get_all_ids().await?.into_iter().collect();
        let written: HashSet<EntityUri> = records
            .iter()
            .filter_map(|obj| record_id(id_col, scheme, obj))
            .collect();
        if !written.is_subset(&cache_ids) {
            mirror.reset();
            return Err(CacheDeclinedRows {
                entity: entity_name.to_string(),
                missing_from_cache: sorted(written.difference(&cache_ids).cloned()),
                unexpected_in_cache: Vec::new(),
            }
            .into());
        }

        if mirror.is_seeded() {
            mirror.apply(&changes);
        }
    }
    Ok(changes.len())
}

/// Describes an FDW-backed vtable entity that should be refreshed on resource
/// notifications.
pub struct VtableSubscription {
    /// URI template, e.g. `"claude-history://sessions/{session_id}/messages"`
    pub uri_template: String,
    /// FDW table name, e.g. `"cc_message_fdw"`
    pub fdw_table: String,
    /// Dynamic param names that appear in the template, e.g. `["session_id"]`
    pub param_columns: Vec<String>,
}

/// Generic MCP sync engine that pulls data from any MCP server into local cache
/// tables.
///
/// Uses `SyncStrategy` to abstract over tool-based and resource-based fetching.
/// Also handles vtable-backed entities via FDW cache refresh on notifications.
pub struct McpSyncEngine {
    /// The call surface used on the fetch hot path. For MCP transports this is
    /// the `Peer`; for the `rest` transport it is a `RestCallSurface`.
    /// Decoupled from `peer` so the poll-only REST runner shares the same
    /// sync pipeline.
    surface: Arc<dyn McpCallSurface>,
    /// The MCP peer, present only for MCP transports. `None` for `rest`, which
    /// serves calls but cannot subscribe to resources or expose typed sources.
    peer: Option<BudgetedPeer>,
    strategies: HashMap<String, Box<dyn SyncStrategy>>,
    caches: HashMap<String, Arc<dyn EntityCache<DynamicEntity>>>,
    token_store: Arc<dyn SyncTokenStore>,
    provider_name: String,
    /// Reverse lookup: subscribe URI → entity name (for sync-based entities)
    uri_to_entity: HashMap<String, String>,
    /// Sidecar config — provides entity_prefix, id_column, etc.
    sidecar: McpSidecar,
    /// FDW-backed vtable entities refreshed via URI template matching.
    vtable_subscriptions: Vec<VtableSubscription>,
    /// Database handle for executing FDW cache refresh queries.
    db_handle: Option<DbHandle>,
    /// One write-through in-memory mirror per sync-strategy entity, replacing
    /// the per-fire `get_all_ids`/`get_all` DatabaseActor reads in the
    /// full-sync diff. Seeded lazily on the first full sync; reset on
    /// full-resync.
    mirrors: HashMap<String, Arc<EntityMirror>>,
    /// What the serialized sync loop has observed since boot — the fact the
    /// integration's displayed status is allowed to rest on.
    health: crate::mcp_integration::SyncHealthSignal,
}

impl McpSyncEngine {
    /// The transport's call surface, for a caller that issues its own calls
    /// against this integration rather than going through the sync pipeline —
    /// a connector whose identity or reconciliation the generic entity mirror
    /// cannot serve.
    pub fn call_surface(&self) -> Arc<dyn McpCallSurface> {
        self.surface.clone()
    }

    #[allow(clippy::too_many_arguments)] // wires up the full sync pipeline; each arg is a distinct subsystem
    pub fn new(
        surface: Arc<dyn McpCallSurface>,
        peer: Option<BudgetedPeer>,
        strategies: HashMap<String, Box<dyn SyncStrategy>>,
        caches: HashMap<String, Arc<dyn EntityCache<DynamicEntity>>>,
        token_store: Arc<dyn SyncTokenStore>,
        provider_name: String,
        sidecar: McpSidecar,
        vtable_subscriptions: Vec<VtableSubscription>,
        db_handle: Option<DbHandle>,
    ) -> Self {
        let uri_to_entity: HashMap<String, String> = strategies
            .iter()
            .filter_map(|(name, strategy)| {
                strategy
                    .subscribe_uri()
                    .map(|uri| (uri.to_string(), name.clone()))
            })
            .collect();

        // One mirror per sync-strategy entity, keyed by entity name. Each
        // carries the entity's scheme (prefixed name) and id column so it can
        // key rows exactly as the sync diff does. All start unseeded — seeded
        // lazily on the first full sync.
        let mirrors: HashMap<String, Arc<EntityMirror>> = strategies
            .keys()
            .map(|name| {
                let entity_type = sidecar.prefixed_name(name).as_str().to_string();
                let id_column = sidecar.id_column(name);
                (
                    name.clone(),
                    Arc::new(EntityMirror::new(entity_type, id_column)),
                )
            })
            .collect();

        Self {
            surface,
            peer,
            strategies,
            caches,
            token_store,
            provider_name,
            uri_to_entity,
            sidecar,
            vtable_subscriptions,
            db_handle,
            mirrors,
            health: crate::mcp_integration::SyncHealthSignal::default(),
        }
    }

    /// What this integration's sync batches have amounted to since boot. The
    /// serialized sync loop folds every outcome in; the app's status writer
    /// reads it, so a connection whose rows never land cannot read Connected.
    pub fn health(&self) -> &crate::mcp_integration::SyncHealthSignal {
        &self.health
    }

    /// Whether any entity syncs at all. An integration with none has nothing
    /// for [`Self::health`] to report, so connecting IS the whole story.
    pub fn has_sync_entities(&self) -> bool {
        !self.strategies.is_empty()
    }

    /// Reset every entity mirror to unseeded. Called at the start of a full
    /// sweep (`SyncableProvider::sync`), which runs after the `full_sync`
    /// operation clears the cache tables + tokens — the mirrors re-seed from
    /// the (now-empty) caches on the next per-entity diff.
    fn reset_all_mirrors(&self) {
        for mirror in self.mirrors.values() {
            mirror.reset();
        }
    }

    /// Sync a single entity using its strategy.
    ///
    /// For incremental sync (cursor present), all fetched records are appended.
    /// For full sync (no cursor), diffs against the cache to only insert new
    /// records, delete removed records, and skip unchanged ones.
    async fn sync_entity(
        &self,
        entity_name: &str,
        strategy: &dyn SyncStrategy,
        cache: &dyn EntityCache<DynamicEntity>,
    ) -> Result<()> {
        let span = info_span!("sync_entity", entity = entity_name, provider = %self.provider_name);
        self.sync_entity_inner(entity_name, strategy, cache)
            .instrument(span)
            .await
    }

    async fn sync_entity_inner(
        &self,
        entity_name: &str,
        strategy: &dyn SyncStrategy,
        cache: &dyn EntityCache<DynamicEntity>,
    ) -> Result<()> {
        let token_key = format!("{}.{}", self.provider_name, entity_name);

        let fetch_result = strategy
            .fetch_records(self.surface.as_ref(), self.token_store.as_ref(), &token_key)
            .await
            .map_err(|e| format!("sync_entity '{entity_name}': {e}"))?;

        info!(
            records = fetch_result.records.len(),
            entity = entity_name,
            "sync_entity: fetched records"
        );

        let id_col = self.sidecar.id_column(entity_name);
        let entity_type = self.sidecar.prefixed_name(entity_name);
        let scheme = entity_type.as_str();

        // The engine-owned mirror replaces the per-fire `get_all_ids`/`get_all`
        // DatabaseActor reads: it is seeded once and kept consistent by
        // write-through after every committed batch (the engine is the sole
        // writer to this sync entity's cache table — enforced by the
        // sync-vs-`vtable.write_through` config check at connect).
        let mirror = self.mirrors.get(entity_name).ok_or_else(|| {
            format!("sync_entity '{entity_name}': no in-memory mirror (engine wiring bug)")
        })?;

        if let Some(new_cursor) = fetch_result.new_cursor.clone() {
            let applied = apply_incremental(
                entity_name,
                &id_col,
                scheme,
                &fetch_result.records,
                mirror,
                cache,
            )
            .await?;

            self.token_store
                .save_token(
                    &token_key,
                    StreamPosition::Version(new_cursor.as_bytes().to_vec()),
                )
                .await?;
            debug!("[McpSyncEngine] Saved cursor for {entity_name}: {new_cursor}");

            info!(
                entity = entity_name,
                records = applied,
                "sync_entity: incremental sync applied"
            );
        } else {
            apply_full_sync(
                entity_name,
                &id_col,
                scheme,
                &fetch_result.records,
                mirror,
                cache,
            )
            .await?;
        }

        Ok(())
    }

    /// Subscribe to resource update notifications for all sync + vtable
    /// entities.
    pub async fn subscribe_all(&self) -> anyhow::Result<()> {
        // Subscriptions require an MCP peer. A `rest` integration has no peer
        // and must never declare subscribe-based syncs (that is enforced
        // upstream in `finish_rest_integration`); reaching here with
        // subscriptions but no peer is a wiring bug, so fail loud rather than
        // silently no-op.
        let Some(peer) = &self.peer else {
            if self.has_subscriptions() {
                anyhow::bail!(
                    "provider '{}': subscribe_all called with no MCP peer but {} resource \
                     subscription(s) and {} vtable subscription(s) are configured — the `rest` \
                     transport cannot subscribe (wiring bug)",
                    self.provider_name,
                    self.uri_to_entity.len(),
                    self.vtable_subscriptions.len()
                );
            }
            return Ok(());
        };

        for (uri, entity_name) in &self.uri_to_entity {
            info!(
                "[McpSyncEngine] Subscribing to '{}' for entity '{}'",
                uri, entity_name
            );
            peer.subscribe(uri).await.map_err(|e| {
                anyhow::anyhow!("Failed to subscribe to '{uri}' for '{entity_name}': {e}")
            })?;
        }

        // Subscribe to vtable resource templates that have no dynamic params
        // (fully static URIs). For templates with dynamic params, we rely on
        // MCP servers broadcasting notifications for all URIs under the scheme.
        for sub in &self.vtable_subscriptions {
            if sub.param_columns.is_empty() {
                info!(
                    "[McpSyncEngine] Subscribing to vtable resource '{}'",
                    sub.uri_template
                );
                peer.subscribe(&sub.uri_template).await.map_err(|e| {
                    anyhow::anyhow!("Failed to subscribe to vtable '{}': {e}", sub.uri_template)
                })?;
            } else {
                info!(
                    "[McpSyncEngine] Vtable '{}' has dynamic params {:?} — relying on broadcast \
                     notifications",
                    sub.fdw_table, sub.param_columns
                );
            }
        }

        Ok(())
    }

    /// The list that [`Self::resync_by_uri`] reads for `uri`: the entity, or
    /// the FDW table of a vtable. A URI that no list handles names itself.
    pub fn list_of_uri(&self, uri: &str) -> String {
        if let Some(entity_name) = self.uri_to_entity.get(uri) {
            return entity_name.clone();
        }
        self.vtable_subscriptions
            .iter()
            .find(|sub| match_uri_template(&sub.uri_template, uri).is_some())
            .map_or_else(|| uri.to_string(), |sub| sub.fdw_table.clone())
    }

    /// Re-sync a single entity identified by its subscription URI.
    /// Tries the sync path first (exact URI match), then the vtable path
    /// (template match).
    pub async fn resync_by_uri(&self, uri: &str) -> anyhow::Result<()> {
        // Try sync path (exact URI match)
        if let Some(entity_name) = self.uri_to_entity.get(uri) {
            let strategy = self
                .strategies
                .get(entity_name)
                .ok_or_else(|| anyhow::anyhow!("No strategy for entity '{entity_name}'"))?;

            let cache = self
                .caches
                .get(entity_name)
                .ok_or_else(|| anyhow::anyhow!("No cache for entity '{entity_name}'"))?;

            info!(entity = %entity_name, %uri, "resync_by_uri: starting");

            return self
                .sync_entity(entity_name, strategy.as_ref(), cache.as_ref())
                .await
                .map_err(|e| anyhow::anyhow!("{e}"));
        }

        // Try vtable path (template match)
        if self.resync_vtable_by_uri(uri).await? {
            return Ok(());
        }

        debug!("[McpSyncEngine] No handler for resource URI '{uri}' — ignoring notification");
        Ok(())
    }

    /// Refresh an FDW-backed cache table by matching the URI against vtable
    /// templates. Returns `true` if a template matched and the refresh was
    /// attempted.
    async fn resync_vtable_by_uri(&self, uri: &str) -> anyhow::Result<bool> {
        let db_handle = match &self.db_handle {
            Some(h) => h,
            None => return Ok(false),
        };

        for sub in &self.vtable_subscriptions {
            if let Some(params) = match_uri_template(&sub.uri_template, uri) {
                // Build WHERE clause from extracted params
                let where_clauses: Vec<String> = sub
                    .param_columns
                    .iter()
                    .filter_map(|col| {
                        params.get(col).map(|val| {
                            let escaped = val.replace('\'', "''");
                            format!("{col} = '{escaped}'")
                        })
                    })
                    .collect();

                let sql = if where_clauses.is_empty() {
                    format!("SELECT * FROM {}", sub.fdw_table)
                } else {
                    format!(
                        "SELECT * FROM {} WHERE {}",
                        sub.fdw_table,
                        where_clauses.join(" AND ")
                    )
                };

                info!(
                    "[McpSyncEngine] Refreshing vtable cache via: {}",
                    holon_turso::turso::redact_sql_for_logs(&sql)
                );

                let rows = db_handle.query(&sql, HashMap::new()).await.map_err(|e| {
                    anyhow::anyhow!(
                        "[McpSyncEngine] Vtable refresh failed for '{}': {e}",
                        sub.fdw_table
                    )
                })?;
                info!(
                    "[McpSyncEngine] Vtable refresh: {} rows written through from '{}'",
                    rows.len(),
                    sub.fdw_table
                );
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Sync one entity by name — the poll-tick path. Fails loudly if the
    /// entity has no sync strategy or cache (a poll tick for such an entity
    /// is a wiring bug, not a condition to paper over).
    pub async fn sync_entity_by_name(&self, entity_name: &str) -> anyhow::Result<()> {
        let strategy = self.strategies.get(entity_name).ok_or_else(|| {
            anyhow::anyhow!("poll tick for '{entity_name}': no sync strategy configured")
        })?;
        let cache = self
            .caches
            .get(entity_name)
            .ok_or_else(|| anyhow::anyhow!("poll tick for '{entity_name}': no cache configured"))?;
        self.sync_entity(entity_name, strategy.as_ref(), cache.as_ref())
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))
    }

    /// Sync all entities. Convenience wrapper around the SyncableProvider
    /// trait.
    pub async fn sync_all(&self) -> anyhow::Result<()> {
        self.sync(StreamPosition::Beginning)
            .await
            .map(|_| ())
            .map_err(|e| anyhow::anyhow!("{e}"))
    }

    /// Sync every entity that syncs, each with its own outcome.
    pub async fn sync_each(&self) -> Vec<(String, anyhow::Result<()>)> {
        let span = info_span!("mcp_full_sync", provider = %self.provider_name);
        async {
            info!("mcp_full_sync: starting");

            // Full sweep is the engine's full-resync entry point: it runs at
            // the initial boot sync and when the `full_sync` operation clears
            // every cache table + sync token before re-syncing. In the latter
            // case the tables were just emptied, so the mirrors must be reset
            // here (they re-seed from the now-empty cache on the first
            // per-entity diff) — this is how the engine is "informed" of the
            // external clear without a cross-crate wire from the operation
            // dispatcher. Routine notification/poll syncs never come here, so
            // their mirrors persist and keep serving diffs with zero
            // DatabaseActor reads.
            self.reset_all_mirrors();

            // Entities are independent replicas. Aborting the sweep on the
            // first failure is how one bad page left every entity queued
            // behind it unfetched, so each is attempted.
            let mut outcomes = Vec::new();
            for (entity_name, strategy) in &self.strategies {
                let cache = match self.caches.get(entity_name) {
                    Some(c) => c,
                    None => {
                        warn!(entity = %entity_name, "mcp_full_sync: no cache, skipping");
                        continue;
                    }
                };

                let outcome = self
                    .sync_entity(entity_name, strategy.as_ref(), cache.as_ref())
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"));
                if let Err(ref e) = outcome {
                    warn!(entity = %entity_name, error = %e, "mcp_full_sync: entity failed");
                }
                outcomes.push((entity_name.clone(), outcome));
            }
            outcomes
        }
        .instrument(span)
        .await
    }

    /// Check if any entities have subscription URIs (sync or vtable).
    pub fn has_subscriptions(&self) -> bool {
        !self.uri_to_entity.is_empty() || !self.vtable_subscriptions.is_empty()
    }

    /// Access the sidecar config.
    pub fn sidecar(&self) -> &McpSidecar {
        &self.sidecar
    }

    /// Access the underlying MCP peer (e.g. to build additional typed
    /// sources like `McpClaudeSessionSource` over the same connection).
    /// `None` for the `rest` transport, which has no MCP peer.
    pub fn peer(&self) -> Option<&BudgetedPeer> {
        self.peer.as_ref()
    }

    /// Subscribe to a specific resource URI for change notifications.
    ///
    /// Only reachable for MCP transports with FDW vtable subscriptions; the
    /// `rest` transport has no peer and no vtable subs, so a missing peer here
    /// is a wiring bug — disclose it loudly.
    async fn subscribe_to_resource(&self, uri: &str) {
        let Some(peer) = &self.peer else {
            warn!(
                "[McpSyncEngine] subscribe_to_resource('{uri}') on provider '{}' has no MCP peer \
                 (rest transport cannot subscribe) — ignoring",
                self.provider_name
            );
            return;
        };
        match peer.subscribe(uri).await {
            Ok(_) => info!("[McpSyncEngine] Subscribed to '{uri}'"),
            Err(e) => warn!("[McpSyncEngine] Failed to subscribe to '{uri}': {e}"),
        }
    }
}

#[async_trait]
impl MatviewHook for McpSyncEngine {
    // ALLOW(unused_param): _fdw_sql required by trait shape — handler ignores
    // it
    async fn on_fdw_primed(&self, cache_table: &str, _fdw_sql: &str) {
        // Find the vtable subscription for this cache table.
        // The FDW table name is "{cache_table}_fdw", so match by stripping the
        // suffix.
        let fdw_table = format!("{cache_table}_fdw");
        let sub = match self
            .vtable_subscriptions
            .iter()
            .find(|s| s.fdw_table == fdw_table)
        {
            Some(s) => s,
            None => return,
        };

        // If the template has no dynamic params, it's already subscribed via
        // subscribe_all.
        if sub.param_columns.is_empty() {
            return;
        }

        // Extract param values from the FDW SQL WHERE clause to reconstruct the
        // concrete URI. Parse simple "column = 'value'" patterns from the SQL.
        let mut params = HashMap::new();
        for col in &sub.param_columns {
            let pattern = format!("{col} = '");
            if let Some(start) = _fdw_sql.find(&pattern) {
                let value_start = start + pattern.len();
                if let Some(end) = _fdw_sql[value_start..].find('\'') {
                    params.insert(
                        col.clone(),
                        _fdw_sql[value_start..value_start + end].to_string(),
                    );
                }
            }
        }

        if params.len() != sub.param_columns.len() {
            debug!("[McpSyncEngine] Could not extract all params from FDW SQL for subscription");
            return;
        }

        match expand_uri_template(&sub.uri_template, &params) {
            Ok(concrete_uri) => {
                self.subscribe_to_resource(&concrete_uri).await;
            }
            Err(e) => {
                warn!("[McpSyncEngine] Failed to expand URI template for subscription: {e}");
            }
        }
    }
}

#[async_trait]
impl SyncableProvider for McpSyncEngine {
    fn provider_name(&self) -> &str {
        &self.provider_name
    }

    // ALLOW(unused_param): _position required by trait shape — full sync
    // ignores stream position
    async fn sync(&self, _position: StreamPosition) -> Result<StreamPosition> {
        let mut failures: Vec<String> = self
            .sync_each()
            .await
            .into_iter()
            .filter_map(|(entity_name, outcome)| {
                outcome.err().map(|e| format!("{entity_name}: {e}"))
            })
            .collect();

        if !failures.is_empty() {
            failures.sort();
            return Err(format!(
                "mcp_full_sync for provider '{}': {} of {} entities failed — {}",
                self.provider_name,
                failures.len(),
                self.strategies.len(),
                failures.join("; ")
            )
            .into());
        }

        info!("mcp_full_sync: complete");
        Ok(StreamPosition::Beginning)
    }
}

#[cfg(test)]
mod list_of_uri_tests {
    use proptest::prelude::*;
    use rmcp::ServiceError;
    use rmcp::model::CallToolRequestParam;
    use rmcp::model::CallToolResult;
    use rmcp::model::ReadResourceRequestParam;
    use rmcp::model::ReadResourceResult;

    use super::*;

    #[derive(Debug)]
    struct NoCalls;

    #[async_trait]
    impl McpCallSurface for NoCalls {
        async fn call_tool(
            &self,
            _: CallToolRequestParam,
        ) -> std::result::Result<CallToolResult, ServiceError> {
            unreachable!("naming a list calls nothing")
        }
        async fn read_resource(
            &self,
            _: ReadResourceRequestParam,
        ) -> std::result::Result<ReadResourceResult, ServiceError> {
            unreachable!("naming a list calls nothing")
        }
    }

    struct NoTokens;

    #[async_trait]
    impl SyncTokenStore for NoTokens {
        async fn load_token(&self, _: &str) -> Result<Option<StreamPosition>> {
            unreachable!("naming a list reads no token")
        }
        async fn save_token(&self, _: &str, _: StreamPosition) -> Result<()> {
            unreachable!("naming a list saves no token")
        }
        async fn clear_all_tokens(&self) -> Result<()> {
            unreachable!("naming a list clears no token")
        }
    }

    proptest! {
        /// Every URI of one vtable names one list, whatever its parameters, so
        /// a later good refresh clears a failure at a URI that never returns.
        #[test]
        fn every_uri_of_a_vtable_names_its_table(
            session in "[a-z0-9]{1,8}",
            other in "[a-z0-9]{1,8}",
        ) {
            let sub = |entity: &str| VtableSubscription {
                uri_template: format!("mock://{entity}/{{session_id}}/rows"),
                fdw_table: format!("{entity}_fdw"),
                param_columns: vec!["session_id".into()],
            };
            let engine = McpSyncEngine::new(
                Arc::new(NoCalls),
                None,
                HashMap::new(),
                HashMap::new(),
                Arc::new(NoTokens),
                "mock".into(),
                McpSidecar::from_yaml("entities: {}\ntools: {}\n").expect("sidecar parses"),
                vec![sub("message"), sub("task")],
                None,
            );
            for id in [&session, &other] {
                prop_assert_eq!(engine.list_of_uri(&format!("mock://message/{id}/rows")), "message_fdw");
                prop_assert_eq!(engine.list_of_uri(&format!("mock://task/{id}/rows")), "task_fdw");
            }
        }
    }
}

#[cfg(test)]
mod mirror_cutover_tests {
    //! Post-cutover proofs for the engine-owned in-memory mirror:
    //!  (a) a storm of full-sync resyncs reads the DatabaseActor exactly ONCE
    //!      per entity (the seed) — the whole point of the mirror;
    //!  (b) a stateful correspondence PBT: after every interleaved
    //!      full-sync / incremental / clear-and-resync step the mirror's rows
    //!      equal the cache's rows (DB = ground truth), compared with the same
    //!      value semantics as `fetched_matches_cached`;
    //!  (c) an idempotence slice: re-syncing identical records emits zero
    //!      changes.
    //!
    //! The cache double stores an extra `_change_origin` field on write (as the
    //! real `QueryableCache` does) so the correspondence oracle exercises the
    //! amendment: the mirror-vs-cache comparator must ignore fields the cache
    //! adds, and surface any genuine value divergence.

    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering::SeqCst;

    use async_trait::async_trait;
    use holon_core::DataSource;
    use holon_core::traits::Result as CoreResult;

    use super::*;

    /// Key a row exactly as the mirror and the full-sync diff do: parse the
    /// prefixed id column to an `EntityUri` and stringify it.
    fn key_of(id_col: &str, e: &DynamicEntity) -> String {
        let raw = match e.get(id_col) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Integer(n)) => n.to_string(),
            other => panic!("row has no usable id column '{id_col}': {other:?}"),
        };
        // ALLOW(entity_uri_from_raw): test cache keys rows the same way the
        // sync diff does
        EntityUri::from_raw(&raw).to_string()
    }

    /// A faithful in-memory `EntityCache<DynamicEntity>` that counts reads and
    /// writes and mimics the real cache's `_change_origin` stamping.
    struct CountingCache {
        id_col: String,
        rows: Mutex<BTreeMap<String, DynamicEntity>>,
        get_all_calls: AtomicUsize,
        get_all_ids_calls: AtomicUsize,
        apply_batch_calls: AtomicUsize,
    }

    impl CountingCache {
        fn new(id_col: &str) -> Self {
            Self {
                id_col: id_col.to_string(),
                rows: Mutex::new(BTreeMap::new()),
                get_all_calls: AtomicUsize::new(0),
                get_all_ids_calls: AtomicUsize::new(0),
                apply_batch_calls: AtomicUsize::new(0),
            }
        }
        fn get_all_calls(&self) -> usize {
            self.get_all_calls.load(SeqCst)
        }
        /// Snapshot ids as keyed in the cache.
        fn ids(&self) -> Vec<String> {
            let mut ks: Vec<String> = self.rows.lock().unwrap().keys().cloned().collect();
            ks.sort();
            ks
        }
        /// Simulate a full-resync `clear_cache`: empty the table.
        fn clear(&self) {
            self.rows.lock().unwrap().clear();
        }
    }

    #[async_trait]
    impl DataSource<DynamicEntity> for CountingCache {
        async fn get_all(&self) -> CoreResult<Vec<DynamicEntity>> {
            self.get_all_calls.fetch_add(1, SeqCst);
            Ok(self.rows.lock().unwrap().values().cloned().collect())
        }
        async fn get_by_id(&self, id: &str) -> CoreResult<Option<DynamicEntity>> {
            Ok(self.rows.lock().unwrap().get(id).cloned())
        }
    }

    #[async_trait]
    impl EntityCache<DynamicEntity> for CountingCache {
        async fn get_all_ids(&self) -> CoreResult<Vec<EntityUri>> {
            self.get_all_ids_calls.fetch_add(1, SeqCst);
            let keys: Vec<String> = self.rows.lock().unwrap().keys().cloned().collect();
            // ALLOW(entity_uri_from_raw): test cache re-derives typed ids from
            // its own string keys
            Ok(keys.iter().map(|k| EntityUri::from_raw(k)).collect())
        }
        async fn apply_batch(
            &self,
            changes: &[Change<DynamicEntity>],
            // ALLOW(unused_param): sync-token persistence is out of scope for
            // this cache double
            _sync_token: Option<&holon_api::SyncTokenUpdate>,
        ) -> CoreResult<()> {
            self.apply_batch_calls.fetch_add(1, SeqCst);
            let mut rows = self.rows.lock().unwrap();
            for change in changes {
                match change {
                    Change::Created { data, .. } => {
                        let key = key_of(&self.id_col, data);
                        let mut stored = data.clone();
                        // The real cache stamps every written row with its
                        // origin.
                        stored.set("_change_origin", Value::String("local".to_string()));
                        rows.insert(key, stored);
                    }
                    Change::Updated { id, data, .. } => {
                        let mut stored = data.clone();
                        stored.set("_change_origin", Value::String("local".to_string()));
                        rows.insert(id.clone(), stored);
                    }
                    Change::Deleted { id, .. } => {
                        rows.remove(id);
                    }
                    Change::FieldsChanged { .. } => panic!("cache got unexpected FieldsChanged"),
                }
            }
            Ok(())
        }
        async fn upsert(&self, item: &DynamicEntity) -> CoreResult<()> {
            let key = key_of(&self.id_col, item);
            self.rows.lock().unwrap().insert(key, item.clone());
            Ok(())
        }
        async fn delete(&self, id: &str) -> CoreResult<()> {
            self.rows.lock().unwrap().remove(id);
            Ok(())
        }
    }

    /// A fetched JSON record with a prefixed-able id and one data field.
    fn record(id: &str, title: &str) -> serde_json::Map<String, serde_json::Value> {
        serde_json::json!({ "id": id, "title": title })
            .as_object()
            .unwrap()
            .clone()
    }

    fn records(rows: &[(&str, &str)]) -> Vec<serde_json::Map<String, serde_json::Value>> {
        rows.iter().map(|(id, t)| record(id, t)).collect()
    }

    // Hyphenated: production schemes come from `EntityName::as_str()`
    // (hyphens), which is a valid URI scheme, so `EntityUri::from_raw`
    // round-trips it.
    const SCHEME: &str = "cc-session";

    async fn full_sync(
        recs: &[serde_json::Map<String, serde_json::Value>],
        mirror: &EntityMirror,
        cache: &CountingCache,
    ) -> usize {
        apply_full_sync("session", "id", SCHEME, recs, mirror, cache)
            .await
            .unwrap()
    }

    /// Oracle: when the mirror is seeded, its rows must equal the cache's rows
    /// — same key set, each mirror row a value-subset of the cache row (the
    /// cache's extra `_change_origin` is ignored, matching
    /// `fetched_matches_cached`).
    fn assert_mirror_matches_cache(mirror: &EntityMirror, cache: &CountingCache) {
        if !mirror.is_seeded() {
            return;
        }
        let snapshot = mirror.snapshot();
        let mut mirror_ids: Vec<String> = snapshot.iter().map(|e| key_of("id", e)).collect();
        mirror_ids.sort();
        assert_eq!(
            mirror_ids,
            cache.ids(),
            "mirror id set diverged from cache id set"
        );
        let cache_rows = cache.rows.lock().unwrap();
        for e in &snapshot {
            let key = key_of("id", e);
            let cached = cache_rows.get(&key).expect("cache missing mirrored row");
            assert!(
                fetched_matches_cached(e, cached),
                "mirror row {key} value-diverged from cache row: mirror={:?} cache={:?}",
                e.fields,
                cached.fields
            );
        }
    }

    /// (3a) A storm of full-sync resyncs reads the cache's full rows exactly
    /// once (the seed); every later fire diffs the in-memory mirror. Final
    /// contents equal the last fetched set.
    #[tokio::test]
    async fn storm_of_resyncs_reads_cache_once_then_stays_consistent() {
        let cache = CountingCache::new("id");
        let mirror = EntityMirror::new(SCHEME.to_string(), "id".to_string());

        // Initial full sync (empty cache → seed reads once, all records
        // created).
        full_sync(&records(&[("a", "A"), ("b", "B")]), &mirror, &cache).await;
        assert_eq!(cache.get_all_calls(), 1, "seed read happens exactly once");

        // 50 resyncs with a churning record set: add, update, remove.
        let mut last_ids: Vec<String> = Vec::new();
        for i in 0..50 {
            let recs = match i % 4 {
                0 => records(&[("a", "A"), ("b", "B"), ("c", "C")]),
                1 => records(&[("a", "A2"), ("b", "B")]),
                2 => records(&[("b", "B"), ("c", "C"), ("d", "D")]),
                _ => records(&[("a", "A"), ("b", "B")]),
            };
            last_ids = recs.iter().map(key_of_json).collect();
            last_ids.sort();
            full_sync(&recs, &mirror, &cache).await;
            assert_mirror_matches_cache(&mirror, &cache);
        }

        assert_eq!(
            cache.get_all_calls(),
            1,
            "no full-row DatabaseActor read after the single seed, across 50 resyncs"
        );
        assert_eq!(
            cache.ids(),
            last_ids,
            "final cache contents = last fetched set"
        );
    }

    fn key_of_json(r: &serde_json::Map<String, serde_json::Value>) -> String {
        let id = r.get("id").unwrap().as_str().unwrap();
        // ALLOW(entity_uri_from_raw): test derives the expected key like the
        // sync boundary
        EntityUri::from_raw(&format!("{SCHEME}:{id}")).to_string()
    }

    /// (3c) Idempotent resync: applying identical records twice emits changes
    /// the first time and zero the second.
    #[tokio::test]
    async fn idempotent_resync_emits_zero_changes() {
        let cache = CountingCache::new("id");
        let mirror = EntityMirror::new(SCHEME.to_string(), "id".to_string());
        let recs = records(&[("a", "A"), ("b", "B"), ("c", "C")]);

        let first = full_sync(&recs, &mirror, &cache).await;
        assert_eq!(first, 3, "first sync creates all three rows");
        let second = full_sync(&recs, &mirror, &cache).await;
        assert_eq!(second, 0, "re-syncing identical records emits no changes");
        assert_mirror_matches_cache(&mirror, &cache);
    }

    /// A tiny deterministic RNG so the stateful PBT is reproducible without a
    /// proptest dependency (no Cargo.lock churn).
    struct Lcg(u64);
    impl Lcg {
        fn new(seed: u64) -> Self {
            Self(seed.wrapping_mul(2862933555777941757).wrapping_add(1))
        }
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 16
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// (3b) Stateful correspondence PBT. Random interleavings of full syncs,
    /// incremental (cursor) syncs, and clear-and-resync (full_sync flow: cache
    /// cleared + mirror reset) must always leave the seeded mirror equal to the
    /// cache.
    #[tokio::test]
    async fn mirror_stays_consistent_with_cache_under_interleavings() {
        let ids = ["a", "b", "c", "d", "e"];
        for seed in 0..250u64 {
            let cache = CountingCache::new("id");
            let mirror = EntityMirror::new(SCHEME.to_string(), "id".to_string());
            let mut rng = Lcg::new(seed);

            for _ in 0..40 {
                match rng.below(5) {
                    // Full sync of a random subset with random titles.
                    0 | 1 => {
                        let mut chosen: Vec<(&str, &str)> = Vec::new();
                        for id in ids {
                            if rng.below(2) == 0 {
                                let title = if rng.below(2) == 0 { "X" } else { "Y" };
                                chosen.push((id, title));
                            }
                        }
                        let recs = records(&chosen);
                        full_sync(&recs, &mirror, &cache).await;
                    }
                    // Incremental (cursor) sync: a couple of created/updated
                    // rows.
                    2 => {
                        let id = ids[rng.below(ids.len() as u64) as usize];
                        let title = if rng.below(2) == 0 { "Z" } else { "W" };
                        let recs = records(&[(id, title)]);
                        apply_incremental("session", "id", SCHEME, &recs, &mirror, &cache)
                            .await
                            .unwrap();
                    }
                    // Clear-and-resync: the full_sync operation empties the
                    // cache
                    // + tokens and the engine resets the mirror, then re-syncs.
                    3 => {
                        cache.clear();
                        mirror.reset();
                        let mut chosen: Vec<(&str, &str)> = Vec::new();
                        for id in ids {
                            if rng.below(2) == 0 {
                                chosen.push((id, "R"));
                            }
                        }
                        full_sync(&records(&chosen), &mirror, &cache).await;
                    }
                    // Full sync to empty (server dropped everything).
                    _ => {
                        full_sync(&[], &mirror, &cache).await;
                    }
                }
                assert_mirror_matches_cache(&mirror, &cache);
            }
        }
    }
}
