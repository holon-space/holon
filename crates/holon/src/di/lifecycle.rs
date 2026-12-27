//! App lifecycle functions: creating and initializing BackendEngine via DI.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use fluxdi::Injector;
use fluxdi::Module;
pub use holon_api::capability::StorageSelector;
use holon_core::storage::types::DatabaseOpenFailure;
use holon_core::storage::types::StorageError;
use holon_turso::db_open::OpenFailed;
use holon_turso::db_open::OpenOutcome;
use holon_turso::db_open::WhenHeld;
use tokio::sync::RwLock;
use tracing::Instrument as _;

use super::STARTUP_QUERIES;
use super::registration::register_core_services_no_turso;
use super::registration::register_core_services_with_backend;
use crate::api::backend_engine::BackendEngine;
use crate::storage::turso::TursoBackend;

/// What the database file is to this session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseRole {
    /// It holds the only durable copy of the data, so the boot waits for it.
    DurableStore,
    /// It projects the CRDT store, so the boot runs on an in-memory projection
    /// when another process holds it.
    Projection,
}

impl DatabaseRole {
    pub fn for_crdt_enabled(crdt_enabled: bool) -> Self {
        match crdt_enabled {
            true => Self::Projection,
            false => Self::DurableStore,
        }
    }
}

/// How often the session looks whether a held database is free again.
const HELD_PROBE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
const DATABASE_SUBJECT: &str = "database";

fn is_held(failed: &OpenFailed) -> bool {
    matches!(
        failed.error,
        StorageError::DatabaseUnopenable {
            failure: DatabaseOpenFailure::Locked,
            ..
        }
    )
}

fn database_held(
    path: &std::path::Path,
    hold: holon_conditions::DatabaseHold,
) -> holon_conditions::Condition {
    holon_conditions::Condition {
        subject: DATABASE_SUBJECT.to_string(),
        reason: holon_conditions::ConditionKind::DatabaseHeld {
            path: path.display().to_string(),
            hold,
        },
    }
}

/// Opens an in-memory projection in place of the held file at `db_path`,
/// discloses it, and watches the file until it is free.
fn project_in_memory_while_held(
    injector: &Injector,
    db_path: PathBuf,
    conditions: &Arc<holon_conditions::ConditionBus>,
) -> Result<(Arc<turso_core::Database>, OpenOutcome, PathBuf)> {
    tracing::warn!(
        "[DI] Another process holds {}; projecting into an in-memory database",
        db_path.display()
    );
    conditions.emit(database_held(
        &db_path,
        holon_conditions::DatabaseHold::Held,
    ));
    let memory = PathBuf::from(":memory:");
    let (db, outcome) = TursoBackend::open_database_reporting_outcome(&memory)
        .context("Failed to open the in-memory database for a held database file")?;

    let shutdown = injector.resolve::<holon_api::lifecycle::SessionShutdown>();
    let cancelled = shutdown.token();
    let conditions = conditions.clone();
    shutdown.spawn("database-held-probe", async move {
        loop {
            tokio::select! {
                _ = cancelled.cancelled() => return,
                _ = tokio::time::sleep(HELD_PROBE_INTERVAL) => {}
            }
            match holon_turso::db_open::is_held(&db_path) {
                Ok(true) => {}
                Ok(false) => {
                    conditions.emit(database_held(
                        &db_path,
                        holon_conditions::DatabaseHold::Released,
                    ));
                    return;
                }
                Err(error) => {
                    tracing::error!(
                        "[DI] Probing the held database {} failed, so the session stops \
                         watching it: {error}",
                        db_path.display()
                    );
                    let held = database_held(&db_path, holon_conditions::DatabaseHold::Held);
                    conditions.clear(&held.condition_key());
                    conditions.emit(holon_conditions::Condition {
                        subject: DATABASE_SUBJECT.to_string(),
                        reason: holon_conditions::ConditionKind::DatabaseWatchStopped {
                            path: db_path.display().to_string(),
                            error: error.to_string(),
                        },
                    });
                    return;
                }
            }
        }
    });
    Ok((db, outcome, memory))
}

