//! Event infrastructure DI module.
//!
//! Registers the shared block pipeline services needed by both Loro and
//! OrgMode:
//! - `QueryableCache<Block>` — in-memory block cache fed by CDC
//! - `BlockFeed` — the convergent `LiveData<Block>` over the `block` matview
//! - `PublishErrorTracker` — tracks publish errors
//!
//! The block cache is a thin SQL view fed by the shared Turso connection
//! directly; downstream sinks (Loro→SQL controller, link indexer) react to the
//! shared `BlockFeed`.

use std::sync::Arc;

use fluxdi::Injector;
use fluxdi::Module;
use fluxdi::Provider;
use fluxdi::Shared;
use holon::core::queryable_cache::QueryableCache;
use holon::core::sql_block_operations::SqlBlockOperations;
use holon::core::sql_operation_provider::SqlOperationProvider;
use holon::di::DbHandleProvider;
use holon::storage::BLOCK_WRITE_TABLE;
use holon::storage::schema_module::SchemaModule;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::block::Block;
use holon_api::capability::SessionCapabilities;
use holon_api::live_data::LiveData;
use holon_core::OperationProvider;
use holon_core::OperationRegistry;
use holon_core::WriteAuthorityReads;
use holon_core::block_ordering::BlockOrdering;
use holon_core::cell_registry::EntityCellRegistry;
use holon_loro::PublishErrorTracker;
use holon_turso::schema_modules::BlockSchemaModule;

/// Build the SqlOnly cell `set_field` write path over `SqlOperationProvider`.
///
/// Routed straight to the SQL `set_field` operation (mirroring the fall-through
/// branch of `SqlBlockOperations::set_field`, which is where every SqlOnly
/// block write already lands). Deliberately does NOT go back through
/// `BlockCellRegistry::write_field` / `SqlBlockOperations`: the registry is
/// owned by `SqlBlockOperations`, so routing through it would form an `Arc`
/// cycle.
fn sql_cell_set_field_writer(sql_ops: Arc<SqlOperationProvider>) -> holon_core::SqlScalarWriteFn {
    Arc::new(move |uri: EntityUri, field: String, value: Value| {
        let sql_ops = sql_ops.clone();
        Box::pin(async move {
            let mut params: holon_core::storage::types::StorageEntity =
                std::collections::HashMap::new();
            params.insert("id".into(), Value::String(uri.to_string()));
            params.insert("field".into(), Value::String(field));
            params.insert("value".into(), value);
            let entity = EntityName::new(Block::entity_name());
            sql_ops
                .execute_operation(&entity, "set_field", params)
                .await
                .map(|_| ())
                .map_err(|e| anyhow::anyhow!("SqlOnly cell set_field: {e}"))
        }) as futures::future::BoxFuture<'static, anyhow::Result<()>>
    })
}

// The BlockFeed newtype itself lives in holon-api (live_data) so backend-blind
// consumers (holon-orgmode) can resolve it without a `holon` dependency; this
// module provides it over the block matview's CDC stream.
use holon_api::block_read_model::BlockDeltaSource;
use holon_api::block_read_model::BlockReadModel;
use holon_api::live_data::BlockFeed;

/// DI module for shared block infrastructure.
///
/// Register this module when any data pipeline is active (Loro, OrgMode, etc.).
/// It provides the block cache, the shared `BlockFeed`, and the error tracker
/// that all pipelines share. The block cache is fed directly from the shared
/// Turso connection, not via any event bus.
pub struct EventInfraModule;

