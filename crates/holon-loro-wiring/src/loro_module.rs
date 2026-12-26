//! Standalone Loro DI module
//!
//! Registers Loro CRDT services independently of OrgMode. When enabled,
//! Loro provides:
//! - `LoroDocumentStore` for managing CRDT documents
//! - `LoroBlocksDataSource` for populating `QueryableCache`
//! - `LoroBlockOperations` for direct Loro CRDT access (not registered as
//!   `OperationProvider`)
//! - `LoroSyncController` — the outbound Loro → SQL projector. Subscribes to
//!   `doc.subscribe_root` and projects each Loro change into `block_raw`. Loro
//!   is the authority (seeded from the bundled Org assets via intents); there
//!   is no SQL→Loro direction.

use std::path::PathBuf;
use std::sync::Arc;

use fluxdi::Injector;
use fluxdi::Module;
use fluxdi::Provider;
use fluxdi::Shared;
use holon::core::SqlOperationProvider;
use holon::di::DbReady;
use holon::di::schema_providers::NavigationTables;
use holon::storage::BLOCK_WRITE_TABLE;
use holon::storage::schema_module::SchemaModule;
use holon_api::commit_clock::CommitClock;
use holon_core::OriginTaggedWrites;
use holon_core::block_ordering::BlockOrdering;
use holon_loro::DocScope;
use holon_loro::LoroBlockOperations;
use holon_loro::LoroBlocksDataSource;
use holon_loro::LoroDocumentStore;
use holon_loro::LoroSyncController;
use holon_loro::LoroSyncControllerHandle;
use holon_turso::schema_modules::BlockSchemaModule;
use holon_views::engine::ViewEngine;
use holon_views::engine::raise_on;
use tokio::sync::RwLock;
use tracing::error;
use tracing::info;

use crate::focus_roots_feed::FocusRootsFeed;

/// The SQL write authority for the `block` entity. Every Loro-side writer of
/// blocks resolves its provider here, so all of them write through one
/// configuration.
///
/// That configuration is load-bearing in two places. Writes target `block_raw`
/// because `block` is a matview and Turso rejects DML against it. And the
/// edge-typed fields (`tags`, `requires`, …) need their `BlockSchemaModule`
/// descriptors to reach their junction tables:
/// `SqlOperationProvider::partition_params` routes an edge param it has no
/// descriptor for into the `properties` JSON column instead, silently.
pub fn block_sql_write_provider(
    db_handle: holon::storage::DbHandle,
    clock: Arc<dyn holon_api::Clock>,
) -> Arc<dyn OriginTaggedWrites> {
    Arc::new(SqlOperationProvider::with_edge_fields(
        db_handle,
        BLOCK_WRITE_TABLE.to_string(),
        "block".to_string(),
        "block".to_string(),
        BlockSchemaModule.edge_fields(),
        clock,
    ))
}

/// Configuration for standalone Loro CRDT support
#[derive(Clone, Debug)]
pub struct LoroConfig {
    /// Root directory for Loro document storage
    pub storage_dir: PathBuf,
    /// Peer id this session's global doc is minted under. `None` = the env
    /// variable, or a random id. Injected by `SessionConfig::loro_peer_id` so
    /// two sessions in one process (the two-instance sharing PBT) never
    /// collide.
    pub peer_id: Option<u64>,
}

impl LoroConfig {
    pub fn new(storage_dir: PathBuf) -> Self {
        let storage_dir = std::fs::canonicalize(&storage_dir).unwrap_or(storage_dir);
        Self {
            storage_dir,
            peer_id: None,
        }
    }

    pub fn with_peer_id(mut self, peer_id: Option<u64>) -> Self {
        self.peer_id = peer_id;
        self
    }
}

/// ServiceModule for standalone Loro CRDT support
///
/// Registers Loro-specific services in the DI container without requiring
/// OrgMode. When both OrgMode and Loro are enabled, OrgMode's DI should detect
/// that LoroBlockOperations is already registered and use it instead of
/// creating its own.
pub struct LoroModule;