/// Pre-create materialized views for startup queries.
///
/// Call this during initialization, AFTER schema modules have been initialized
/// via DI but BEFORE file watching or data sync starts.
///
/// This function is idempotent - safe to call multiple times.
/// Views that already exist are skipped.
#[tracing::instrument(skip(engine, additional_queries), name = "di.preload_startup_views")]
pub async fn preload_startup_views(
    engine: &BackendEngine,
    additional_queries: Option<&[&str]>,
) -> Result<()> {
    tracing::debug!(
        "[DI] preload_startup_views: starting with {} common queries",
        STARTUP_QUERIES.len()
    );

    let compiled: Vec<String> = STARTUP_QUERIES
        .iter()
        .map(|prql| {
            engine
                .compile_to_sql(prql, holon_api::QueryLanguage::HolonPrql)
                .with_context(|| format!("Failed to compile startup PRQL query: {prql}"))
        })
        .collect::<Result<Vec<String>>>()?;
    let compiled_refs: Vec<&str> = compiled.iter().map(|s| s.as_str()).collect();
    engine.preload_views(&compiled_refs).await?;

    if let Some(queries) = additional_queries {
        tracing::debug!(
            "[DI] preload_startup_views: preloading {} additional queries",
            queries.len()
        );
        engine.preload_views(queries).await?;
    }

    engine
        .preload_keyed_watch_views()
        .await
        .context("Failed to preload the shared watch views")?;

    tracing::debug!("[DI] preload_startup_views: completed");
    Ok(())
}

/// Open database, create backend, register core services on the injector.
///
/// This is the sync portion of DI setup — suitable for use in
/// `Module::configure()`. Schema initialization happens lazily via `DbReady<*>`
/// providers.
///
/// `storage` selects the substrate: `Turso` opens a `TursoBackend` and
/// registers the full Turso core; `LoroMemory` skips Turso entirely (no
/// connection, no schema/matview registration) and registers only the
/// Turso-free core — the caller's `setup_fn` then registers the Loro adapter +
/// its `BlockQuerySource`.
#[tracing::instrument(skip_all, name = "di.open_and_register_core")]
pub fn open_and_register_core(
    injector: &Injector,
    db_path: PathBuf,
    storage: StorageSelector,
    role: DatabaseRole,
    conditions: Arc<holon_conditions::ConditionBus>,
    timings: Arc<holon_api::Timings>,
    clock: Arc<dyn holon_api::Clock>,
) -> Result<()> {
    let injected_timings = holon_api::InjectedTimings(timings.clone());
    injector.provide::<holon_api::InjectedTimings>(fluxdi::Provider::root(move |_| {
        fluxdi::Shared::new(injected_timings.clone())
    }));
    let injected_clock = holon_api::InjectedClock(clock.clone());
    injector.provide::<holon_api::InjectedClock>(fluxdi::Provider::root(move |_| {
        fluxdi::Shared::new(injected_clock.clone())
    }));
    // Registered before the storage substrate so no wiring can spawn
    // session-scoped work without a shutdown to register it against.
    injector.provide::<holon_api::lifecycle::SessionShutdown>(fluxdi::Provider::root(|_| {
        fluxdi::Shared::new(holon_api::lifecycle::SessionShutdown::new())
    }));

    // The substrate this container was built for, as a value. Teardown asks
    // this rather than inferring "no Turso" from a failed engine resolution,
    // which cannot tell an absent backend from a broken one.
    injector.provide::<StorageSelector>(fluxdi::Provider::root(move |_| {
        fluxdi::Shared::new(storage)
    }));

    match storage {
        StorageSelector::Turso => {
            tracing::debug!("[DI] Opening database at {:?}...", db_path);
            let when_held = match role {
                DatabaseRole::DurableStore => WhenHeld::Wait,
                DatabaseRole::Projection => WhenHeld::Fail,
            };
            let renewing = |done, all| holon_conditions::Condition {
                subject: DATABASE_SUBJECT.to_string(),
                reason: holon_conditions::ConditionKind::DatabaseRenewing { done, all },
            };
            let opened = TursoBackend::open_database_reporting_outcome_when_held(
                &db_path,
                when_held,
                &mut |done, all| conditions.emit(renewing(done, all)),
            );
            conditions.clear(&renewing(0, 0).condition_key());
            let (db, outcome, db_path) =
                match opened {
                    Ok((db, outcome)) => (db, outcome, db_path),
                    Err(failed) if is_held(&failed) => {
                        assert_eq!(role, DatabaseRole::Projection);
                        project_in_memory_while_held(injector, db_path, &conditions)?
                    }
                    Err(failed) => {
                        return Err(anyhow::Error::new(StorageError::from(failed)).context(
                            format!("Failed to open Turso database at {}", db_path.display()),
                        ));
                    }
                };
            tracing::debug!("[DI] Database opened successfully");
            injector.provide::<holon_turso::db_open::BootOpenOutcome>(fluxdi::Provider::root(
                move |_| {
                    fluxdi::Shared::new(holon_turso::db_open::BootOpenOutcome(outcome.clone()))
                },
            ));

            let session_database = super::SessionDatabase::new(db_path.clone(), &db);
            injector.provide::<super::SessionDatabase>(fluxdi::Provider::root(move |_| {
                fluxdi::Shared::new(session_database.clone())
            }));

            let (cdc_tx, _) = tokio::sync::broadcast::channel(1024);

            tracing::debug!("[DI] Creating TursoBackend...");
            let (backend_inner, db_handle) =
                TursoBackend::new_with_timings(db, cdc_tx, &timings, clock).map_err(|e| {
                    anyhow::anyhow!(
                        "Failed to create TursoBackend for {}: {e}",
                        db_path.display()
                    )
                })?;
            tracing::debug!("[DI] TursoBackend created");

            let backend = Arc::new(RwLock::new(backend_inner));

            register_core_services_with_backend(injector, db_path, backend, db_handle, conditions)?;
        }
        StorageSelector::LoroMemory => {
            tracing::debug!(
                "[DI] LoroMemory storage — skipping Turso, registering Turso-free core"
            );
            injector.provide::<holon_turso::db_open::BootOpenOutcome>(fluxdi::Provider::root(
                |_| {
                    fluxdi::Shared::new(holon_turso::db_open::BootOpenOutcome(
                        holon_turso::db_open::OpenOutcome::KEPT,
                    ))
                },
            ));
            register_core_services_no_turso(injector, db_path, conditions)?;
        }
    }
    Ok(())
}