impl Module for EventInfraModule {
    // arch-gap: PN-DI-READS
    fn configure(&self, injector: &Injector) -> std::result::Result<(), fluxdi::Error> {
        injector.provide::<QueryableCache<Block>>(Provider::root_async(|r| async move {
            Shared::new(holon::di::create_queryable_cache_async(&r).await)
        }));

        injector.provide(Provider::root(move |_| {
            Shared::new(PublishErrorTracker::new())
        }));

        // The UI read model (D172.a). Built here — not in the Loro module —
        // because the port is backend-blind: `holon-loro` owns the only
        // production producer today, and F3 adds the SqlOnly one, but a
        // consumer resolves the same `BlockDeltaSource` either way. Nothing
        // reads it yet; consumers flip onto it one at a time from F1b, each
        // deleting its `BlockFeed` use in the same increment.
        injector.provide::<Arc<BlockReadModel>>(Provider::root(move |_| {
            Shared::new(BlockReadModel::new())
        }));
        injector.provide::<dyn BlockDeltaSource>(Provider::root(move |resolver| {
            let model = resolver.resolve::<Arc<BlockReadModel>>();
            (*model).clone() as Arc<dyn BlockDeltaSource>
        }));

        // Shared convergent block feed (`LiveData<Block>` over the `block`
        // matview CDC). Built once; downstream sinks resolve and share it.
        injector.provide::<BlockFeed>(Provider::root_async(|resolver| async move {
            let matview_manager = resolver.resolve::<holon::sync::MatviewManager>();
            let watch = matview_manager.watch("SELECT * FROM block");
            let watch =
                match resolver.optional_resolve::<holon_api::live_data::BlockFeedConsumer>() {
                    Some(consumer) => {
                        holon_api::live_data::reporting_to(consumer.0.clone(), watch).await
                    }
                    None => watch.await,
                }
                .expect("[EventInfraModule] watch block matview for BlockFeed");
            let live = LiveData::new(
                watch.initial_rows,
                |row: &holon_core::storage::types::StorageEntity| {
                    row.get("id")
                        .and_then(|v| v.as_string())
                        .map(|s| s.to_string())
                        .ok_or_else(|| anyhow::anyhow!("block matview row missing id"))
                },
                |row: &holon_core::storage::types::StorageEntity| Block::try_from(row.clone()),
            );
            live.subscribe("block", watch.stream);
            Shared::new(BlockFeed(live))
        }));

        // Register SqlBlockOperations as a separate OperationProvider for the
        // "block" entity, declaring `BlockOperations` (indent / outdent /
        // move_block / move_up / move_down / split_block). Without this,
        // nothing in the dispatcher answers an `indent` request — the keychord
        // registered for Tab in the frontend cannot bind to any widget. See
        // crates/holon/src/core/sql_block_operations.rs for the full
        // diagnosis. Reads come from the same QueryableCache<Block> as the
        // rest of the system; writes route through SqlOperationProvider so SQL
        // remains the source of truth.
        injector.provide_into_set::<dyn OperationProvider>(Provider::root_async(
            |resolver| async move {
                let db_handle_provider = resolver.resolve::<dyn DbHandleProvider>();
                let block_cache = resolver.resolve_async::<QueryableCache<Block>>().await;

                let sql_ops = Arc::new(SqlOperationProvider::with_edge_fields(
                    db_handle_provider.handle(),
                    BLOCK_WRITE_TABLE.to_string(),
                    "block".to_string(),
                    "block".to_string(),
                    BlockSchemaModule.edge_fields(),
                    resolver.resolve::<holon_api::InjectedClock>().0.clone(),
                ));

                // Resolve the `BlockCellRegistry`. In Full mode (LoroModule
                // loaded) this is Loro-aware; in SqlOnly mode it's a
                // `BlockCellRegistry::sql_only()` that errors loudly on
                // every `live_field` lookup (no editor in SqlOnly mode).
                // Synthetic `MemStore` test impls bypass this entirely
                // because they inherit the `BlockOperations::cells()`
                // default of `None`.
                // The registry decides `SessionCapabilities` below, so a failed
                // resolve read as absence pins reduced capabilities for the
                // whole session.
                let cell_registry: Arc<dyn EntityCellRegistry> =
                    match holon_core::resolve_if_bound_async::<
                        holon_loro::block_cell_registry::BlockCellRegistry,
                    >(
                        &resolver,
                        "[EventInfraModule] block cell registry for the operation provider",
                    )
                    .await
                    {
                        Some(arc) => arc.clone() as Arc<dyn EntityCellRegistry>,
                        None => {
                            // SqlOnly mode: wire cells to the convergent block
                            // feed (read + CDC signal) + the SQL set_field
                            // write path so `live_field` presents the same cell
                            // surface as Full (Loro) mode instead of erroring.
                            let live = resolver.resolve_async::<BlockFeed>().await;
                            Arc::new(holon_core::SqlOnlyCellRegistry::wired(
                                live.0.clone(),
                                sql_cell_set_field_writer(sql_ops.clone()),
                            )) as Arc<dyn EntityCellRegistry>
                        }
                    };
                // The composition root knows what's present, so it resolves the
                // capability role here and injects it — `SqlBlockOperations`
                // never probes a Loro-aware component itself.
                let caps = SessionCapabilities::detect_and_pin(cell_registry.has_loro_backing());
                let block_ops = SqlBlockOperations::new(sql_ops, block_cache)
                    .with_cell_registry(cell_registry)
                    .with_capabilities(caps);
                // In Full mode Loro accepts block writes and SQL is projected
                // from it, so the guard reads that must not race a write get
                // answered by Loro. Resolve the SHARED instance — building a
                // second one here would be a second writer onto the same doc.
                // Absence means SqlOnly; a failed resolve read as absence would
                // reinstate the `convert_block_to_page` parent race silently.
                let block_ops = match holon_core::resolve_if_bound_async::<
                    holon_loro::LoroBlockOperations,
                >(
                    &resolver, "[EventInfraModule] block write authority"
                )
                .await
                {
                    Some(authority) => block_ops
                        .with_write_authority(authority.clone() as Arc<dyn WriteAuthorityReads>),
                    None => block_ops,
                };
                Arc::new(block_ops) as Arc<dyn OperationProvider>
            },
        ));

        // Expose a shared BlockOrdering instance for consumers that need
        // positional intent writes (FileSyncController, future markdown
        // adapter, MCP). Uses the same SqlBlockOperations construction as the
        // OperationProvider above, routing through the cell_registry for Loro
        // vs SqlOnly mode.
        injector.provide::<dyn BlockOrdering>(Provider::root_async(|resolver| async move {
            let db_handle_provider = resolver.resolve::<dyn DbHandleProvider>();
            let block_cache = resolver.resolve_async::<QueryableCache<Block>>().await;

            let sql_ops = Arc::new(SqlOperationProvider::with_edge_fields(
                db_handle_provider.handle(),
                BLOCK_WRITE_TABLE.to_string(),
                "block".to_string(),
                "block".to_string(),
                BlockSchemaModule.edge_fields(),
                resolver.resolve::<holon_api::InjectedClock>().0.clone(),
            ));

            let cell_registry: Arc<dyn EntityCellRegistry> =
                match holon_core::resolve_if_bound_async::<
                    holon_loro::block_cell_registry::BlockCellRegistry,
                >(
                    &resolver,
                    "[EventInfraModule] block cell registry for BlockOrdering",
                )
                .await
                {
                    Some(arc) => arc.clone() as Arc<dyn EntityCellRegistry>,
                    None => {
                        let live = resolver.resolve_async::<BlockFeed>().await;
                        Arc::new(holon_core::SqlOnlyCellRegistry::wired(
                            live.0.clone(),
                            sql_cell_set_field_writer(sql_ops.clone()),
                        )) as Arc<dyn EntityCellRegistry>
                    }
                };
            let caps = SessionCapabilities::detect_and_pin(cell_registry.has_loro_backing());
            let block_ops = SqlBlockOperations::new(sql_ops, block_cache)
                .with_cell_registry(cell_registry)
                .with_capabilities(caps);
            // A create under a parent only the projection holds is refused
            // against the same authority the OperationProvider above decides
            // on.
            let block_ops =
                match holon_core::resolve_if_bound_async::<holon_loro::LoroBlockOperations>(
                    &resolver,
                    "[EventInfraModule] block write authority for BlockOrdering",
                )
                .await
                {
                    Some(authority) => {
                        block_ops.with_write_authority(authority as Arc<dyn WriteAuthorityReads>)
                    }
                    None => block_ops,
                };
            Arc::new(block_ops) as Arc<dyn BlockOrdering>
        }));

        Ok(())
    }
}