impl Module for LoroModule {
    // arch-gap: PN-DI-READS
    fn configure(&self, injector: &Injector) -> std::result::Result<(), fluxdi::Error> {
        info!("[LoroModule] register_services called");

        // Register LoroDocumentStore
        injector.provide::<LoroDocumentStore>(Provider::root(|resolver| {
            let config = resolver.resolve::<LoroConfig>();
            let bus = resolver.resolve::<Arc<holon_conditions::ConditionBus>>();
            // Before the store can hand out a document: a pair killed between
            // its two renames left the global document in the staging or the
            // archive directory, and opening the store first would create an
            // empty one and save over the pair.
            holon_loro::pairing_swap::complete_interrupted_swap(&config.storage_dir)
                .expect("[LoroModule] finishing an interrupted pairing swap");
            Shared::new(
                LoroDocumentStore::new(config.storage_dir.clone())
                    .with_peer_id(config.peer_id)
                    .with_clock(resolver.resolve::<holon_api::InjectedClock>().0.clone())
                    .with_condition_bus((*bus).clone()),
            )
        }));

        // Register LoroBlocksDataSource
        injector.provide::<LoroBlocksDataSource>(Provider::root(|resolver| {
            let doc_store = resolver.resolve::<LoroDocumentStore>();
            Shared::new(LoroBlocksDataSource::new(
                Arc::new(RwLock::new((*doc_store).clone())),
                resolver.resolve::<holon_api::InjectedClock>().0.clone(),
            ))
        }));

        // Register LoroBlockOperations. When the subtree-share machinery is
        // compiled in, thread the `SharedTreeSyncManager` (the
        // `SharedTreeStore`) into the block-ops write path so writes to blocks
        // that were pruned into a shared subtree doc route there instead of
        // silently no-op-ing on the global doc (B3: mount-aware write routing).
        // The manager provider is registered by `register_subtree_share` in
        // this same `configure`; both are lazy factories, so registration order
        // within `configure` is moot.
        injector.provide::<LoroBlockOperations>(Provider::root(|resolver| {
            let doc_store = resolver.resolve::<LoroDocumentStore>();
            let bus = resolver.resolve::<Arc<holon_conditions::ConditionBus>>();
            let ops = LoroBlockOperations::new(
                Arc::new(RwLock::new((*doc_store).clone())),
                resolver.resolve::<holon_api::InjectedClock>().0.clone(),
            )
            .with_condition_bus((*bus).clone());
            #[cfg(all(
                feature = "iroh-sync",
                not(all(target_arch = "wasm32", target_os = "unknown"))
            ))]
            let ops = {
                use holon_loro::iroh_sync_adapter::SharedTreeSyncManager;
                use holon_loro::shared_tree::SharedTreeStore;
                let manager = resolver.resolve::<Arc<SharedTreeSyncManager>>();
                ops.with_shared_trees((*manager).clone() as Arc<dyn SharedTreeStore>)
            };
            Shared::new(ops)
        }));
        injector.provide::<dyn holon_core::WriteAuthorityReads>(Provider::root(|resolver| {
            resolver.resolve::<LoroBlockOperations>() as Arc<dyn holon_core::WriteAuthorityReads>
        }));
        injector.provide::<dyn holon_core::TypeWriteAuthority>(Provider::root_async(
            |resolver| async move {
                let doc_store = resolver.resolve::<LoroDocumentStore>();
                let collab = doc_store
                    .get_doc(DocScope::Global)
                    .await
                    .expect("LoroDocumentStore::get_doc(Global) failed for TypeWriteAuthority");
                let db = resolver
                    .resolve::<dyn holon::di::DbHandleProvider>()
                    .handle();
                Arc::new(
                    holon_loro::loro_entity_operations::LoroTypeWriteAuthority::new(
                        collab,
                        Some(Arc::new(
                            holon::core::type_declaration::SqlTypeWriteAuthority(
                                db,
                                resolver.resolve::<holon_api::InjectedClock>().0.clone(),
                            ),
                        )),
                    ),
                ) as Arc<dyn holon_core::TypeWriteAuthority>
            },
        ));

        // Register a Loro-aware `BlockCellRegistry`. `SqlBlockOperations`
        // consumes this so chord-time `split_block` / `join_block` reads
        // the live `content_raw` `LoroText` through `Cell<String>` rather
        // than the SQL `block.content` projection — closing the
        // typed-text-discarded race documented in
        // `devlog/2026-05-08-154449-split-block-discards-pending-edits.md`.
        // Only registered when LoroModule is loaded; SqlOnly mode wires
        // `BlockCellRegistry::sql_only()` in `event_infra_module.rs`.
        injector.provide::<holon_loro::block_cell_registry::BlockCellRegistry>(
            Provider::root_async(|resolver| async move {
                let doc_store = resolver.resolve::<LoroDocumentStore>();
                let collab = doc_store
                    .get_doc(DocScope::Global)
                    .await
                    .expect("LoroDocumentStore::get_doc(Global) failed for BlockCellRegistry");
                let layout = doc_store
                    .get_doc(DocScope::Layout)
                    .await
                    .expect("LoroDocumentStore::get_doc(Layout) failed for BlockCellRegistry");
                // A content cell writes the block's `LoroText` directly, so it
                // carries the dispatcher's write-tier decision (Model.md
                // invariant 4); a root without one fails here.
                let write_tier = resolver
                    .resolve_async::<dyn holon_core::WriteTierAuthority>()
                    .await;
                let mut registry = holon_loro::block_cell_registry::BlockCellRegistry::with_loro(
                    collab,
                    layout,
                    write_tier,
                    resolver.resolve::<holon_api::InjectedClock>().0.clone(),
                )
                .with_text_undo_arming((*doc_store).clone(), tokio::runtime::Handle::current());
                #[cfg(all(
                    feature = "iroh-sync",
                    not(all(target_arch = "wasm32", target_os = "unknown"))
                ))]
                {
                    use holon_loro::iroh_sync_adapter::SharedTreeSyncManager;
                    use holon_loro::shared_tree::SharedTreeStore;
                    let manager = resolver.resolve::<Arc<SharedTreeSyncManager>>();
                    registry =
                        registry.with_shared_trees((*manager).clone() as Arc<dyn SharedTreeStore>);
                }
                // A keystroke the doc's write lock refuses is a lost edit, and
                // the frontends only log the error. The cell discloses it
                // instead — resolved non-optionally, so a root that stops
                // providing the bus fails here rather than silently shipping
                // an editor that loses keystrokes in silence.
                let bus = resolver
                    .resolve_async::<Arc<holon_conditions::ConditionBus>>()
                    .await;
                registry = registry.with_condition_bus((*bus).clone());
                Shared::new(registry)
            }),
        );

        // Loro is the source of truth for block CRUD. `LoroBlockOperations`
        // (registered above as a concrete type) is wired into the UI command
        // path by `OrgModeModule` (`holon-orgmode/src/di.rs`): when Loro is
        // enabled it becomes the block CRUD `OperationProvider`, so set_field /
        // create / update / delete land in the Loro doc. `LoroSyncController`
        // then projects each Loro change to the SQL `block_raw` table (a pure
        // projection — there is no SQL→Loro mirror). `CacheBlockReader` reads
        // the resulting `QueryableCache`, which stays consistent because it is
        // fed from that same projection. In SqlOnly mode (no LoroModule) the
        // generic `SqlOperationProvider` owns block CRUD and SQL is authority.

        // Wire up `LoroSyncController` — the bidirectional bridge between
        // the Loro doc and the abstract command/event bus. Registered as a
        // root factory to defer execution until DI resolution. The handle
        // owns the Loro subscription and the background task; keeping this
        // value in DI keeps both alive.
        // The downstream Loro→SQL projection (consolidator → SQL sink
        // convergent feed) as a SHARED, standalone DI service. Built
        // independently of the controller's run-loop task so org's initial scan
        // can drive it (via `DownstreamProjection::flush`) WITHOUT resolving
        // the controller handle — that handle's factory runs `seed` +
        // `controller.start()`, which is gated post-scan. The controller
        // resolves the SAME instance, so the run loop and org's flush advance
        // one `last_synced` watermark and serialize on the projection's lock.
        // `last_synced` loads from the sidecar (last session's frontier);
        // Loro's persisted snapshot is the startup source of truth, so the diff
        // is bounded to this session's changes.
        injector.provide::<CommitClock>(Provider::root(|_| Shared::new(CommitClock::new())));
        injector.provide::<ViewEngine>(Provider::root(|resolver| {
            let clock = resolver.resolve::<CommitClock>();
            let bus = resolver.resolve::<Arc<holon_conditions::ConditionBus>>();
            Shared::new(ViewEngine::start(clock, raise_on((*bus).clone())))
        }));

        injector.provide::<holon_loro::loro_sync_controller::LoroProjection>(
            Provider::root_async(|resolver| async move {
                let config = resolver.resolve::<LoroConfig>();
                let doc_store = resolver.resolve::<LoroDocumentStore>();
                let db_handle_provider = resolver.resolve::<dyn holon::di::DbHandleProvider>();
                let db_handle = db_handle_provider.handle();
                let command_bus = block_sql_write_provider(
                    db_handle.clone(),
                    resolver.resolve::<holon_api::InjectedClock>().0.clone(),
                );
                let sink_reader: Arc<dyn holon_loro::SinkReader> =
                    Arc::new(holon::storage::TursoSinkReader::new(db_handle.clone()));
                let doc_store_arc = Arc::new(RwLock::new((*doc_store).clone()));
                let read_model =
                    resolver.resolve::<Arc<holon_api::block_read_model::BlockReadModel>>();
                let degraded =
                    resolver.resolve::<Arc<holon_conditions::condition_bus::ConditionBus>>();
                let entity_sink = Arc::new(crate::typed_entity_sink::SqlTypedEntitySink::new(
                    db_handle.clone(),
                    resolver
                        .resolve_async::<holon_profiles::TypeRegistry>()
                        .await,
                    resolver.resolve::<holon_api::InjectedClock>().0.clone(),
                ));
                let projection = holon_loro::loro_sync_controller::LoroProjection::from_storage(
                    doc_store_arc,
                    command_bus,
                    sink_reader,
                    &config.storage_dir,
                    (*read_model).clone(),
                    (*degraded).clone(),
                    resolver.resolve::<CommitClock>(),
                    resolver.resolve::<ViewEngine>(),
                )
                .unwrap_or_else(|e| panic!("[LoroModule] build the Loro projection: {e:#}"))
                .with_entity_sink(entity_sink);
                #[cfg(all(
                    feature = "iroh-sync",
                    not(all(target_arch = "wasm32", target_os = "unknown"))
                ))]
                let projection = {
                    use holon_loro::iroh_sync_adapter::SharedTreeSyncManager;
                    use holon_loro::shared_tree::SharedTreeStore;
                    let manager = resolver.resolve::<Arc<SharedTreeSyncManager>>();
                    projection.with_shared_trees((*manager).clone() as Arc<dyn SharedTreeStore>)
                };
                // The incremental input leg must exist before the org initial
                // scan starts flushing this projection: the scan resolves it as
                // `dyn DownstreamProjection` and drives one flush per file,
                // while the controller that used to register the subscriptions
                // is gated until the scan finishes. Registering there left
                // every scan flush on the full-document walk.
                projection
                    .install_doc_subscriptions()
                    .await
                    .expect("[LoroModule] install Loro doc subscriptions for the projection");
                resolver.resolve_async::<DbReady<NavigationTables>>().await;
                FocusRootsFeed::listen(
                    &db_handle_provider.handle(),
                    resolver.resolve::<CommitClock>(),
                    resolver.resolve::<ViewEngine>(),
                )
                .await
                .unwrap_or_else(|e| panic!("[LoroModule] feed the view engine focus_roots: {e:#}"));
                Shared::new(projection)
            })
            .with_dependency::<DbReady<NavigationTables>>(),
        );

        injector.provide::<dyn holon_core::DownstreamProjection>(Provider::root_async(
            |resolver| async move {
                let projection = resolver
                    .resolve_async::<holon_loro::loro_sync_controller::LoroProjection>()
                    .await;
                projection as Arc<dyn holon_core::DownstreamProjection>
            },
        ));

        // Load the persisted shared subtrees locally, once per boot; the
        // device-key net starts their network legs once the key is read.
        injector.provide::<holon_filesystem::SharesRehydrated>(Provider::root_async(
            |resolver| async move {
                #[cfg(all(
                    feature = "iroh-sync",
                    not(all(target_arch = "wasm32", target_os = "unknown"))
                ))]
                {
                    use holon_loro::loro_share_backend::LoroShareBackend;
                    use holon_loro::loro_share_backend::rehydrate_shared_trees;
                    let backend = resolver.resolve_async::<Arc<LoroShareBackend>>().await;
                    let collab = resolver
                        .resolve::<LoroDocumentStore>()
                        .get_doc(DocScope::Global)
                        .await
                        .expect("[LoroModule] get_doc(Global) for share rehydration");
                    // Lock-exempt for now: `rehydrate_shared_trees` is async,
                    // so it cannot run inside the doc's synchronous read guard.
                    // It runs once at boot before write-back and the sync
                    // controller start, with no concurrent writer — sealing it
                    // needs the function split into guarded reads around its
                    // awaits (follow-up). ALLOW(loro_doc_escape): async
                    // consumer, boot-only, no concurrent writer.
                    let doc_arc = collab.doc();
                    let doc = &*doc_arc;
                    // Resolving the net starts the device-key load off this
                    // path.
                    let key_net = resolver.resolve::<Arc<crate::device_key_net::DeviceKeyNet>>();
                    if let Some(hold) = resolver
                        .optional_resolve_async::<crate::ShareRehydrationHold>()
                        .await
                    {
                        hold.pass().await;
                    }
                    match tracing::Instrument::instrument(
                        rehydrate_shared_trees(&backend, doc),
                        tracing::info_span!("share_rehydration"),
                    )
                    .await
                    {
                        Ok(loaded) => {
                            info!("[LoroModule] rehydrated {} shared subtree(s)", loaded.len());
                            key_net.shares_loaded((*backend).clone(), loaded);
                        }
                        Err(e) => {
                            error!("[LoroModule] rehydrate_shared_trees failed: {e:#}")
                        }
                    }
                }
                Shared::new(holon_filesystem::SharesRehydrated)
            },
        ));

        tracing::info!(
            "[LoroModule] STAGE 1: registering LoroSyncControllerHandle provider (pre-provide \
             call)"
        );
        injector.provide::<LoroSyncControllerHandle>(Provider::root_async(|resolver| async move {
            tracing::info!(
                "[LoroModule] STAGE 2: LoroSyncControllerHandle factory body started (inside \
                 async closure)"
            );
            info!("[LoroModule] LoroSyncControllerHandle factory: entering");
            let doc_store = resolver.resolve::<LoroDocumentStore>();
            tracing::info!("[LoroModule] STAGE 3: upstream deps resolved");
            info!("[LoroModule] LoroSyncControllerHandle factory: upstream deps resolved");

            // The Loro controller writes to the persistent block store
            // through an `OperationProvider`. We construct a dedicated
            // `SqlOperationProvider` instance for it — equivalent to the
            // one OrgMode uses, but independent so the two directions
            // can run in parallel without coupling.
            // The downstream Loro→SQL projection is a shared standalone service
            // (registered above). Resolve the SAME instance org's scan flushes,
            // so the controller's run loop and org's flush advance one
            // `last_synced` watermark and serialize on the projection's lock.
            let projection = resolver
                .resolve_async::<holon_loro::loro_sync_controller::LoroProjection>()
                .await;
            tracing::info!("[LoroModule] STAGE 3e: shared projection resolved");

            let doc_store_arc = Arc::new(RwLock::new((*doc_store).clone()));
            tracing::info!("[LoroModule] STAGE 3f: doc_store_arc built");

            // Loro is NOT seeded from the persistent (Turso) store. The bundled
            // Org assets are the seed source: they reach Loro directly via
            // intents (`BlockOrdering::create_in_tree`) — `Journals.org`
            // through the file watcher's `on_file_changed`, the `index.org`
            // layout + `__default__` page through
            // `FrontendSession::seed_default_layout`. SQL (`block_raw`) is a
            // pure projection of Loro. There is no SQL→Loro direction (the
            // Turso-seed + runtime mirror are removed).

            // Move a pre-split vault's layout subtree out of the replicated
            // global doc and into the device-local layout doc. Runs before the
            // watermark advance so the projection's first pass already sees the
            // final placement.
            {
                let store = doc_store_arc.read().await;
                let moved = holon_loro::layout_migration::migrate_layout_out_of_global(
                    &store,
                    resolver.resolve::<holon_api::InjectedClock>().0.clone(),
                )
                .await
                .expect("[LoroModule] layout migration");
                if moved > 0 {
                    info!(
                        "[LoroModule] moved {moved} layout block(s) out of the replicated global \
                         doc into the device-local layout doc"
                    );
                }
            }

            // A pair whose re-import never ran leaves the owner's store in
            // place and this device's own content only in the archive. Finish
            // it here, where the block-ordering authority the re-import writes
            // through exists, and before the watermark advance, so the blocks
            // it writes reach SQL.
            #[cfg(all(
                feature = "iroh-sync",
                not(all(target_arch = "wasm32", target_os = "unknown"))
            ))]
            {
                let store_dir = {
                    let store = doc_store_arc.read().await;
                    store.storage_dir().to_path_buf()
                };
                if let Some(marker) = holon_loro::pairing_swap::read_marker(&store_dir)
                    .expect("[LoroModule] reading the pairing marker")
                {
                    let pairing = resolver
                        .resolve_async::<Arc<holon_loro::device_pairing_op::DevicePairing>>()
                        .await;
                    let done = pairing
                        .complete_interrupted_pairing(&marker)
                        .await
                        .expect("[LoroModule] finishing an interrupted pairing re-import");
                    match done {
                        holon_loro::device_pairing_op::PairingCompletion::Completed(done) => {
                            info!(
                                "[LoroModule] finished an interrupted pair to {}: re-imported {} \
                                 block(s), {} kept as a conflict copy",
                                marker.owner, done.blocks, done.conflict_copies
                            );
                        }
                        // Boots without them (D94.a): the archive keeps every
                        // one, the marker keeps the retry, and the user has a
                        // banner naming both.
                        holon_loro::device_pairing_op::PairingCompletion::Deferred {
                            orphans,
                            archive,
                        } => {
                            tracing::warn!(
                                "[LoroModule] the pair to {} left {} block(s) in {} that the \
                                 owner's store has no parent for: {}",
                                marker.owner,
                                orphans.len(),
                                archive.display(),
                                orphans.join(", ")
                            );
                        }
                    }
                }
            }

            // Advance the shared projection watermark to the current frontiers
            // so the controller's first reconcile starts from the loaded doc
            // state.
            {
                let frontiers = {
                    let store = doc_store_arc.read().await;
                    let collab = store
                        .get_doc(DocScope::Global)
                        .await
                        .expect("[LoroModule] get_doc(Global) for watermark advance");
                    collab
                        .with_read(|doc| Ok(doc.oplog_frontiers()))
                        .expect("[LoroModule] read global doc for watermark advance")
                };
                projection.set_boot_watermark(frontiers);
            }

            // Arm the projection's DELETE pass now that the seed has mirrored
            // every persistent-store block (including the raw-inserted seed
            // layout) into Loro. Until this point the org initial scan may have
            // flushed the projection with Loro not yet holding the seed layout;
            // an unarmed projection withholds deletes so those SQL-only seed
            // rows (journals / root-layout / sidebar) are not spuriously
            // deleted before the seed reconciles them. See
            // `LoroProjection::arm`.
            projection.arm();

            // The controller's first pass needs a consistent share registry.
            resolver
                .resolve_async::<holon_filesystem::SharesRehydrated>()
                .await;

            // The projection's disclosure channel: a Loro→SQL reconcile that
            // will not converge leaves the UI reading stale rows, so it becomes
            // a banner rather than a log line.
            let degraded = resolver.resolve::<Arc<holon_conditions::condition_bus::ConditionBus>>();
            let timings = resolver.resolve::<holon_api::InjectedTimings>().0.clone();
            let controller = LoroSyncController::new(projection, (*degraded).clone(), timings);

            // Phase 4: resolve the shared convergent block feed (built once in
            // `EventInfraModule` as `BlockFeed`, available in both modes) and
            // hand it to the controller, which holds it to keep the CDC actor
            // alive. The same feed drives `block_link` via the link indexer —
            // one feed, many sinks (Phase 4b).
            let block_live = resolver
                .resolve_async::<holon_api::live_data::BlockFeed>()
                .await
                .0
                .clone();

            // Boot ordering: hold the reconcile loop until the org initial
            // scan has released the write path. `SyncGate` is opened by
            // `post_ready` on EVERY scan-completion path (success, per-file
            // degradation, fail-loud stall), so the loop always eventually
            // runs. Required, not optional: the only wiring that registers
            // LoroModule registers the gate alongside it, so a missing gate is
            // a wiring bug and must not degrade into an ungated projector.
            let gate = resolver.resolve::<holon_core::SyncGate>();

            let shutdown = resolver
                .resolve_async::<holon_api::lifecycle::SessionShutdown>()
                .await;

            #[cfg(all(
                feature = "iroh-sync",
                not(all(target_arch = "wasm32", target_os = "unknown"))
            ))]
            spawn_paired_sync(&resolver, &shutdown, gate.watcher());

            match controller.start_gated(block_live, &gate, shutdown).await {
                Ok(handle) => Shared::new(handle),
                Err(e) => {
                    error!("[LoroModule] Failed to start LoroSyncController: {}", e);
                    // Startup failure: return a handle to a controller
                    // that was never started. Tests will catch this via
                    // the error_count accessor on the handle (which
                    // stays at 0 for a dead controller).
                    panic!("LoroSyncController startup failed: {}", e);
                }
            }
        }));

        #[cfg(all(
            feature = "iroh-sync",
            not(all(target_arch = "wasm32", target_os = "unknown"))
        ))]
        register_subtree_share(injector);

        info!("[LoroModule] register_services complete");
        Ok(())
    }
}