/// Reusable module for core infrastructure: database setup.
///
/// - `configure()`: opens the database and registers core services (sync)
///
/// Schema initialization happens lazily via `DbReady<*>` providers when
/// services that need tables are resolved.
///
/// Compose this into frontend-specific modules via explicit delegation
/// (not `imports()`, which creates child injector scopes).
pub struct CoreInfraModule {
    pub db_path: PathBuf,
    pub role: DatabaseRole,
    /// The frontend core's bus, created before any storage opens.
    pub conditions: Arc<holon_conditions::ConditionBus>,
    pub timings: Arc<holon_api::Timings>,
    pub clock: Arc<dyn holon_api::Clock>,
}

impl Module for CoreInfraModule {
    fn configure(&self, injector: &Injector) -> std::result::Result<(), fluxdi::Error> {
        open_and_register_core(
            injector,
            self.db_path.clone(),
            StorageSelector::Turso,
            self.role,
            self.conditions.clone(),
            self.timings.clone(),
            self.clock.clone(),
        )
        .map_err(|e| {
            fluxdi::Error::module_lifecycle_failed(
                "CoreInfraModule",
                "configure",
                &format!("{e:#}"),
            )
        })
    }
}

/// Open the database, create the DI injector with core services.
///
/// Schema initialization is not a separate step — it happens lazily when
/// services resolve their `DbReady<*>` dependencies.
async fn build_di_container<F>(
    db_path: PathBuf,
    role: DatabaseRole,
    conditions: Arc<holon_conditions::ConditionBus>,
    timings: Arc<holon_api::Timings>,
    clock: Arc<dyn holon_api::Clock>,
    setup_fn: F,
) -> Result<Arc<Injector>>
where
    F: FnOnce(&Injector) -> Result<()>,
{
    let injector = Injector::root();

    open_and_register_core(
        &injector,
        db_path,
        StorageSelector::Turso,
        role,
        conditions,
        timings,
        clock,
    )?;

    tracing::info_span!("di.setup").in_scope(|| setup_fn(&injector))?;
    super::guard_bindings::complete_guard_composition(&injector);

    tracing::debug!("[DI] Injector built successfully");

    Ok(Arc::new(injector))
}

/// Build a **Turso-free** DI container (`StorageSelector::LoroMemory`).
///
/// Registers the Turso-free core, then runs `setup_fn` so the caller can
/// register the Loro storage adapter and its
/// `Arc<dyn holon_core::storage::BlockQuerySource>`. Unlike
/// [`create_backend_engine`], this does **not** resolve a `BackendEngine`
/// (there is none without Turso) — it returns the assembled injector for the
/// caller to resolve services (e.g. the `BlockQuerySource`) from.
pub async fn build_no_turso_container<F>(
    db_path: PathBuf,
    conditions: Arc<holon_conditions::ConditionBus>,
    timings: Arc<holon_api::Timings>,
    clock: Arc<dyn holon_api::Clock>,
    setup_fn: F,
) -> Result<Arc<Injector>>
where
    F: FnOnce(&Injector) -> Result<()>,
{
    let injector = Injector::root();
    open_and_register_core(
        &injector,
        db_path,
        StorageSelector::LoroMemory,
        DatabaseRole::Projection,
        conditions,
        timings,
        clock,
    )?;
    setup_fn(&injector)?;
    super::guard_bindings::complete_guard_composition(&injector);
    tracing::debug!("[DI] Turso-free injector built successfully");
    Ok(Arc::new(injector))
}

/// Shared setup function for creating BackendEngine with DI.
///
/// Sets up the DI container and returns a BackendEngine. Can be used by both
/// TUI and Flutter.
pub async fn create_backend_engine<F>(
    db_path: PathBuf,
    role: DatabaseRole,
    conditions: Arc<holon_conditions::ConditionBus>,
    timings: Arc<holon_api::Timings>,
    clock: Arc<dyn holon_api::Clock>,
    setup_fn: F,
) -> Result<Arc<BackendEngine>>
where
    F: FnOnce(&Injector) -> Result<()>,
{
    let (engine, ()) = create_backend_engine_with_extras(
        db_path,
        role,
        conditions,
        timings,
        clock,
        setup_fn,
        |_| async {},
    )
    .await?;
    Ok(engine)
}

/// Create a BackendEngine and resolve additional services from DI.
///
/// Like `create_backend_engine` but allows resolving additional services
/// from the DI container after the engine is created. The `extra_resolve`
/// closure is async so it can resolve `root_async` providers.
///
/// `BackendEngine` resolution and `extra_resolve` run concurrently when
/// they don't share dependencies (e.g. CacheEventSubscriber wiring is
/// independent of engine creation).
#[tracing::instrument(
    skip(conditions, timings, clock, setup_fn, extra_resolve),
    name = "di.create_backend_engine"
)]
pub async fn create_backend_engine_with_extras<F, G, Fut, T>(
    db_path: PathBuf,
    role: DatabaseRole,
    conditions: Arc<holon_conditions::ConditionBus>,
    timings: Arc<holon_api::Timings>,
    clock: Arc<dyn holon_api::Clock>,
    setup_fn: F,
    extra_resolve: G,
) -> Result<(Arc<BackendEngine>, T)>
where
    F: FnOnce(&Injector) -> Result<()>,
    G: FnOnce(Arc<Injector>) -> Fut,
    Fut: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let injector = build_di_container(db_path, role, conditions, timings, clock, setup_fn).await?;

    // Resolve BackendEngine FIRST, then extras. Resolving in parallel causes
    // a fluxdi TOCTOU race: both tasks call resolve_async::<BackendEngine>,
    // both get a cache miss, both run the factory, creating duplicate
    // FileSyncControllers and event subscribers.
    tracing::debug!("[DI] Resolving BackendEngine...");
    let start = crate::util::MonotonicInstant::now();

    let engine_result = async { injector.resolve_async::<BackendEngine>().await }
        .instrument(tracing::info_span!("di.resolve_engine"))
        .await;

    tracing::debug!("[DI] Resolving extras...");
    let extra_result = extra_resolve(injector).await;

    tracing::info!(
        "[DI] Bootstrap completed in {:.1}ms",
        start.elapsed().as_secs_f64() * 1000.0
    );

    Ok((engine_result, extra_result))
}

#[cfg(test)]
mod no_turso_tests {
    use fluxdi::Provider;
    use holon_api::EntityUri;
    use holon_api::block::Block;
    use holon_core::storage::BlockQuery;
    use holon_core::storage::BlockQuerySource;
    use holon_core::storage::BlockSnapshot;
    use holon_core::storage::FocusRoot;
    use holon_core::storage::from_sync;

    use super::*;

    /// A `LoroMemory` container assembles with **no Turso** and can register +
    /// resolve an `Arc<dyn BlockQuerySource>` — proving the Turso-less wiring
    /// is expressible (ADR 0004 Phase 9). No `TursoBackend` is opened; the
    /// `BlockQuerySource` here is a pure in-memory `from_sync` capture standing
    /// in for the Loro producer.
    #[tokio::test]
    async fn no_turso_container_resolves_block_query_source() {
        let parent = EntityUri::block("root");
        let block = Block::new_text(EntityUri::block("c1"), parent.clone(), "hello");
        let blocks = vec![block];

        let injector = build_no_turso_container(
            ":memory:".into(),
            std::sync::Arc::new(holon_conditions::ConditionBus::new()),
            Default::default(),
            std::sync::Arc::new(holon_api::SystemClock),
            move |inj| {
                inj.provide::<dyn BlockQuerySource>(Provider::root(move |_| {
                    let blocks = blocks.clone();
                    Arc::new(from_sync(move || {
                        Ok(BlockSnapshot::from_ordered(
                            blocks.clone(),
                            Vec::<FocusRoot>::new(),
                        ))
                    })) as Arc<dyn BlockQuerySource>
                }));
                Ok(())
            },
        )
        .await
        .expect("Turso-free container must assemble");

        let source = injector.resolve::<dyn BlockQuerySource>();
        let snapshot = source.snapshot().await.expect("snapshot");

        assert_eq!(snapshot.len(), 1);
        let got = snapshot
            .block_by_id(&EntityUri::block("c1"))
            .expect("block present");
        assert_eq!(got.content, "hello");
        assert_eq!(
            snapshot.children_ordered(&EntityUri::block("root")).len(),
            1
        );
    }
}