/// One condition for the device key files removed from `storage_dir`, one
/// for those that could not be.
#[cfg(all(
    feature = "iroh-sync",
    not(all(target_arch = "wasm32", target_os = "unknown"))
))]
fn disclose_legacy_key_files(
    bus: &holon_conditions::condition_bus::ConditionBus,
    storage_dir: &std::path::Path,
    outcome: holon_loro::device_key_custody::LegacyKeyFiles,
) {
    use holon_conditions::condition_bus::Condition;
    use holon_conditions::condition_bus::ConditionKind;
    let subject = storage_dir.display().to_string();
    if !outcome.removed.is_empty() {
        let files: Vec<String> = outcome
            .removed
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        tracing::warn!(
            "removed the device key files {files:?} unread; this device has a new identity"
        );
        bus.emit(Condition {
            subject: subject.clone(),
            reason: ConditionKind::DeviceKeyFileRemoved { files },
        });
    }
    if !outcome.not_removed.is_empty() {
        let files: Vec<String> = outcome
            .not_removed
            .iter()
            .map(|(p, kind)| format!("{} ({kind})", p.display()))
            .collect();
        tracing::error!("could not remove the device key files {files:?}; they are not read");
        bus.emit(Condition {
            subject,
            reason: ConditionKind::DeviceKeyFileNotRemoved { files },
        });
    }
}

/// The boot goes on without waiting for the sync with the paired devices.
#[cfg(all(
    feature = "iroh-sync",
    not(all(target_arch = "wasm32", target_os = "unknown"))
))]
fn spawn_paired_sync(
    resolver: &Injector,
    shutdown: &holon_api::lifecycle::SessionShutdown,
    scanned: holon_core::SyncGateWatcher,
) {
    use std::panic::AssertUnwindSafe;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;

    use futures::FutureExt;
    use holon_conditions::condition_bus::Condition;
    use holon_conditions::condition_bus::ConditionBus;
    use holon_conditions::condition_bus::ConditionKind;

    let bus = resolver.resolve::<Arc<ConditionBus>>();
    let store = (*resolver.resolve::<LoroDocumentStore>()).clone();
    let store_broken = Arc::new(AtomicBool::new(false));
    let not_started = {
        let bus = (*bus).clone();
        let store_broken = store_broken.clone();
        move |cause: String| {
            tracing::error!("[paired-sync] {cause}");
            bus.emit(Condition {
                subject: holon_loro::container_registry::ROOT_CONTAINER_ID.to_owned(),
                reason: ConditionKind::PairedSyncNotStarted {
                    cause,
                    store_broken: store_broken.load(Ordering::SeqCst),
                },
            });
        }
    };
    let session = crate::paired_sync_engine::run_session(
        store.clone(),
        (*resolver.resolve::<Arc<holon_loro::share_identity::IdentitySlot>>()).clone(),
        (*bus).clone(),
        resolver.resolve::<holon_api::InjectedClock>().0.clone(),
        scanned,
        shutdown.cancelled(),
    );
    let on_panic = not_started.clone();
    shutdown.spawn_disclosing_panic(
        "paired-sync",
        async move {
            let ended = AssertUnwindSafe(session).catch_unwind().await;
            store_broken.store(store.is_broken().await, Ordering::SeqCst);
            match ended {
                Ok(Ok(())) => {}
                Ok(Err(e)) => not_started(format!("{e:#}")),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        },
        move |message| on_panic(message.to_owned()),
    );
}

// arch-gap: PN-DI-READS
#[cfg(all(
    feature = "iroh-sync",
    not(all(target_arch = "wasm32", target_os = "unknown"))
))]
fn register_subtree_share(injector: &Injector) {
    use holon_core::OperationProvider;
    use holon_loro::iroh_sync_adapter::SharedTreeSyncManager;
    use holon_loro::loro_share_backend::LoroShareBackend;
    use holon_loro::share_identity::IdentitySlot;

    use crate::device_key_net::DeviceKeyNet;

    injector.provide::<Arc<SharedTreeSyncManager>>(Provider::root(|_| {
        Shared::new(Arc::new(SharedTreeSyncManager::new()))
    }));
    injector.provide::<Arc<IdentitySlot>>(Provider::root(|_| Shared::new(IdentitySlot::loading())));
    injector.provide::<Arc<DeviceKeyNet>>(Provider::root(|resolver| {
        let config = resolver.resolve::<LoroConfig>();
        let bus = resolver.resolve::<Arc<holon_conditions::condition_bus::ConditionBus>>();
        disclose_legacy_key_files(
            &bus,
            &config.storage_dir,
            holon_loro::device_key_custody::remove_legacy_key_files(&config.storage_dir),
        );
        // Required: the composition root binds it from the session's secrets
        // setting, and a default here would be a second, unconfigured choice.
        let keychain = resolver
            .try_resolve::<holon_secrets::DeviceKeychain>()
            .unwrap_or_else(|e| {
                panic!(
                    "[LoroModule] the device-key net needs a `DeviceKeychain` bound from the \
                     session's secrets setting: {e}"
                )
            })
            .0
            .clone();
        Shared::new(Arc::new(DeviceKeyNet::start(
            holon_loro::device_key_custody::DeviceKeyCustody::for_storage_dir(
                keychain,
                &config.storage_dir,
            ),
            (*resolver.resolve::<Arc<IdentitySlot>>()).clone(),
            (*bus).clone(),
            resolver.resolve::<holon_api::InjectedClock>().0.clone(),
        )))
    }));
    injector.provide_into_set::<dyn OperationProvider>(Provider::root(|resolver| {
        let net = resolver.resolve::<Arc<DeviceKeyNet>>();
        Arc::new(crate::device_key_net::DeviceKeyRemedyProvider::new(
            (*net).clone(),
        )) as Arc<dyn OperationProvider>
    }));
    // `Arc<ConditionBus>` is NOT registered here. Disclosure must exist in
    // every container, not only the Loro one, so holon's core registration
    // owns it.
    injector.provide::<Arc<holon_loro::shared_snapshot_store::SharedSnapshotStore>>(
        Provider::root(|resolver| {
            let config = resolver.resolve::<LoroConfig>();
            let bus = resolver.resolve::<Arc<holon_conditions::condition_bus::ConditionBus>>();
            Shared::new(Arc::new(
                holon_loro::shared_snapshot_store::SharedSnapshotStore::new(
                    config.storage_dir.clone(),
                    (*bus).clone(),
                ),
            ))
        }),
    );

    injector.provide::<Arc<LoroShareBackend>>(Provider::root_async(|resolver| async move {
        let doc_store = resolver.resolve::<LoroDocumentStore>();
        let snapshot_store =
            resolver.resolve::<Arc<holon_loro::shared_snapshot_store::SharedSnapshotStore>>();
        let manager = resolver.resolve::<Arc<SharedTreeSyncManager>>();
        let identity = resolver.resolve::<Arc<IdentitySlot>>();
        let bus = resolver.resolve::<Arc<holon_conditions::condition_bus::ConditionBus>>();
        let store_arc = Arc::new(RwLock::new((*doc_store).clone()));

        // Wire up the `block` SQL provider so mount-node projection into
        // the SQL `block` table works. Same factory as the global
        // projection's — a separate instance over the same `DbHandle`.
        let db_handle_provider = resolver.resolve::<dyn holon::di::DbHandleProvider>();
        let sql_ops = block_sql_write_provider(
            db_handle_provider.handle(),
            resolver.resolve::<holon_api::InjectedClock>().0.clone(),
        );

        // The global Loro→SQL projection (same instance `LoroSyncController`
        // drives). `share_subtree` flushes it after pruning so the global
        // pass over the prune is applied to SQL before the sharer re-projects
        // the shared subtree under the mount, and the share's writes land last.
        let downstream_projection = resolver
            .resolve_async::<dyn holon_core::DownstreamProjection>()
            .await;

        // `LoroShareBackend::new_with_sql` returns `Arc<Self>` because its
        // internal `self_weak` is populated via `Arc::new_cyclic` — the
        // Arc has to exist to carry the Weak. Callers store the Arc as-is.
        // The share secrets — the per-share capability that gates the
        // advertiser's roster, and the owner key that signs the roster
        // sidecar — live in the store the session's secrets setting chose.
        // Required: the composition root binds them, so an unbound container
        // is a wiring fault, never a reason to pick a keychain here.
        // Every credential call goes through the share-credential net, which
        // runs it off the async worker and discloses a wait on the keychain.
        let credentials = holon_core::resolve_bound_async::<
            holon_loro::share_credentials::ShareCredentials,
        >(&resolver, "[LoroModule] share backend credentials")
        .await;
        let credentials: Arc<dyn holon_loro::share_credentials::ShareCredentialPort> =
            Arc::new(crate::share_credential_net::ShareCredentialNet::start(
                credentials,
                (*bus).clone(),
                crate::share_credential_net::KEYCHAIN_SLOW,
            ));

        // The write-tier authority for imported blocks. The share projection
        // legs write straight to `sql_ops`, bypassing the dispatcher's
        // `OpOrigin::Sync` branch, so they consult the same authority
        // themselves. Required (SEC-bound.a): a composition without a format
        // registry binds `NoReadOnlyDocuments`, so there is no absence to
        // import blocks past.
        let write_tier = Some(
            holon_core::resolve_bound_async::<dyn holon_core::WriteTierAuthority>(
                &resolver,
                "[LoroModule] share backend write-tier gate",
            )
            .await,
        );

        Shared::new(LoroShareBackend::new_with_sql(
            store_arc,
            (*snapshot_store).clone(),
            (*manager).clone(),
            (*identity).clone(),
            (*bus).clone(),
            credentials,
            Some(sql_ops),
            Some(downstream_projection),
            write_tier,
        ))
    }));

    injector.provide_into_set::<dyn OperationProvider>(Provider::root_async(
        |resolver| async move {
            let backend = resolver.resolve_async::<Arc<LoroShareBackend>>().await;
            (*backend).clone() as Arc<dyn OperationProvider>
        },
    ));

    // Whole-store pairing. Shares the identity with the subtree shares above:
    // one endpoint per device, so a paired peer and a share peer are the same
    // QUIC identity to every acceptor roster.
    // The re-import leg writes through the SHARED `BlockOrdering`: a
    // second ordering built here would be a Loro-blind writer.
    injector.provide::<Arc<holon_loro::device_pairing_op::DevicePairing>>(Provider::root_async(
        |resolver| async move {
            let doc_store = resolver.resolve::<LoroDocumentStore>();
            let identity = resolver.resolve::<Arc<IdentitySlot>>();
            let bus = resolver.resolve::<Arc<holon_conditions::condition_bus::ConditionBus>>();
            let ordering = resolver.resolve_async::<dyn BlockOrdering>().await;
            let projection = resolver
                .resolve_async::<dyn holon_core::DownstreamProjection>()
                .await;
            // The third import seam's write-tier authority. The re-import
            // writes through `BlockOrdering`, bypassing the dispatcher's gate,
            // so it asks the same authority itself. Every container binds one,
            // the explicit no-op included.
            let write_tier = holon_core::resolve_bound_async::<dyn holon_core::WriteTierAuthority>(
                &resolver,
                "[LoroModule] device-pairing write-tier gate",
            )
            .await;
            Shared::new(Arc::new(holon_loro::device_pairing_op::DevicePairing::new(
                (*doc_store).clone(),
                (*identity).clone(),
                ordering,
                projection,
                Some(write_tier),
                (*bus).clone(),
            )))
        },
    ));
    injector.provide_into_set::<dyn OperationProvider>(Provider::root_async(
        |resolver| async move {
            let pairing = resolver
                .resolve_async::<Arc<holon_loro::device_pairing_op::DevicePairing>>()
                .await;
            (*pairing).clone() as Arc<dyn OperationProvider>
        },
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[should_panic(expected = "WriteTierAuthority")]
    async fn the_cell_registry_cannot_be_resolved_without_a_write_tier_authority() {
        let dir = tempfile::tempdir().unwrap();
        let injector = Injector::root();
        injector.provide::<LoroConfig>(Provider::root(move |_| {
            Shared::new(LoroConfig::new(dir.path().to_path_buf()))
        }));
        injector.provide::<Arc<holon_conditions::ConditionBus>>(Provider::root(|_| {
            Shared::new(Arc::new(holon_conditions::ConditionBus::new()))
        }));
        injector.provide::<holon_api::InjectedClock>(Provider::root(|_| {
            Shared::new(holon_api::InjectedClock(Arc::new(holon_api::SystemClock)))
        }));
        LoroModule.configure(&injector).unwrap();
        injector
            .resolve_async::<holon_loro::block_cell_registry::BlockCellRegistry>()
            .await;
    }

    /// The two production paths that build a `LoroDocumentStore` from the
    /// container's ports.
    #[derive(Debug, Clone, Copy)]
    enum StoreWiring {
        Module,
        ReadStack,
    }

    fn undecodable_store_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path()
                .join(holon_loro::loro_document_store::GLOBAL_SNAPSHOT_NAME),
            b"not loro",
        )
        .unwrap();
        dir
    }

    fn set_aside_name(dir: &std::path::Path) -> String {
        let prefix = format!(
            "{}.undecodable-",
            holon_loro::loro_document_store::GLOBAL_SNAPSHOT_NAME
        );
        let names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(&prefix))
            .collect();
        assert_eq!(
            names.len(),
            1,
            "one set-aside snapshot in {dir:?}: {names:?}"
        );
        names.into_iter().next().unwrap()
    }

    /// Opens an undecodable global snapshot through `wiring` with the given
    /// ports; returns the set-aside file name, the bus and the doc's peer id.
    async fn open_through(
        wiring: StoreWiring,
        at_millis: i64,
        peer_id: u64,
    ) -> (String, Arc<holon_conditions::ConditionBus>, u64) {
        let dir = undecodable_store_dir();
        let injector = Injector::root();
        let bus = Arc::new(holon_conditions::ConditionBus::new());
        let provided_bus = bus.clone();
        injector.provide::<Arc<holon_conditions::ConditionBus>>(Provider::root(move |_| {
            Shared::new(provided_bus.clone())
        }));
        injector.provide::<holon_api::InjectedClock>(Provider::root(move |_| {
            Shared::new(holon_api::InjectedClock(Arc::new(
                holon_api::TestClock::new(at_millis),
            )))
        }));
        let doc = match wiring {
            StoreWiring::Module => {
                let config = LoroConfig::new(dir.path().to_path_buf()).with_peer_id(Some(peer_id));
                injector
                    .provide::<LoroConfig>(Provider::root(move |_| Shared::new(config.clone())));
                LoroModule.configure(&injector).unwrap();
                injector
                    .resolve::<LoroDocumentStore>()
                    .get_doc(DocScope::Global)
                    .await
            }
            StoreWiring::ReadStack => {
                let store = crate::loro_block_query_source::register_loro_read_stack(
                    &injector,
                    dir.path().to_path_buf(),
                )
                .await;
                store.read().await.get_doc(DocScope::Global).await
            }
        }
        .expect("an undecodable snapshot is set aside, not an error");
        (set_aside_name(dir.path()), bus, doc.peer_id())
    }

    /// The name a store given the clock directly stamps; holon-loro's own
    /// property pins that name against the calendar.
    async fn reference_set_aside_name(at_millis: i64) -> String {
        let dir = undecodable_store_dir();
        LoroDocumentStore::new(dir.path().to_path_buf())
            .with_clock(Arc::new(holon_api::TestClock::new(at_millis)))
            .get_doc(DocScope::Global)
            .await
            .unwrap();
        set_aside_name(dir.path())
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig {
            cases: 24,
            failure_persistence: None,
            ..proptest::prelude::ProptestConfig::default()
        })]

        /// A store built by the container runs on the container's clock, bus
        /// and peer id, not on the builder's defaults (wall clock, no bus,
        /// random peer).
        #[test]
        fn the_container_store_runs_on_the_injected_ports(
            wiring in proptest::prop_oneof![
                proptest::strategy::Just(StoreWiring::Module),
                proptest::strategy::Just(StoreWiring::ReadStack),
            ],
            at_millis in 0i64..4_102_444_800_000,
            peer_id in 0u64..u64::MAX,
        ) {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let ((name, bus, doc_peer), expected_name) = rt.block_on(async {
                (
                    open_through(wiring, at_millis, peer_id).await,
                    reference_set_aside_name(at_millis).await,
                )
            });
            proptest::prop_assert_eq!(name, expected_name, "clock of {:?}", wiring);
            let disclosed = bus.current().iter().any(|c| {
                matches!(
                    c.reason,
                    holon_conditions::ConditionKind::LoroSnapshotSetAside { .. }
                )
            });
            proptest::prop_assert!(disclosed, "the set-aside reaches the bus of {:?}", wiring);
            // The read stack takes no session config, so it has no peer id port.
            if let StoreWiring::Module = wiring {
                proptest::prop_assert_eq!(doc_peer, peer_id);
            }
        }
    }
}
