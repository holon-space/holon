//! @c4 container
//! @c4 layer Services
//! Pattern: Worker
//!
//! Holon worker — Phase 1 spike.
//!
//! Goal: falsify or validate H2 (napi build from holon's repo) and H4 (tokio
//! on wasm32-wasip1-threads) before touching any holon code. This crate only
//! exposes two entry points: [`ping`] and [`spawn_check`].
//!
//! See ~/.claude/plans/nifty-bouncing-ladybug.md Phase 1 for the rationale.

#![deny(clippy::future_not_send)]

// Vendored Turso OPFS shim — gated behind `browser` feature.
// See src/turso_browser_shim.rs for provenance and re-sync procedure.
#[cfg(feature = "browser")]
mod turso_browser_shim;

#[cfg(feature = "browser")]
pub use turso_browser_shim::Opfs;
#[cfg(feature = "browser")]
pub use turso_browser_shim::complete_opfs;
#[cfg(feature = "browser")]
pub use turso_browser_shim::init_thread_pool;
#[cfg(feature = "browser")]
pub use turso_browser_shim::opfs;

#[cfg(feature = "browser")]
mod subscriptions;

#[cfg(any(feature = "browser", test))]
mod app_layout;
#[cfg(feature = "browser")]
mod seed;

use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use holon::storage::BLOCK_READ_TABLE;
use napi_derive::napi;
use parking_lot::Mutex;

/// Initialize the main thread's WASI thread-pointer / pthread state.
///
/// When this crate is built as a wasm **library** (napi cdylib) for
/// `wasm32-wasip1-threads`, `crt1-reactor.o`'s `_initialize` — which would
/// call `__wasi_init_tp()` to set up the main thread's pthread subsystem — is
/// never exported nor invoked (rust-lang/rust#146843). Without it the main
/// thread's pthread key/TSD subsystem is uninitialized, so the first
/// thread-local-**destructor** registration (`pthread_key_create` →
/// `pthread_rwlock_wrlock`) deadlocks. That deadlock manifests deep inside
/// napi's module registration (`REGISTERED_CLASSES` thread-local) and again in
/// tokio's runtime thread-locals, so the worker never emits `ready`.
///
/// The JS glue must call this export **once**, on the main worker thread,
/// before any napi registration / thread-local-destructor registration runs
/// (see `web/worker-entry.mjs` `beforeInit`). Ctors (`__wasm_call_ctors`) are
/// already run by napi-rs's per-export `.command_export` wrappers, so we only
/// need the missing thread-pointer init here.
#[cfg(all(target_arch = "wasm32", feature = "browser"))]
#[no_mangle]
pub extern "C" fn holon_init_main_thread() {
    unsafe extern "C" {
        fn __wasi_init_tp();
    }
    // SAFETY: called once on the main worker thread before any pthread/TLS-dtor
    // use, matching the reactor `_initialize` contract that the library build
    // omits.
    unsafe { __wasi_init_tp() };
}

/// H4 step 1 — tokio timers work inside a `#[napi] async fn`.
///
/// Sleeps 50ms on whatever runtime napi's `tokio_rt` feature installs, then
/// returns a greeting. If the sleep traps, we know napi's ambient runtime
/// is not driving tokio timers on `wasm32-wasip1-threads` and Phase 3 has
/// to fall back to the current-thread/`block_on` path.
#[napi]
pub async fn ping(s: String) -> String {
    tokio::time::sleep(Duration::from_millis(50)).await;
    format!("hello {s}")
}

/// H4 step 2 — current-thread runtime spawns and joins tasks.
///
/// **Original plan:** validate `Builder::new_multi_thread()`. **Result:**
/// FALSIFIED at compile time. tokio 1.51 explicitly refuses to compile
/// `rt-multi-thread` on any wasm target via:
///
/// ```text
/// compile_error!("Only features sync,macros,io-util,rt,time are supported on wasm.");
/// ```
///
/// (See `tokio/src/lib.rs` line 478 in the installed crate version.) That
/// means the worker MUST drive `BackendEngine` from a current-thread runtime.
/// This function builds one and asserts that `tokio::spawn` + `tokio::time`
// ALLOW(fallback): historical doc-comment quoting an architectural plan that uses the word; not a
// runtime fallback
/// still work on a current-thread driver — which is the entire contingency
/// path the plan called out under H4. If this also fails, the whole
/// architecture has to rethink async.
///
/// Intentionally sync (`#[napi]` without `async`) so the runtime we
/// build here is the one under test, not napi's ambient one.
#[napi]
pub fn spawn_check() -> napi::Result<String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(|e| napi::Error::from_reason(format!("runtime build failed: {e}")))?;

    let completed = rt.block_on(async {
        let mut handles = Vec::new();
        for i in 0..4u32 {
            handles.push(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                i
            }));
        }
        let mut sum = 0u32;
        for h in handles {
            sum += h.await.expect("join");
        }
        sum
    });

    // 0+1+2+3 = 6 — a wrong answer means a task was dropped silently.
    Ok(format!("current_thread ok: sum={completed} (expected 6)"))
}

// ──────────────────────────────────────────────────────────────────────────
// Phase 3 — BackendEngine bridge
// ──────────────────────────────────────────────────────────────────────────
//
// The worker drives `BackendEngine` from a single dedicated current-thread
// tokio runtime. Every `#[napi]` async fn enters that runtime via
// `block_on` so napi's ambient runtime never sees holon's futures (which
// are not guaranteed `Send` in all paths and would tie us to a runtime
// scheduler we can't customize).
//
// On `wasm32-wasip1-threads` `block_on` parks via `Atomics.wait`, which is
// allowed because the entire wasm instance lives inside a dedicated Web
// Worker (Phase 1 H4 finding).

#[cfg(feature = "browser")]
mod backend {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::AtomicU32;
    use std::sync::atomic::Ordering;

    use holon::api::backend_engine::BackendEngine;
    use holon::api::holon_service::HolonService;
    use holon::di::lifecycle::create_backend_engine_with_extras;
    use holon_api::Change;
    use holon_api::EntityName;
    use holon_api::EntityUri;
    use holon_api::QueryContext;
    use holon_api::QueryLanguage;
    use holon_api::Value;
    // `.snapshot()` is a `BlockQuerySource` trait method — in scope so we can
    // call it on the concrete `TursoBlockQuerySource` for debug_pbt_snapshot.
    use holon_core::storage::block_query::BlockQuerySource;
    use holon_core::storage::types::StorageEntity;
    use holon_frontend::FrontendSession;
    use holon_frontend::ReactiveViewModel;
    use holon_frontend::SessionParts;
    use holon_frontend::command_provider::CommandProvider;
    use holon_frontend::interpret_pure;
    use holon_frontend::platform::BootDisclosure;
    use holon_frontend::platform::BootStep;
    use holon_frontend::platform::PlatformCapabilities;
    use holon_frontend::reactive::BuilderServices;
    use holon_frontend::reactive::ReactiveEngine;
    use holon_frontend::shadow_builders::build_shadow_interpreter;
    use holon_frontend::user_driver::ReactiveEngineDriver;
    // `UserDriver` in scope so the gesture verbs (click_entity / send_raw_keystroke
    // / insert_text / send_key_chord / synthetic_dispatch) resolve on the driver.
    use holon_frontend::user_driver::UserDriver;

    use super::*;

    type TursoBlockQuerySource = holon::sync::turso_block_query_source::TursoBlockQuerySource;

    pub(super) struct EngineState {
        pub engine: Arc<BackendEngine>,
        /// Current-thread runtime. Arc so callers can clone before dropping
        /// the mutex guard (lock discipline: never hold guard across block_on).
        pub runtime: Arc<tokio::runtime::Runtime>,
        pub session: Arc<FrontendSession>,
        pub reactive: Arc<ReactiveEngine>,
        /// Headless user-gesture driver (click / keystroke / chord) over the
        /// reactive engine — the enabler for the live-MCP twin's gesture tools.
        pub driver: Arc<ReactiveEngineDriver>,
        /// Concrete block read source, cloned from the session's capabilities
        /// so debug_pbt_snapshot can capture a `BlockSnapshot`
        /// (live_blocks / focus_roots) the same way the native MCP
        /// server does.
        pub block_query: Arc<TursoBlockQuerySource>,
    }

    static ENGINE: OnceLock<Mutex<Option<EngineState>>> = OnceLock::new();

    /// Set while an MCP tool dispatch is driving the current-thread runtime via
    /// `block_on`. A `block_on` that suspends in OPFS IO yields back to JS, so
    /// the page's rAF `engine_tick` pump would otherwise start a NESTED
    /// `block_on` on the same runtime ("Cannot start a runtime from within a
    /// runtime" → panic-abort). `tick` consults this and skips while a dispatch
    /// is in flight (the dispatch drives the reactor itself).
    static ENGINE_BUSY: AtomicBool = AtomicBool::new(false);

    /// RAII guard that clears [`ENGINE_BUSY`] on scope exit.
    struct BusyGuard;
    impl BusyGuard {
        fn acquire() -> Self {
            ENGINE_BUSY.store(true, Ordering::Release);
            BusyGuard
        }
    }
    impl Drop for BusyGuard {
        fn drop(&mut self) {
            ENGINE_BUSY.store(false, Ordering::Release);
        }
    }

    // ── MCP watch registry ────────────────────────────────────────────────────
    // Stores per-watch pending changes buffers and background drain tasks.
    // Separate from `subscriptions` (which only tracks ReactiveEngine watchers).

    struct McpWatchEntry {
        pending: Arc<parking_lot::Mutex<Vec<super::McpPending>>>,
        _task: tokio::task::JoinHandle<()>,
    }

    static MCP_WATCHES: OnceLock<parking_lot::Mutex<HashMap<String, McpWatchEntry>>> =
        OnceLock::new();
    static MCP_WATCH_COUNTER: AtomicU32 = AtomicU32::new(1);

    fn mcp_watches() -> &'static parking_lot::Mutex<HashMap<String, McpWatchEntry>> {
        MCP_WATCHES.get_or_init(|| parking_lot::Mutex::new(HashMap::new()))
    }

    pub(super) fn slot() -> &'static Mutex<Option<EngineState>> {
        ENGINE.get_or_init(|| Mutex::new(None))
    }

    /// Bumped by [`install`]; 0 until the first engine lands.
    static ENGINE_GENERATION: AtomicU32 = AtomicU32::new(0);

    /// The viewer's UTC offset, handed in by [`init`] because wasm32 ships no
    /// tz database. Outlives any one engine so `reset_vault` rebuilds keep it.
    static UTC_OFFSET_SECONDS: OnceLock<i32> = OnceLock::new();

    /// Wall clock for the browser: system time, plus the page's offset —
    /// `chrono::Local` is UTC in wasm and would mint the day page on the wrong
    /// calendar date for every viewer whose zone disagrees with UTC.
    #[derive(Debug, Clone, Copy)]
    struct BrowserClock {
        utc_offset_seconds: i32,
    }

    impl holon_api::Clock for BrowserClock {
        fn now_millis(&self) -> i64 {
            holon_api::SystemClock.now_millis()
        }

        fn now(&self) -> holon_api::Mono {
            holon_api::SystemClock.now()
        }

        fn sleep_until(
            &self,
            deadline: holon_api::Mono,
        ) -> futures::future::BoxFuture<'static, ()> {
            holon_api::SystemClock.sleep_until(deadline)
        }

        fn sleep_blocking(&self, d: std::time::Duration) {
            holon_api::SystemClock.sleep_blocking(d)
        }

        fn utc_offset_seconds_at(&self, _: i64) -> i32 {
            self.utc_offset_seconds
        }
    }

    /// Publish `st` as the live engine. Every path that fills the slot goes
    /// through here: a `watch_view` subscription dies with the engine that
    /// owned it, and the generation is how a frontend learns to re-subscribe.
    pub(super) fn install(st: EngineState) {
        *slot().lock() = Some(st);
        ENGINE_GENERATION.fetch_add(1, Ordering::Release);
    }

    pub(super) fn generation() -> u32 {
        ENGINE_GENERATION.load(Ordering::Acquire)
    }

    /// Initialize the global `BackendEngine` + `FrontendSession` +
    /// `ReactiveEngine` against the OPFS-backed DB at `db_path`.
    /// Idempotent: a second call replaces the state.
    pub(super) fn init(db_path: String, utc_offset_seconds: i32) -> napi::Result<()> {
        // A worker serves one page, so re-entering init cannot legitimately
        // bring a different zone; a mismatch means the caller is wired wrong.
        let installed = *UTC_OFFSET_SECONDS.get_or_init(|| utc_offset_seconds);
        assert_eq!(
            installed, utc_offset_seconds,
            "engine_init re-entered with a different utc offset"
        );
        // Install the worker's log sink exactly once (init may be re-entered).
        static TRACING: OnceLock<()> = OnceLock::new();
        TRACING.get_or_init(|| {
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::INFO)
                .with_ansi(false)
                .with_writer(std::io::stderr)
                .init();
        });

        install(build_engine_state(db_path)?);
        Ok(())
    }

    /// Build a fresh `EngineState` (engine + runtime + session + reactive +
    /// driver + block_query) against the DB at `db_path`. Extracted from `init`
    /// so `reset_vault` can rebuild against a clean `:memory:` DB without
    /// re-installing the global tracing sink. Each call owns its own
    /// current-thread runtime — the seam the reset arm drives the fresh-DB seed
    /// on (the OLD state's runtime is torn down before this runs).
    pub(super) fn build_engine_state(db_path: String) -> napi::Result<EngineState> {
        // This assembly hand-mirrors holon-app's `add_frontend` (holon-app is
        // not wasm-buildable, so the worker cannot call it). Record the steps it
        // DOES perform; `finish()` below warns about every one it does not, so
        // the difference between the two boot paths is a startup log line
        // instead of a runtime mystery. `BROWSER_WORKER` rather than
        // `current()`: the worker keeps its reduced shape even when a CI job
        // `cargo check`s it for a native target.
        let disclosure = BootDisclosure::new(PlatformCapabilities::BROWSER_WORKER);

        let runtime = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .map_err(|e| super::nerr("runtime build", e))?,
        );

        // File-backed DBs on wasm32 need a host IO: register the OPFS shim
        // before the engine opens the database. The page must have
        // `registerFile`d the db + wal paths first (OPFS sync handles are
        // created ahead of time — see web/opfs-bridge.mjs).
        if db_path != ":memory:" && holon::storage::turso::wasm_io::registered().is_none() {
            holon::storage::turso::wasm_io::register(super::turso_browser_shim::opfs());
        }
        let path = PathBuf::from(db_path);
        // EventInfraModule registers `SqlBlockOperations` as the "block"
        // OperationProvider (update / set_field / split_block / join_block /
        // indent / outdent / move_*). Native frontends get it via
        // holon-app's `add_frontend` wiring; without it the worker's
        // operation registry is EMPTY and every editor dispatch fails.
        let (engine, shutdown) = runtime
            .block_on(async {
                create_backend_engine_with_extras(
                    path,
                    holon::di::DatabaseRole::DurableStore,
                    std::sync::Arc::new(holon_conditions::ConditionBus::new()),
                    Default::default(),
                    Arc::new(BrowserClock {
                        utc_offset_seconds: *UTC_OFFSET_SECONDS
                            .get()
                            .expect("engine_init installs the utc offset before any engine build"),
                    }),
                    |injector| {
                        use fluxdi::Module as _;

                        holon_loro_wiring::EventInfraModule
                            .configure(injector)
                            .map_err(|e| anyhow::anyhow!("EventInfraModule: {e}"))?;

                        // EventInfraModule's `SqlBlockOperations` only advertises
                        // structural block ops (indent / split / move_*). CRUD ops
                        // (set_field / create / delete) are advertised by a second
                        // provider — native holon-app registers it in
                        // `turso_seams.rs`, but the worker doesn't load that module,
                        // so editor content writes and state_toggle dispatches died
                        // as "No provider registered for entity: block". The worker
                        // is always SqlOnly (no Loro), so a bare
                        // `SqlOperationProvider` is the correct CRUD authority (in
                        // Loro mode native routes CRUD through Loro instead — see the
                        // drift note in turso_seams.rs). Structural ops still win on
                        // `SqlBlockOperations` by registration order.
                        injector.provide_into_set::<dyn holon_core::OperationProvider>(
                            fluxdi::Provider::root(|resolver| {
                                let db = resolver
                                    .resolve::<dyn holon::di::DbHandleProvider>()
                                    .handle();
                                let provider = holon::core::SqlOperationProvider::new(
                                    db,
                                    holon::storage::BLOCK_WRITE_TABLE.to_string(),
                                    "block".to_string(),
                                    "block".to_string(),
                                    resolver.resolve::<holon_api::InjectedClock>().0.clone(),
                                );
                                std::sync::Arc::new(provider)
                                    as std::sync::Arc<dyn holon_core::OperationProvider>
                            }),
                        );
                        Ok(())
                    },
                    |injector| async move {
                        injector
                            .resolve_async::<holon_api::lifecycle::SessionShutdown>()
                            .await
                    },
                )
                .await
            })
            .map_err(|e| super::nerr("create_backend_engine", e))?;

        // Seed default layout blocks if none exist yet (idempotent).
        runtime
            .block_on(async { super::seed::seed_default_layout(&engine).await })
            .map_err(|e| super::nerr("seed_default_layout", e))?;
        disclosure.performed(BootStep::SeedDefaultLayout);

        // Start the action + holon_rule watchers. Native does this in holon-app
        // `wiring.rs`; this hand-rolled mirror omitted it, so the seeded
        // `daily_journal` rule never fired and the journals feed stayed empty.
        // Must run after seed_default_layout so the rule blocks exist to discover.
        runtime
            .block_on(async {
                holon::api::action_watcher::start_action_watchers(engine.clone(), shutdown.clone())
                    .await
            })
            .map_err(|e| super::nerr("start_action_watchers", e))?;
        disclosure.performed(BootStep::StartActionWatchers);

        // Build the FrontendSession from the engine's capabilities, mirroring
        // the production Turso wiring (holon-app `wiring.rs`): the BackendEngine
        // provides the query/operation/ui-watcher capabilities, and the block
        // read seam comes from `TursoBlockQuerySource::watch_default`.
        let block_query = Arc::new(
            runtime
                .block_on(async {
                    holon::sync::turso_block_query_source::TursoBlockQuerySource::watch_default(
                        &engine,
                    )
                    .await
                })
                .map_err(|e| super::nerr("block_query watch_default", e))?,
        );
        let profiles = engine.profile_resolver().clone();
        let query_engine = Some(engine.clone() as Arc<dyn holon::api::QueryEngine>);
        let operation_engine = Some(engine.clone() as Arc<dyn holon::api::OperationEngine>);
        let ui_watcher = engine.clone() as Arc<dyn holon::api::UiWatcher>;
        // `with_capabilities` builds the theme registry, the preference defs and
        // a PublishErrorTracker itself, so this path DOES perform those two
        // steps — the native wiring reaches the identical end state.
        disclosure.performed(BootStep::ThemeAndPreferences);
        disclosure.performed(BootStep::PublishErrorTracker);
        let session = Arc::new(FrontendSession::from_parts(
            SessionParts::with_capabilities(
                query_engine,
                // Clones the same `TursoBlockQuerySource` the EngineState keeps
                // (coerces to `Arc<dyn BlockQuerySource>` for the session).
                block_query.clone(),
                operation_engine,
                ui_watcher,
                profiles,
                // The worker assembles the engine without a DI container, so no
                // registry-backed classifier is reachable: built-in schemes only.
                holon_api::link_parser::LinkTargetClassifier::default(),
                // Closes the ledger and logs what this path skipped.
                disclosure.finish(),
            ),
        ));

        // OnceLock breaks the circular dep: ReactiveEngine needs itself as
        // BuilderServices inside interpret_fn, but exists only after construction.
        let services_slot: Arc<std::sync::OnceLock<Arc<dyn BuilderServices>>> =
            Arc::new(std::sync::OnceLock::new());
        let slot_clone = services_slot.clone();
        let reactive = Arc::new(ReactiveEngine::new(
            session.clone(),
            runtime.handle().clone(),
            Arc::new(build_shadow_interpreter()),
            move |expr, rows| match slot_clone.get() {
                Some(s) => interpret_pure(expr, rows, &**s),
                None => ReactiveViewModel::empty(),
            },
            services_slot.clone(),
            // The worker mounts no vault files, so no document is read-only.
            Arc::new(holon_core::NoReadOnlyDocuments),
        ));
        let services: Arc<dyn BuilderServices> = reactive.clone();
        // Ignore the error — if already set, a previous init wired things up.
        let _ = services_slot.set(services);

        // Headless gesture driver over the reactive engine — the enabler that
        // lets the live-MCP twin's click / type_text / send_key_chord tools
        // drive this worker the same way GPUI handlers do.
        let driver = Arc::new(ReactiveEngineDriver::new(reactive.clone()));

        Ok(EngineState {
            engine,
            runtime,
            session,
            reactive,
            driver,
            block_query,
        })
    }

    /// Extract `(Arc<BackendEngine>, Arc<Runtime>)` without holding the lock
    /// across `block_on`. Panics if the engine is not initialized.
    fn engine_and_rt(
        label: &str,
    ) -> napi::Result<(Arc<BackendEngine>, Arc<tokio::runtime::Runtime>)> {
        let guard = slot().lock();
        let state = guard
            .as_ref()
            .ok_or_else(|| super::nerr(label, "engine not initialized"))?;
        Ok((state.engine.clone(), state.runtime.clone()))
    }

    /// Extract `(Arc<ReactiveEngine>, Arc<Runtime>)` without holding the lock.
    fn reactive_and_rt(
        label: &str,
    ) -> napi::Result<(Arc<ReactiveEngine>, Arc<tokio::runtime::Runtime>)> {
        let guard = slot().lock();
        let state = guard
            .as_ref()
            .ok_or_else(|| super::nerr(label, "engine not initialized"))?;
        Ok((state.reactive.clone(), state.runtime.clone()))
    }

    /// Execute a SQL statement (NOT PRQL) via `BackendEngine::execute_query`.
    /// Returns rows as a serde_json::Value array, then serialized to a
    /// JSON string for the JS bridge.
    pub(super) fn execute_query(sql: String) -> napi::Result<String> {
        let (engine, runtime) = engine_and_rt("execute_query")?;
        let rows: Vec<StorageEntity> = runtime
            .block_on(async {
                engine
                    .execute_query(sql, HashMap::new(), Some(QueryContext::root()))
                    .await
            })
            .map_err(|e| super::nerr("execute_query", e))?;
        serde_json::to_string(&rows).map_err(|e| super::nerr("serialize rows", e))
    }

    /// Execute a DDL/DML statement (CREATE TABLE, INSERT, UPDATE, DELETE).
    ///
    /// Does NOT return affected row count — `DbHandle::query` is the only
    /// entry point that accepts named params, and it doesn't expose
    /// `changes()`. If callers need the count, add a new accessor on
    /// `DbHandle` rather than lying about the return type.
    pub(super) fn execute_sql(sql: String) -> napi::Result<()> {
        let (engine, runtime) = engine_and_rt("execute_sql")?;
        runtime
            .block_on(async {
                engine.db_handle().query(&sql, HashMap::new()).await?;
                Ok::<_, anyhow::Error>(())
            })
            .map_err(|e| super::nerr("execute_sql", e))
    }

    /// Drive the current-thread runtime for a short time slice so spawned
    /// tasks (notably `watch_view` drain loops) can make progress.
    ///
    /// Required because `Builder::new_current_thread()` has no background
    /// driver — nothing runs unless someone calls `block_on`. JS callers
    /// should invoke this from a `setTimeout` / `setInterval` loop (or
    /// after every user action) so watchers actually deliver snapshots.
    ///
    /// `budget_ms` bounds the sleep inside `block_on`; the reactor will
    /// still drain any tasks that become ready and then return.
    pub(super) fn tick(budget_ms: u32) -> napi::Result<u32> {
        // Skip if an MCP dispatch is mid-`block_on` (it drives the reactor
        // itself); a nested `block_on` here would panic-abort the instance.
        if ENGINE_BUSY.load(Ordering::Acquire) {
            return Ok(generation());
        }
        let (_, runtime) = engine_and_rt("tick")?;
        let budget = std::time::Duration::from_millis(u64::from(budget_ms));
        runtime.block_on(async move {
            tokio::time::sleep(budget).await;
        });
        Ok(generation())
    }

    /// Reset local storage (B2): drop the entire engine so Turso closes its
    /// connection and releases every OPFS file reference. The JS caller then
    /// closes the sync-access handles (`unregisterFile`) and `removeEntry`s the
    /// db + wal files — a step that fails with `NoModificationAllowedError`
    /// while the worker still holds sync handles, which is exactly why this
    /// must run worker-side before the page deletes the files. This does NOT
    /// touch OPFS itself (that is the JS side's job); it only tears down the
    /// in-memory engine so the handles are free.
    pub(super) fn reset_storage() -> napi::Result<()> {
        // Take() drops EngineState (reactive → session → engine → runtime),
        // which drops the Turso Database/Connection and its OPFS File Arcs.
        let taken = slot().lock().take();
        drop(taken);
        // MCP watch tasks hold clones of engine capabilities; clear them too so
        // nothing keeps a live handle into the torn-down engine.
        mcp_watches().lock().clear();
        crate::subscriptions::clear();
        tracing::info!("[engine_reset_storage] engine torn down; OPFS handles released");
        Ok(())
    }

    /// B2 validation: call `watch_live` on the root layout block and return
    /// a summary string. Logs the kind of the root node to confirm the
    /// reactive pipeline is wired end-to-end.
    pub(super) fn reactive_check() -> napi::Result<String> {
        let (reactive, _runtime) = reactive_and_rt("reactive_check")?;
        let root_uri = holon_api::root_layout_block_uri();
        let services: Arc<dyn BuilderServices> = reactive.clone();
        let live_block = reactive.watch_live(&root_uri, services);

        let snapshot = live_block.tree.snapshot();
        let kind_name = snapshot.kind.tag();
        tracing::info!("[engine_reactive_check] root kind={kind_name}");
        Ok(format!("reactive check ok: root_kind={kind_name}"))
    }

    /// B3: start watching `block_id`, fire `callback(snapshotJson)` on every
    /// `ViewModel` change.  Returns a handle ID for `drop_subscription`.
    ///
    /// The snapshot is a full `serde_json`-serialized `ViewModel`.  No diff.
    /// Bursts are coalesced — if multiple snapshots are ready between
    /// drains, only the latest is serialized and delivered.
    ///
    /// The callback is wrapped in a `ThreadsafeFunction` so it can be called
    /// from the tokio task that drains the `ReactiveEngine::watch` stream.
    ///
    /// Fail-loud: a serialize error is delivered to the callback as an error
    /// `ViewModel`, never dropped and never a worker panic.
    pub(super) fn watch_view(
        block_id: String,
        callback: napi::bindgen_prelude::Function<'_, (String,), ()>,
    ) -> napi::Result<u32> {
        use futures::StreamExt;
        use napi::threadsafe_function::ThreadsafeCallContext;
        use napi::threadsafe_function::ThreadsafeFunctionCallMode;

        let tsfn = Arc::new(
            callback
                .build_threadsafe_function::<String>()
                .build_callback(|ctx: ThreadsafeCallContext<String>| Ok((ctx.value,)))?,
        );

        let (reactive, runtime) = reactive_and_rt("watch_view")?;
        // ALLOW(entity_uri_from_raw): NAPI/FFI block_id String from JS worker caller
        let block_uri = holon_api::EntityUri::from_raw(&block_id);

        // Allocate handle BEFORE spawning so the task can self-remove on
        // stream end and the return value is deterministic (no TSFN-async
        // ordering dance in JS).
        let handle = crate::subscriptions::allocate();

        let task = runtime.spawn(async move {
            // Emissions are wrapped in a `WatchEnvelope` carrying the
            // in-memory focus state (ADR 0010) read AFTER the
            // interpretation, so the page applies DOM focus consistent
            // with the variant (`rendered_text` ⇄ `editable_text`) the
            // snapshot renders.
            let reactive_emit = reactive.clone();
            let emit = move |rvm: &holon_frontend::ReactiveViewModel| {
                let focused = reactive_emit.ui_state().focused_block();
                let caret_offset = focused
                    .as_ref()
                    .and_then(|f| reactive_emit.ui_state().peek_caret_seed(f));
                let envelope = holon_frontend::view_model::WatchEnvelope {
                    view_model: rvm.snapshot(),
                    focused_block: focused.map(|f| f.to_string()),
                    caret_offset,
                };
                tsfn.call(
                    super::watch_envelope_json(&envelope, handle),
                    ThreadsafeFunctionCallMode::NonBlocking,
                );
            };

            // Snapshot-pipeline watch: re-fires on focus changes too (the
            // page has no live tree to patch focus variants into).
            let mut stream = reactive.watch_snapshot_stream(&block_uri);
            while let Some(mut rvm) = stream.next().await {
                // Coalesce: drain any immediately-available snapshots and
                // keep only the latest. `futures::poll!` peeks without
                // awaiting. A burst of structural + data events collapses
                // to a single serialize + TSFN call.
                loop {
                    match futures::poll!(stream.next()) {
                        std::task::Poll::Ready(Some(next)) => rvm = next,
                        std::task::Poll::Ready(None) => {
                            emit(&rvm);
                            crate::subscriptions::remove(handle);
                            tracing::debug!(
                                "[watch_view] stream ended (coalesced) for {block_uri}"
                            );
                            return;
                        }
                        std::task::Poll::Pending => break,
                    }
                }
                emit(&rvm);
            }
            crate::subscriptions::remove(handle);
            tracing::debug!("[watch_view] stream ended for {block_uri}");
        });

        crate::subscriptions::install(handle, task);
        Ok(handle)
    }

    /// B3: cancel a subscription previously started with `watch_view`.
    pub(super) fn drop_subscription(handle: u32) {
        crate::subscriptions::cancel(handle);
    }

    /// B4: dispatch an operation via FrontendSession and return the result as
    /// JSON.
    ///
    /// `params_json` is a JSON object string (e.g. `{"id":"block:foo"}`).
    /// Returns `"null"` when the operation returns `None`.
    pub(super) fn execute_operation(
        entity: String,
        op: String,
        params_json: String,
    ) -> napi::Result<String> {
        let params: HashMap<String, holon_api::Value> =
            serde_json::from_str(&params_json).map_err(|e| super::nerr("parse params", e))?;

        let guard = slot().lock();
        let state = guard
            .as_ref()
            .ok_or_else(|| super::nerr("execute_operation", "engine not initialized"))?;
        let session = state.session.clone();
        let runtime = state.runtime.clone();
        drop(guard);

        let entity_name = entity
            .parse::<EntityName>()
            .map_err(|e| super::nerr("execute_operation", e))?;
        let result = runtime
            .block_on(async { session.execute_operation(&entity_name, &op, params).await })
            .map_err(|e| super::nerr("execute_operation", e))?;

        let response = super::op_wire_response("execute_operation", &result);
        serde_json::to_string(response).map_err(|e| super::nerr("serialize result", e))
    }

    /// Dispatch a chain of operation intents through the ReactiveEngine —
    /// the same UI-adjacent seam GPUI handlers use (`dispatch_intent_chain`).
    /// Unlike `execute_operation` (raw FrontendSession), this path applies
    /// navigation-focus mirroring, structural-focus projection from
    /// split/join results, and preference routing, and guarantees in-order
    /// execution (structural ops are commit points — a pending content
    /// flush chained before a split MUST land first).
    ///
    /// Fire-and-forget: the chain runs on the worker runtime, advanced by
    /// the page's `engine_tick` pump. Failures abort the remaining chain
    /// and are disclosed via the session error tracker + logs.
    pub(super) fn dispatch_intents(intents_json: String) -> napi::Result<()> {
        let wire: serde_json::Value =
            serde_json::from_str(&intents_json).map_err(|e| super::nerr("parse intents", e))?;
        let serde_json::Value::Array(items) = wire else {
            return Err(super::nerr(
                "dispatch_intents",
                "expected a JSON array of {entity, op, params}",
            ));
        };
        if items.is_empty() {
            return Err(super::nerr("dispatch_intents", "empty intent chain"));
        }
        let intents = items
            .iter()
            .map(|item| {
                holon_frontend::OperationIntent::from_wire(item)
                    .map_err(|e| super::nerr("dispatch_intents", format!("{e:#}")))
            })
            .collect::<napi::Result<Vec<_>>>()?;
        let (reactive, _runtime) = reactive_and_rt("dispatch_intents")?;
        let services: Arc<dyn BuilderServices> = reactive;
        holon_frontend::reactive::dispatch_intent_chain(&services, intents);
        Ok(())
    }

    /// Push the page viewport into `UiState` (mirrors GPUI
    /// `AppModel::apply_viewport`). Bumps the viewport generation, which
    /// re-interprets watched render expressions so `if_space(...)`
    /// container queries pick the real breakpoint instead of the
    /// desktop-first `AvailableSpace=None` default branch.
    pub(super) fn set_viewport(
        width_px: f64,
        height_px: f64,
        scale_factor: f64,
    ) -> napi::Result<()> {
        let (reactive, _runtime) = reactive_and_rt("set_viewport")?;
        reactive
            .ui_state()
            .set_viewport(holon_frontend::reactive::ViewportInfo {
                width_px: width_px as f32,
                height_px: height_px as f32,
                scale_factor: scale_factor as f32,
            });
        Ok(())
    }

    /// Editor focus is pure in-memory UI state (ADR 0010): clicks call
    /// `set_focus` directly, never a dispatched op. Flips the `is_focused`
    /// variant so the next snapshot swaps `rendered_text` → `editable_text`.
    /// `caret_offset` arms the one-shot caret seed (split/join/nav placement).
    pub(super) fn set_focus(
        block_id: Option<String>,
        caret_offset: Option<u32>,
    ) -> napi::Result<()> {
        let (reactive, _runtime) = reactive_and_rt("set_focus")?;
        match (block_id, caret_offset) {
            (Some(id), Some(offset)) => {
                // ALLOW(entity_uri_from_raw): NAPI/FFI block_id String from JS worker caller
                reactive.set_focus_with_caret(EntityUri::from_raw(&id), offset as usize);
            }
            (Some(id), None) => {
                // ALLOW(entity_uri_from_raw): NAPI/FFI block_id String from JS worker caller
                reactive.set_focus(Some(EntityUri::from_raw(&id)));
            }
            (None, _) => reactive.set_focus(None),
        }
        Ok(())
    }

    /// Record the view-local expansion store leg of a chevron click. Bumping
    /// the store re-fires `watch_snapshot_stream`, so the `expand_toggle`
    /// builder re-seeds its gate from it and the lazy content materialises
    /// into the next snapshot the page receives.
    ///
    /// INTERNAL to the `expand_toggle` affordance: this is one of the two legs
    /// `holon_frontend::expand_toggle::expand_toggle_effects` decides, and the
    /// page must send both. Callers go through
    /// `crate::editor::dispatch_expand_toggle`, never this RPC directly.
    pub(super) fn set_block_expanded(block_id: String, expanded: bool) -> napi::Result<()> {
        let (reactive, _runtime) = reactive_and_rt("set_block_expanded")?;
        reactive.set_block_expanded_view(&block_id, expanded);
        Ok(())
    }

    /// B4: switch the active render variant for a watched block.
    pub(super) fn set_variant(block_id: String, variant: String) -> napi::Result<()> {
        let (reactive, runtime) = reactive_and_rt("set_variant")?;
        // ALLOW(entity_uri_from_raw): NAPI/FFI block_id String from JS worker caller
        let block_uri = holon_api::EntityUri::from_raw(&block_id);
        runtime
            .block_on(async { reactive.set_variant(&block_uri, variant).await })
            .map_err(|e| super::nerr("set_variant", e))
    }

    // ── MCP tool bridge ───────────────────────────────────────────────────────

    /// Await the reactive engine becoming ready for `block_id`, then return its
    /// current `ViewModel` snapshot as a JSON string. Up to 5 s timeout.
    pub(super) fn snapshot_view(block_id: String) -> napi::Result<String> {
        let (reactive, runtime) = reactive_and_rt("snapshot_view")?;
        // ALLOW(entity_uri_from_raw): NAPI/FFI block_id String from JS worker caller
        let block_uri = EntityUri::from_raw(&block_id);
        runtime
            .block_on(super::await_ready_within(
                &holon_api::SystemClock,
                &format!("snapshot_view {block_id}"),
                std::time::Duration::from_secs(5),
                reactive.await_ready(&block_uri),
            ))
            .map_err(|e| super::nerr("await_ready", e))?;
        let snapshot = reactive.snapshot(&block_uri);
        serde_json::to_string(&snapshot).map_err(|e| super::nerr("serialize snapshot", e))
    }

    /// Dispatch an MCP tool call by name, accepting args as a JSON string and
    /// returning the result as a JSON string. Used by the browser relay bridge.
    pub(super) fn mcp_tool(name: String, args_json: String) -> napi::Result<String> {
        let args: serde_json::Value =
            serde_json::from_str(&args_json).map_err(|e| super::nerr("parse args", e))?;

        let guard = slot().lock();
        let state = guard
            .as_ref()
            .ok_or_else(|| super::nerr(&name, "engine not initialized"))?;
        let engine = state.engine.clone();
        let runtime = state.runtime.clone();
        let reactive = state.reactive.clone();
        let driver = state.driver.clone();
        let block_query = state.block_query.clone();
        drop(guard);

        let service = HolonService::new(engine.clone());

        // Suppress the page's rAF tick pump for the duration of this dispatch
        // (prevents a nested `block_on`; see `ENGINE_BUSY`).
        let _busy = BusyGuard::acquire();
        let result = dispatch_mcp_tool(
            &name,
            args,
            &engine,
            &service,
            &reactive,
            &runtime,
            &driver,
            &block_query,
        )
        .map_err(|e| napi::Error::from_reason(format!("mcp_tool::{name}: {e}")))?;

        serde_json::to_string(&result).map_err(|e| super::nerr("serialize result", e))
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_mcp_tool(
        name: &str,
        args: serde_json::Value,
        engine: &Arc<BackendEngine>,
        service: &HolonService,
        reactive: &Arc<ReactiveEngine>,
        runtime: &Arc<tokio::runtime::Runtime>,
        driver: &Arc<ReactiveEngineDriver>,
        block_query: &Arc<TursoBlockQuerySource>,
    ) -> anyhow::Result<serde_json::Value> {
        match name {
            "execute_query" => {
                let query = req_str(&args, "query")?;
                let language = args
                    .get("language")
                    .and_then(|v| v.as_str())
                    .unwrap_or("holon_sql")
                    .to_string();
                let lang = language.parse::<QueryLanguage>()?;
                let params = parse_params(&args)?;
                let context_id = args
                    .get("context_id")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                let context_parent_id = args
                    .get("context_parent_id")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);

                let result = runtime.block_on(async {
                    let context = service
                        .build_context(context_id.as_deref(), context_parent_id.as_deref())
                        .await?;
                    service.execute_query(&query, lang, params, context).await
                })?;

                let rows: Vec<serde_json::Value> = result
                    .rows
                    .iter()
                    .map(super::row_to_json)
                    .collect::<Result<_, _>>()
                    .map_err(|e| anyhow::anyhow!("a result row has no JSON form: {e}"))?;
                let count = rows.len();
                Ok(serde_json::json!({
                    "rows": rows,
                    "row_count": count,
                    "duration_ms": result.duration.as_secs_f64() * 1000.0,
                }))
            }

            "execute_raw_sql" => {
                let sql = req_str(&args, "sql")?;
                let params = parse_params(&args)?;
                let result = runtime.block_on(service.execute_raw_sql(&sql, params))?;
                let rows: Vec<serde_json::Value> = result
                    .rows
                    .iter()
                    .map(super::row_to_json)
                    .collect::<Result<_, _>>()
                    .map_err(|e| anyhow::anyhow!("a result row has no JSON form: {e}"))?;
                let count = rows.len();
                Ok(serde_json::json!({"rows": rows, "row_count": count}))
            }

            "compile_query" => {
                let query = req_str(&args, "query")?;
                let language = req_str(&args, "language")?;
                let lang = language.parse::<QueryLanguage>()?;
                let compiled = service.compile_query(&query, lang)?;
                Ok(serde_json::json!({"compiled_sql": compiled, "render_spec": null}))
            }

            "query_history" => {
                // Parse-don't-validate: deny_unknown_fields makes a misspelled
                // filter key a loud error, never a silently-ignored filter.
                let query_args: holon_api::HistoryQueryArgs = serde_json::from_value(args)?;
                let filter = query_args.into_query();
                if query_args.count {
                    let n = runtime.block_on(service.count_history(&filter))?;
                    Ok(serde_json::json!({ "count": n }))
                } else {
                    let events = runtime.block_on(service.query_history(&filter))?;
                    let row_count = events.len();
                    Ok(serde_json::json!({ "events": events, "row_count": row_count }))
                }
            }

            "list_tables" => {
                let listing = runtime.block_on(service.list_tables())?;
                let tables: Vec<serde_json::Value> = listing
                    .tables
                    .iter()
                    .map(|t| serde_json::json!({"name": t.name, "type": "table", "definition": t.definition}))
                    .collect();
                let views: Vec<serde_json::Value> = listing
                    .views
                    .iter()
                    .map(|v| serde_json::json!({"name": v.name, "type": "view", "definition": v.definition}))
                    .collect();
                let matviews: Vec<serde_json::Value> = listing
                    .materialized_views
                    .iter()
                    .map(|m| serde_json::json!({"name": m.name, "type": "materialized_view", "definition": m.definition}))
                    .collect();
                Ok(serde_json::json!({
                    "tables": tables,
                    "views": views,
                    "materialized_views": matviews,
                }))
            }

            "create_table" => {
                let table_name = req_str(&args, "table_name")?;
                let cols_val = args
                    .get("columns")
                    .and_then(|v| v.as_array())
                    .ok_or_else(|| anyhow::anyhow!("missing required field 'columns'"))?;
                let cols: Vec<holon::api::holon_service::ColumnDef> = cols_val
                    .iter()
                    .enumerate()
                    .map(|(i, c)| -> anyhow::Result<_> {
                        let obj = c.as_object().ok_or_else(|| {
                            anyhow::anyhow!("column {i} must be a JSON object, got {c}")
                        })?;
                        let str_field = |field: &str| -> anyhow::Result<String> {
                            obj.get(field)
                                .and_then(|v| v.as_str())
                                .map(str::to_string)
                                .ok_or_else(|| {
                                    anyhow::anyhow!(
                                        "column {i}: missing required string field '{field}'"
                                    )
                                })
                        };
                        let primary_key = match obj.get("primary_key") {
                            None | Some(serde_json::Value::Null) => false,
                            Some(v) => v.as_bool().ok_or_else(|| {
                                anyhow::anyhow!(
                                    "column {i}: 'primary_key' must be a boolean, got {v}"
                                )
                            })?,
                        };
                        let default = match obj.get("default") {
                            None | Some(serde_json::Value::Null) => None,
                            Some(v) => Some(
                                v.as_str()
                                    .ok_or_else(|| {
                                        anyhow::anyhow!(
                                            "column {i}: 'default' must be a string, got {v}"
                                        )
                                    })?
                                    .to_string(),
                            ),
                        };
                        Ok(holon::api::holon_service::ColumnDef {
                            name: str_field("name")?,
                            sql_type: str_field("sql_type")?,
                            primary_key,
                            default,
                        })
                    })
                    .collect::<anyhow::Result<_>>()?;
                runtime.block_on(service.create_table(&table_name, &cols))?;
                Ok(serde_json::json!({"success": true}))
            }

            "insert_data" => {
                let table_name = req_str(&args, "table_name")?;
                let rows_val = args
                    .get("rows")
                    .and_then(|v| v.as_array())
                    .ok_or_else(|| anyhow::anyhow!("missing required field 'rows'"))?;
                let rows: Vec<HashMap<String, Value>> = rows_val
                    .iter()
                    .enumerate()
                    .map(|(i, row)| {
                        row.as_object()
                            .map(|obj| {
                                obj.iter()
                                    .map(|(k, v)| (k.clone(), Value::from_json_value(v.clone())))
                                    .collect()
                            })
                            .ok_or_else(|| {
                                anyhow::anyhow!("row {i} must be a JSON object, got {row}")
                            })
                    })
                    .collect::<anyhow::Result<_>>()?;
                let count = runtime.block_on(service.insert_data(&table_name, &rows))?;
                Ok(serde_json::json!({"inserted": count}))
            }

            "drop_table" => {
                let table_name = req_str(&args, "table_name")?;
                runtime.block_on(service.drop_table(&table_name))?;
                Ok(serde_json::json!({"success": true}))
            }

            "watch_query" => {
                use futures::StreamExt as _;

                let query = req_str(&args, "query")?;
                let language = args
                    .get("language")
                    .and_then(|v| v.as_str())
                    .unwrap_or("holon_prql")
                    .to_string();
                let lang = language.parse::<QueryLanguage>()?;
                let params = parse_params(&args)?;

                let mut stream =
                    runtime.block_on(service.query_and_watch(&query, lang, params, None))?;

                // First batch delivers initial data (Created items).
                let initial_rows: Vec<StorageEntity> = runtime.block_on(async {
                    if let Some(first_batch) = stream.next().await {
                        first_batch
                            .inner
                            .items
                            .into_iter()
                            .filter_map(|rc| {
                                if let Change::Created { data, .. } = rc.change {
                                    Some(data)
                                } else {
                                    None
                                }
                            })
                            .collect()
                    } else {
                        vec![]
                    }
                });

                let json_initial: Vec<serde_json::Value> = initial_rows
                    .iter()
                    .map(super::row_to_json)
                    .collect::<Result<_, _>>()
                    .map_err(|e| anyhow::anyhow!("a result row has no JSON form: {e}"))?;

                let watch_id = format!(
                    "mcp-watch-{}",
                    MCP_WATCH_COUNTER.fetch_add(1, Ordering::Relaxed)
                );
                let pending = Arc::new(parking_lot::Mutex::new(Vec::<super::McpPending>::new()));
                let pending_clone = pending.clone();

                // Drain task: accumulates CDC batches into the pending buffer.
                // Only runs when block_on is called (current-thread runtime).
                let task = runtime.spawn(async move {
                    use futures::StreamExt as _;
                    while let Some(batch) = stream.next().await {
                        super::buffer_mcp_batch(
                            &mut pending_clone.lock(),
                            batch.metadata.degraded,
                            batch
                                .inner
                                .items
                                .into_iter()
                                .map(|row_change| row_change.change),
                        );
                    }
                });

                mcp_watches().lock().insert(
                    watch_id.clone(),
                    McpWatchEntry {
                        pending,
                        _task: task,
                    },
                );

                Ok(serde_json::json!({"watch_id": watch_id, "initial_data": json_initial}))
            }

            "poll_changes" => {
                let watch_id = req_str(&args, "watch_id")?;
                // Yield to the reactor so drain tasks can process any ready CDC events.
                runtime.block_on(async { tokio::time::sleep(std::time::Duration::ZERO).await });
                let guard = mcp_watches().lock();
                let entry = guard
                    .get(&watch_id)
                    .ok_or_else(|| anyhow::anyhow!("watch '{}' not found", watch_id))?;
                let poll = super::take_mcp_poll(&mut entry.pending.lock());
                Ok(poll)
            }

            "stop_watch" => {
                let watch_id = req_str(&args, "watch_id")?;
                mcp_watches().lock().remove(&watch_id);
                Ok(serde_json::json!({"success": true}))
            }

            "describe_ui" => {
                let block_id = req_str(&args, "block_id")?;
                let format = args
                    .get("format")
                    .and_then(|v| v.as_str())
                    .unwrap_or("text")
                    .to_string();
                // ALLOW(entity_uri_from_raw): block_id from MCP args JSON
                let block_uri = EntityUri::from_raw(&block_id);
                runtime
                    .block_on(super::await_ready_within(
                        &holon_api::SystemClock,
                        &format!("describe_ui {block_id}"),
                        std::time::Duration::from_secs(5),
                        reactive.await_ready(&block_uri),
                    ))
                    .map_err(|e| super::nerr("await_ready", e))?;
                // `snapshot_resolved`, not raw `snapshot`: the RESOLVED tree
                // round-trips as a `ViewModel` for the live-MCP twin's
                // `refresh_ui`, whereas `snapshot` leaves unresolved
                // `live_block` placeholders that do not deserialize.
                //
                // DIVERGES from the native `describe_ui` (frontends/mcp): that
                // one then runs `describe_ui_expand::resolve_deferred`, so it
                // resolves a `live_query`'s rows and marks whatever it could
                // not resolve. This handler does neither, so a `live_query`
                // here still yields the interpreter's empty prototype — the
                // BugFunnel 2026-08-02 PERCEPTION defect, unfixed on this path.
                let snapshot = reactive.snapshot_resolved(&block_uri);
                if format == "json" {
                    // Return the ViewModel as a JSON VALUE (object), NOT a
                    // `Value::String(json_text)`: the outer `mcp_tool` re-runs
                    // `serde_json::to_string` on this result, so a string would
                    // arrive DOUBLE-encoded as "{...}" and the twin's
                    // `refresh_ui` (`from_str::<ViewModel>`) fails with
                    // "invalid type: string". A bare object round-trips.
                    Ok(serde_json::to_value(&snapshot)?)
                } else {
                    Ok(serde_json::Value::String(snapshot.pretty_print(0)))
                }
            }

            "rank_tasks" => {
                let result = runtime.block_on(service.rank_tasks())?;
                let tasks: Vec<serde_json::Value> = result
                    .ranked
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        serde_json::json!({
                            "rank": i + 1,
                            "block_id": t.block_id,
                            "label": t.label,
                            "delta_obj": t.delta_obj,
                            "delta_per_minute": t.delta_per_minute,
                            "duration_minutes": t.duration_minutes,
                        })
                    })
                    .collect();
                let waiting: Vec<serde_json::Value> = result
                    .waiting
                    .iter()
                    .map(|task| {
                        let targets = task.open_targets.iter().map(|target| {
                            serde_json::json!({
                                "block_id": target.block_id,
                                "reason": target.reason.as_str(),
                                "circle": target.reason.circle_members(),
                            })
                        });
                        serde_json::json!({
                            "block_id": task.block_id,
                            "label": task.label,
                            "open_targets": targets.collect::<Vec<_>>(),
                        })
                    })
                    .collect();
                let refused: Vec<serde_json::Value> = result
                    .refused
                    .iter()
                    .map(|task| {
                        serde_json::json!({
                            "block_id": task.block_id,
                            "label": task.label,
                            "error": task.error,
                        })
                    })
                    .collect();
                Ok(serde_json::json!({
                    "tasks": tasks,
                    "waiting": waiting,
                    "refused": refused,
                    "mental_slots": {
                        "occupied": result.mental_slots.occupied,
                        "capacity": result.mental_slots.capacity,
                    },
                }))
            }

            "undo" => {
                let outcome = runtime.block_on(service.undo())?;
                let success = outcome.applied();
                let message = match outcome {
                    holon_api::UndoOutcome::Applied => "Undo successful".to_string(),
                    holon_api::UndoOutcome::Empty => "Nothing to undo".to_string(),
                    holon_api::UndoOutcome::StaleDropped { reason } => {
                        format!("Undo skipped (stale): {reason}")
                    }
                    holon_api::UndoOutcome::NoChange => {
                        "Undo made no change (the entry's inverse was a no-op)".to_string()
                    }
                };
                Ok(serde_json::json!({ "success": success, "message": message }))
            }
            "redo" => {
                let outcome = runtime.block_on(service.redo())?;
                let success = outcome.applied();
                let message = match outcome {
                    holon_api::UndoOutcome::Applied => "Redo successful".to_string(),
                    holon_api::UndoOutcome::Empty => "Nothing to redo".to_string(),
                    holon_api::UndoOutcome::StaleDropped { reason } => {
                        format!("Redo skipped (stale): {reason}")
                    }
                    holon_api::UndoOutcome::NoChange => {
                        "Redo made no change (the entry's forward op was a no-op)".to_string()
                    }
                };
                Ok(serde_json::json!({ "success": success, "message": message }))
            }
            "can_undo" => {
                let available = runtime.block_on(async { service.can_undo().await });
                Ok(serde_json::json!({"available": available}))
            }
            "can_redo" => {
                let available = runtime.block_on(async { service.can_redo().await });
                Ok(serde_json::json!({"available": available}))
            }

            "list_operations" => {
                let entity_name = req_entity(&args)?;
                let ops = runtime.block_on(service.available_operations(entity_name.as_str()));
                Ok(serde_json::to_value(&ops)?)
            }

            "execute_operation" => {
                // HAZARD FIX (frontends/dioxus-web/README.md:313-318): the raw
                // `service.execute_operation` path `block_on`s the very runtime
                // the intent chains advance on, giving unspecified cross-lane
                // ordering. Route the write through the ORDERED reactive seam —
                // `ReactiveEngineDriver::synthetic_dispatch` →
                // `ReactiveEngine::dispatch_intent_sync`. This is NOT the
                // fire-and-forget `engine_dispatch_intents` chain lane (that
                // reroute is explicitly forbidden by ruling). The only twin
                // caller is the navigate-focus write, which ignores the result.
                let entity_name = req_str(&args, "entity_name")?;
                let operation = req_str(&args, "operation")?;
                let params = parse_params(&args)?;
                runtime.block_on(driver.synthetic_dispatch(&entity_name, &operation, params))?;
                Ok(serde_json::Value::Null)
            }

            "list_commands" => {
                let block_id = req_str(&args, "block_id")?;
                let filter = args
                    .get("filter")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let block_uri = EntityUri::parse(&block_id)?;

                let block_result = runtime.block_on(service.execute_raw_sql(
                    &format!("SELECT * FROM {BLOCK_READ_TABLE} WHERE id = $1"), // ALLOW(sql): pre-existing direct read; worker bootstraps from a snapshot before BackendEngine routes exist
                    HashMap::from([("1".to_string(), Value::String(block_uri.to_string()))]),
                ))?;

                // `StorageEntity` keys are `Arc<str>`; the profile resolver and
                // command builder take `&HashMap<String, Value>`, so re-key here.
                let context_params: HashMap<String, Value> = block_result
                    .rows
                    .first()
                    .ok_or_else(|| anyhow::anyhow!("block '{}' not found", block_id))?
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.clone()))
                    .collect();

                let profile = engine.profile_resolver().resolve(&context_params);
                let entity_name = profile.name.clone();

                let ops = runtime.block_on(service.available_operations(&entity_name));
                let wirings: Vec<holon_api::render_types::OperationWiring> = ops
                    .into_iter()
                    .map(|d| holon_api::render_types::OperationWiring {
                        modified_param: String::new(),
                        descriptor: d,
                    })
                    .collect();

                let commands =
                    CommandProvider::build_command_items(&wirings, &context_params, &filter);
                let result: Vec<serde_json::Value> = commands
                    .iter()
                    .map(|item| {
                        serde_json::json!({
                            "name": item.id,
                            "display_name": item.label,
                            "entity_name": entity_name,
                        })
                    })
                    .collect();
                Ok(serde_json::to_value(result)?)
            }

            "execute_command" => {
                let block_id = req_str(&args, "block_id")?;
                let command_name = req_str(&args, "command_name")?;
                let entity_name = req_entity(&args)?;
                let mut storage_entity = parse_storage_entity(&args)?;
                storage_entity
                    .entry("id".into())
                    .or_insert_with(|| Value::String(block_id.clone()));
                let result = runtime.block_on(service.execute_operation(
                    &entity_name,
                    &command_name,
                    storage_entity,
                ))?;
                Ok(serde_json::to_value(super::op_wire_response(
                    "execute_command",
                    &result,
                ))?)
            }

            "click" => {
                let entity_id = req_str(&args, "entity_id")?;
                let region = args
                    .get("region")
                    .and_then(|v| v.as_str())
                    .unwrap_or("main");
                runtime.block_on(driver.click_entity(&EntityUri::parse(&entity_id)?, region))?;
                Ok(serde_json::json!({"clicked_entity": entity_id, "region": region}))
            }

            "type_text" => {
                let text = req_str(&args, "text")?;
                let mods: Vec<String> = args
                    .get("modifiers")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|m| m.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                let mod_refs: Vec<&str> = mods.iter().map(String::as_str).collect();
                runtime.block_on(driver.send_raw_keystroke(&text, &mod_refs))?;
                Ok(serde_json::json!({"keystrokes_sent": 1}))
            }

            "insert_text" => {
                let text = req_str(&args, "text")?;
                runtime.block_on(driver.insert_text(&text))?;
                Ok(serde_json::json!({"inserted_text": text}))
            }

            "list_keybindings" => {
                let bindings: Vec<serde_json::Value> = reactive
                    .key_bindings_snapshot()
                    .into_iter()
                    .map(|(action, chord)| {
                        let keys: Vec<String> = chord.0.iter().map(|k| k.to_string()).collect();
                        serde_json::json!({ "action": action, "chord": keys })
                    })
                    .collect();
                Ok(serde_json::json!({ "bindings": bindings }))
            }

            "send_key_chord" => {
                let entity_id = req_str(&args, "entity_id")?;
                let keys = args
                    .get("keys")
                    .and_then(|v| v.as_array())
                    .ok_or_else(|| anyhow::anyhow!("missing required field 'keys'"))?;
                let mut key_set = std::collections::BTreeSet::new();
                for k in keys {
                    let s = k.as_str().ok_or_else(|| {
                        anyhow::anyhow!("'keys' entries must be strings, got {k}")
                    })?;
                    key_set.insert(parse_wire_key(s)?);
                }
                let chord = holon_api::KeyChord(key_set);
                let root = holon_api::root_layout_block_uri();
                // The headless driver ignores the passed tree (re-derives it from
                // `root` via `snapshot_reactive`), so a default tree is correct.
                let tree = ReactiveViewModel::default();
                let ok = runtime.block_on(driver.send_key_chord(
                    &root,
                    &tree,
                    &EntityUri::parse(&entity_id)?,
                    &chord,
                    HashMap::new(),
                ))?;
                Ok(if ok {
                    serde_json::json!({"action": "handled"})
                } else {
                    serde_json::json!({"action": "none"})
                })
            }

            "await_quiescence" => {
                let budget_ms = args
                    .get("budget_ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(30000);
                // SqlOnly worker: the only convergence signal is the CDC
                // watermark (no Loro, no org writeback). The current-thread
                // runtime has no background driver, so drive the reactor with a
                // short `block_on` sleep each iteration, then sample the
                // watermark. Converged = watermark unchanged for a continuous
                // 50ms window; fail loud on budget exhaustion.
                let start = std::time::Instant::now();
                let mut last = engine.db_handle().cdc_emitted_watermark();
                let mut stable_since = std::time::Instant::now();
                loop {
                    // The sleep future MUST be constructed INSIDE the runtime
                    // context (block_on's async block), else `tokio::time::sleep`
                    // panics "no reactor running" — see the working `describe_ui`
                    // `timeout` pattern.
                    runtime.block_on(async {
                        tokio::time::sleep(std::time::Duration::from_millis(2)).await
                    });
                    let now_wm = engine.db_handle().cdc_emitted_watermark();
                    if now_wm != last {
                        last = now_wm;
                        stable_since = std::time::Instant::now();
                    }
                    if stable_since.elapsed() >= std::time::Duration::from_millis(50) {
                        return Ok(serde_json::json!({
                            "converged": true,
                            "waited_ms": start.elapsed().as_millis() as u64,
                            "signals": ["cdc"],
                        }));
                    }
                    if start.elapsed().as_millis() as u64 >= budget_ms {
                        return Err(anyhow::anyhow!(
                            "await_quiescence: CDC watermark still moving after {budget_ms}ms"
                        ));
                    }
                }
            }

            "debug_pbt_snapshot" => {
                let focused_block =
                    holon_frontend::reactive::BuilderServices::focused_block(&**reactive)
                        .map(|b| b.to_string());
                let snapshot = runtime
                    .block_on(block_query.snapshot())
                    .map_err(|e| anyhow::anyhow!("debug_pbt_snapshot: block snapshot: {e}"))?;
                let live_blocks: Vec<serde_json::Value> = snapshot
                    .iter_blocks()
                    .map(|b| serde_json::to_value(holon_api::block::BlockWire::from(b)))
                    .collect::<Result<_, _>>()?;
                let focus_roots: Vec<serde_json::Value> =
                    holon_core::storage::BlockQuery::focus_roots(&snapshot)
                        .into_iter()
                        .map(|fr| serde_json::json!({"region": fr.region, "root_id": fr.root_id}))
                        .collect();
                Ok(serde_json::json!({
                    "live_blocks": live_blocks,
                    "focus_roots": focus_roots,
                    "focused_block": focused_block,
                    "loro_had_errors": false,
                    "lamport_height": null,
                    "loro_tree_children": {},
                }))
            }

            "reset_vault" => {
                // Accept the `files` array (name/content) the twin sends but
                // IGNORE `content`: the wasm worker has no org parser
                // (holon-orgmode won't build on wasm). Interim per orchestrator
                // ruling 2026-07-19 — pending a wasm org parser, the seed is
                // hardcoded raw-SQL mirroring scripts/seed_wide/*.org, kept from
                // drifting by the native drift-guard test in
                // holon-integration-tests (seed_wide_matches_worker_seed).
                let _files = args.get("files");
                // Tear down the OLD state (releases Turso/OPFS handles) and
                // rebuild against a fresh in-memory DB for guaranteed per-case
                // isolation — avoids OPFS-delete gymnastics. Operate on `slot`
                // directly: the `engine`/`runtime` passed into this fn are the
                // STALE torn-down handles and must not be reused past here.
                {
                    let _ = slot().lock().take();
                }
                mcp_watches().lock().clear();
                crate::subscriptions::clear();
                let st = build_engine_state(":memory:".to_string())
                    .map_err(|e| anyhow::anyhow!("reset_vault: build_engine_state: {e}"))?;
                // Seed the structural working page + journals on the NEW state's
                // runtime (build_engine_state already ran seed_default_layout).
                st.runtime
                    .block_on(async {
                        seed::seed_structural(&st.engine).await?;
                        seed::seed_journals(&st.engine).await
                    })
                    .map_err(|e| anyhow::anyhow!("reset_vault: seed: {e}"))?;
                // Self-check against the fresh DB: collect every block_raw id and
                // fail loud unless the structural working blocks landed.
                let ids: Vec<String> = st.runtime.block_on(async {
                    let svc = HolonService::new(st.engine.clone());
                    let res = svc
                        .execute_raw_sql(
                            &format!(
                                // ALLOW(sql): reset_vault self-check enumerating the rebuilt
                                // vault's block ids, via the sanctioned HolonService raw-SQL seam
                                "SELECT id FROM {} ORDER BY id",
                                holon::storage::BLOCK_WRITE_TABLE
                            ),
                            HashMap::new(),
                        )
                        .await?;
                    let ids: Vec<String> = res
                        .rows
                        .iter()
                        .filter_map(|row| {
                            row.get("id")
                                .and_then(|v| v.as_string())
                                .map(str::to_string)
                        })
                        .collect();
                    Ok::<_, anyhow::Error>(ids)
                })?;
                for expected in ["block:parent", "block:c1", "block:c2"] {
                    anyhow::ensure!(
                        ids.iter().any(|id| id == expected),
                        "reset_vault self-check: rebuilt vault missing working block {expected:?} \
                         (block_raw_ids = {ids:?}) — the seed did not land deterministically"
                    );
                }
                let n = ids.len();
                install(st);
                Ok(serde_json::json!({
                    "reset": true,
                    "block_raw_count": n,
                    "block_raw_ids": ids,
                }))
            }

            // Loro/org tools and GPUI-specific tools are not available in the browser worker.
            "inspect_loro_blocks"
            | "diff_loro_sql"
            | "list_loro_documents"
            | "read_org_file"
            | "render_org"
            | "create_entity_type"
            | "screenshot"
            | "scroll"
            | "send_navigation"
            | "describe_navigation" => Err(anyhow::anyhow!(
                "tool '{}' is not available in browser worker mode",
                name
            )),

            _ => Err(anyhow::anyhow!("unknown tool '{}'", name)),
        }
    }

    /// Parse a wire key name into a `holon_api::Key`, through the same name
    /// table `list_keybindings` emits and the native `frontends/mcp` parses.
    fn parse_wire_key(s: &str) -> anyhow::Result<holon_api::Key> {
        s.parse::<holon_api::Key>().map_err(|e| anyhow::anyhow!(e))
    }

    fn req_str(args: &serde_json::Value, field: &str) -> anyhow::Result<String> {
        args.get(field)
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("missing required field '{}'", field))
    }

    fn req_entity(args: &serde_json::Value) -> anyhow::Result<EntityName> {
        let raw = req_str(args, "entity_name")?;
        raw.parse::<EntityName>()
            .map_err(|e| anyhow::anyhow!("`entity_name`: {e}"))
    }

    fn parse_params(args: &serde_json::Value) -> anyhow::Result<HashMap<String, Value>> {
        match args.get("params") {
            None | Some(serde_json::Value::Null) => Ok(HashMap::new()),
            Some(serde_json::Value::Object(obj)) => Ok(obj
                .iter()
                .map(|(k, v)| (k.clone(), Value::from_json_value(v.clone())))
                .collect()),
            Some(other) => Err(anyhow::anyhow!(
                "'params' must be a JSON object, got {other}"
            )),
        }
    }

    fn parse_storage_entity(args: &serde_json::Value) -> anyhow::Result<StorageEntity> {
        match args.get("params") {
            None | Some(serde_json::Value::Null) => Ok(StorageEntity::default()),
            Some(serde_json::Value::Object(obj)) => Ok(obj
                .iter()
                .map(|(k, v)| (k.as_str().into(), Value::from_json_value(v.clone())))
                .collect()),
            Some(other) => Err(anyhow::anyhow!(
                "'params' must be a JSON object, got {other}"
            )),
        }
    }
}

// ──────────────────────────────────────────────────────────────────────────
// Phase 3 — napi exports for BackendEngine + ReactiveEngine
// ──────────────────────────────────────────────────────────────────────────
//
// All engine-facing exports live under one `cfg(feature = "browser")`
// gate to avoid repeating the attribute on every function.

#[cfg(feature = "browser")]
mod engine_exports {
    use super::backend;

    /// `utc_offset_seconds` is the viewer's offset from UTC (JS
    /// `-getTimezoneOffset() * 60`). Required, not derived: wasm32 has no tz
    /// database, so the page is the only source of the viewer's calendar day.
    #[napi_derive::napi]
    pub fn engine_init(db_path: String, utc_offset_seconds: i32) -> napi::Result<()> {
        backend::init(db_path, utc_offset_seconds)
    }

    /// Tear down the engine so Turso releases its OPFS file handles (B2). Call
    /// this from JS BEFORE closing the OPFS sync-access handles and deleting
    /// the db/wal files — deleting them while the worker holds sync handles
    /// fails with `NoModificationAllowedError`. The page should reload
    /// afterwards.
    #[napi_derive::napi]
    pub fn engine_reset_storage() -> napi::Result<()> {
        backend::reset_storage()
    }

    #[napi_derive::napi]
    pub fn engine_execute_query(sql: String) -> napi::Result<String> {
        backend::execute_query(sql)
    }

    /// Execute a DDL/DML statement. Returns `()` — affected row count is
    /// not exposed yet (see `backend::execute_sql`).
    #[napi_derive::napi]
    pub fn engine_execute_sql(sql: String) -> napi::Result<()> {
        backend::execute_sql(sql)
    }

    /// B2 validation: run `watch_live` on the root layout block and return
    /// the root node variant tag.
    #[napi_derive::napi]
    pub fn engine_reactive_check() -> napi::Result<String> {
        backend::reactive_check()
    }

    /// Drive the current-thread runtime for `budget_ms` milliseconds so
    /// spawned tasks (notably `watch_view` drains) can progress. Must be
    /// called periodically from JS (`setInterval` / `requestAnimationFrame`
    /// / after every RPC) — nothing runs without a `block_on` caller.
    ///
    /// Returns the engine generation, which changes when the engine underneath
    /// the caller has been swapped (`reset_vault`).
    #[napi_derive::napi]
    pub fn engine_tick(budget_ms: u32) -> napi::Result<u32> {
        backend::tick(budget_ms)
    }

    /// Start watching `block_id` for `ViewModel` changes.
    ///
    /// `callback` receives a single string argument — the full JSON-serialized
    /// `ViewModel` snapshot — on every structural or data change. Bursts
    /// are coalesced to the latest value.
    ///
    /// Returns a `u32` handle to pass to `engine_drop_subscription`. The
    /// handle is registered BEFORE the drain task is spawned, so JS can
    /// rely on the returned value without any ordering dance.
    #[napi_derive::napi]
    pub fn engine_watch_view(
        block_id: String,
        callback: napi::bindgen_prelude::Function<'_, (String,), ()>,
    ) -> napi::Result<u32> {
        backend::watch_view(block_id, callback)
    }

    /// Cancel a subscription created by `engine_watch_view`. No-op if the
    /// stream already ended naturally.
    #[napi_derive::napi]
    pub fn engine_drop_subscription(handle: u32) {
        backend::drop_subscription(handle)
    }

    /// Execute a holon operation and return the result as a JSON string.
    ///
    /// - `entity`: entity name (e.g. `"block"`)
    /// - `op`: operation name (e.g. `"update"`, `"delete"`, `"create"`)
    /// - `params_json`: JSON-encoded `{ key: value }` params map
    ///
    /// Returns the JSON-serialized `Option<Value>` result: `"null"` when
    /// the operation returns nothing, or a JSON-encoded `Value` otherwise.
    #[napi_derive::napi]
    pub fn engine_execute_operation(
        entity: String,
        op: String,
        params_json: String,
    ) -> napi::Result<String> {
        backend::execute_operation(entity, op, params_json)
    }

    /// Dispatch an ordered chain of operation intents through the
    /// ReactiveEngine (the GPUI-parity seam: focus mirroring, structural
    /// focus from split/join results, preference routing). Fire-and-forget;
    /// the chain advances on subsequent `engine_tick` calls.
    ///
    /// `intents_json` is a JSON array:
    /// `[{"entity":"block","op":"split_block","params":{"id":"block:x","
    /// position":5}}, …]`
    #[napi_derive::napi]
    pub fn engine_dispatch_intents(intents_json: String) -> napi::Result<()> {
        backend::dispatch_intents(intents_json)
    }

    /// Push the page viewport (CSS px + devicePixelRatio) into the engine so
    /// `if_space(...)` container queries stop falling back to desktop-first.
    /// Call on mount and on every resize.
    #[napi_derive::napi]
    pub fn engine_set_viewport(
        width_px: f64,
        height_px: f64,
        scale_factor: f64,
    ) -> napi::Result<()> {
        backend::set_viewport(width_px, height_px, scale_factor)
    }

    /// Set the in-memory editor focus (ADR 0010). `block_id: None` clears
    /// focus; `caret_offset` arms the one-shot caret seed for the editor
    /// that mounts for the block.
    #[napi_derive::napi]
    pub fn engine_set_focus(
        block_id: Option<String>,
        caret_offset: Option<u32>,
    ) -> napi::Result<()> {
        backend::set_focus(block_id, caret_offset)
    }

    /// Record an expand/collapse gesture's view-local leg (the store the
    /// `expand_toggle` gate is seeded from). The document leg —
    /// `set_field(collapsed)` — goes through `engine_dispatch_intents`;
    /// `holon_frontend::expand_toggle::expand_toggle_effects` decides both.
    ///
    /// INTERNAL to the expand_toggle affordance — never call it alone; the page
    /// sends both legs through `dispatch_expand_toggle`.
    #[napi_derive::napi]
    pub fn engine_set_block_expanded(block_id: String, expanded: bool) -> napi::Result<()> {
        backend::set_block_expanded(block_id, expanded)
    }

    /// Switch the active render variant for a watched block. Errors if the
    /// block is not currently being watched (see
    /// `ReactiveEngine::set_variant`).
    #[napi_derive::napi]
    pub fn engine_set_variant(block_id: String, variant: String) -> napi::Result<()> {
        backend::set_variant(block_id, variant)
    }

    /// Await the block's reactive ViewModel becoming ready (up to 5 s), then
    /// return the current snapshot as a JSON string.
    ///
    /// Used by the browser MCP relay bridge for the `describe_ui` tool when
    /// called before the block has been watched by any UI component.
    #[napi_derive::napi]
    pub fn engine_snapshot_view(block_id: String) -> napi::Result<String> {
        backend::snapshot_view(block_id)
    }

    /// Dispatch an MCP tool call by name. `args_json` is a JSON object string
    /// with the tool's arguments. Returns the result as a JSON string.
    ///
    /// Used by the Dioxus page relay bridge: it receives `{id, tool,
    /// arguments}` over WebSocket from the native relay, serialises
    /// `arguments` to a JSON string, and calls this function.
    #[napi_derive::napi]
    pub fn engine_mcp_tool(name: String, args_json: String) -> napi::Result<String> {
        backend::mcp_tool(name, args_json)
    }
}

// ──────────────────────────────────────────────────────────────────────────
// Phase 2 — minimal Turso wrapper over OPFS (kept for the smoke harness)
// ──────────────────────────────────────────────────────────────────────────

#[cfg(feature = "browser")]
struct DbState {
    _db: Arc<turso_core::Database>,
    conn: Arc<turso_core::Connection>,
    io: Arc<dyn turso_core::IO>,
}

#[cfg(feature = "browser")]
static DB: OnceLock<Mutex<Option<DbState>>> = OnceLock::new();

#[cfg(feature = "browser")]
fn db_slot() -> &'static Mutex<Option<DbState>> {
    DB.get_or_init(|| Mutex::new(None))
}

fn nerr(label: &str, e: impl std::fmt::Display) -> napi::Error {
    napi::Error::from_reason(format!("{label}: {e}"))
}

/// `Err` naming `what` when `ready` has not completed once `limit` passes, so
/// a caller never takes a not-yet-ready snapshot for the real one. A plain
/// `String` error: a `napi::Error` cannot be dropped in the native test build.
async fn await_ready_within(
    clock: &dyn holon_api::Clock,
    what: &str,
    limit: Duration,
    ready: impl std::future::Future<Output = ()>,
) -> Result<(), String> {
    use holon_api::ClockExt;
    clock
        .timeout(limit, ready)
        .await
        .map_err(|_| format!("{what} not ready within {limit:?}"))
}

/// The wire value of an `OpOutcome` leaving the worker: the operation's raw
/// response, `null` when there is none.
///
/// The projection — rather than serializing `OpOutcome` whole — is what the
/// consumers already expect: the page's JS reads the operation's own result,
/// and the native MCP `execute_command` tool projects the same field
/// (`frontends/mcp/src/tools.rs`). `delivery` therefore cannot ride the wire,
/// so an unproven delivery is disclosed here instead of dropped silently.
fn op_wire_response<'a>(
    label: &str,
    outcome: &'a holon_api::OpOutcome,
) -> &'a Option<holon_api::Value> {
    if let holon_api::Delivery::Unproven { detail } = &outcome.delivery {
        tracing::warn!("[{label}] delivery NOT proven: {detail}");
    }
    &outcome.response
}

/// A `watch_view` emission as the JSON the page receives. An envelope with no
/// JSON form arrives as an error ViewModel naming the cause.
fn watch_envelope_json(
    envelope: &holon_frontend::view_model::WatchEnvelope,
    handle: u32,
) -> String {
    serde_json::to_string(envelope).unwrap_or_else(|e| {
        let message = format!("[watch_view handle={handle}] WatchEnvelope serialize failed: {e}");
        tracing::error!("{message}");
        let error_envelope = holon_frontend::view_model::WatchEnvelope {
            view_model: holon_frontend::view_model::ViewModel::error("watch_view", message),
            focused_block: None,
            caret_offset: None,
        };
        serde_json::to_string(&error_envelope)
            .expect("an error ViewModel carries no Value and always serializes")
    })
}

/// A buffered MCP watch change, the disclosure of one left out of the feed, or
/// a batch's degraded-mode disclosure.
enum McpPending {
    Row(serde_json::Value),
    Omitted(String),
    Degraded(String),
}

fn mcp_pending_change(change: holon_api::Change<holon_api::StorageEntity>) -> McpPending {
    use holon_api::Change;
    let (change_type, entity_id, data) = match change {
        Change::Created { data, .. } => (
            "Created",
            data.get("id").and_then(|v| v.as_string_owned()),
            row_to_json(&data),
        ),
        Change::Updated { id, data, .. } => ("Updated", Some(id), row_to_json(&data)),
        Change::Deleted { id, .. } => ("Deleted", Some(id), Ok(serde_json::Value::Null)),
        Change::FieldsChanged {
            entity_id, fields, ..
        } => (
            "Updated",
            Some(entity_id),
            fields
                .into_iter()
                .map(|(field_name, _old, new_val)| {
                    let json = new_val.try_into_json().map_err(|e| e.under(&field_name))?;
                    Ok((field_name, json))
                })
                .collect::<Result<serde_json::Map<_, _>, holon_api::NotJson>>()
                .map(serde_json::Value::Object),
        ),
    };
    match data {
        Ok(data) => McpPending::Row(serde_json::json!({
            "change_type": change_type,
            "entity_id": entity_id,
            "data": data,
        })),
        Err(e) => McpPending::Omitted(format!(
            "{change_type} of entity {}: {e}",
            entity_id.as_deref().unwrap_or("<no id>")
        )),
    }
}

/// A result row as JSON, refused by the field that has no JSON form.
fn row_to_json(row: &holon_api::StorageEntity) -> Result<serde_json::Value, holon_api::NotJson> {
    row.iter()
        .map(|(k, v)| {
            Ok((
                k.to_string(),
                v.clone().try_into_json().map_err(|e| e.under(k))?,
            ))
        })
        .collect::<Result<serde_json::Map<_, _>, _>>()
        .map(serde_json::Value::Object)
}

fn buffer_mcp_batch(
    pending: &mut Vec<McpPending>,
    degraded: Option<String>,
    changes: impl Iterator<Item = holon_api::Change<holon_api::StorageEntity>>,
) {
    pending.extend(degraded.map(McpPending::Degraded));
    pending.extend(changes.map(mcp_pending_change));
}

/// The `poll_changes` result: the delivered changes, the disclosures of the
/// ones left out, and the degraded-mode notes of their batches.
fn take_mcp_poll(pending: &mut Vec<McpPending>) -> serde_json::Value {
    let mut changes = Vec::new();
    let mut omitted = Vec::new();
    let mut degraded = Vec::new();
    for p in pending.drain(..) {
        match p {
            McpPending::Row(row) => changes.push(row),
            McpPending::Omitted(why) => omitted.push(why),
            McpPending::Degraded(note) => degraded.push(note),
        }
    }
    serde_json::json!({"changes": changes, "omitted": omitted, "degraded": degraded})
}

/// Open (or create) a Turso database at `path` backed by the OPFS IO shim.
/// Re-opening replaces any existing handle. Phase 2 does not yet support
/// multiple databases.
#[cfg(feature = "browser")]
#[napi]
pub fn open_db(path: String) -> napi::Result<()> {
    // NOTE: the Turso IO loop inside the open drives IO completions via
    // `Completion::wait`, which on the OPFS shim returns to JS via
    // `ioNotifier.waitForCompletion()` — already async-safe inside a Web
    // Worker because the worker can block synchronously.
    if holon::storage::turso::wasm_io::registered().is_none() {
        holon::storage::turso::wasm_io::register(turso_browser_shim::opfs());
    }
    let io = holon::storage::turso::wasm_io::registered().expect("registered just above");
    let db = holon::storage::turso::TursoBackend::open_database(&path)
        .map_err(|e| nerr("open_database", e))?;

    let conn = db
        .connect(turso_core::ConnectOpts::new())
        .map_err(|e| nerr("connect", e))?;

    *db_slot().lock() = Some(DbState { _db: db, conn, io });
    Ok(())
}

/// Execute a DDL/DML statement, returning affected row count.
#[cfg(feature = "browser")]
#[napi]
pub fn db_execute(sql: String) -> napi::Result<i64> {
    let guard = db_slot().lock();
    let state = guard
        .as_ref()
        .ok_or_else(|| nerr("db_execute", "db not open"))?;
    let mut stmt = state.conn.prepare(&sql).map_err(|e| nerr("prepare", e))?;
    stmt.run_ignore_rows()
        .map_err(|e| nerr("run_ignore_rows", e))?;
    Ok(state.conn.changes())
}

/// Execute a SELECT and return rows as newline-delimited `|`-joined strings.
/// Phase 2 only needs a string round-trip to prove persistence; a proper
/// typed JSON path lands in Phase 3 alongside the BackendEngine wiring.
#[cfg(feature = "browser")]
#[napi]
pub fn db_query(sql: String) -> napi::Result<String> {
    let guard = db_slot().lock();
    let state = guard
        .as_ref()
        .ok_or_else(|| nerr("db_query", "db not open"))?;
    let mut stmt = state.conn.prepare(&sql).map_err(|e| nerr("prepare", e))?;

    let rows = stmt
        .run_collect_rows()
        .map_err(|e| nerr("run_collect_rows", e))?;

    let mut out = String::new();
    for row in rows {
        for (i, v) in row.iter().enumerate() {
            if i > 0 {
                out.push('|');
            }
            out.push_str(&format!("{v:?}"));
        }
        out.push('\n');
    }
    Ok(out)
}

// ──────────────────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────────────────
//
// Native-only tests. The wasm build has no test harness; these catch
// regressions in the serde glue before they reach the worker build. Run by
// `just check-worker-wasm` — `--no-default-features` is required because
// `browser` pulls the wasm-only Turso IO shim.

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use holon_api::ClockExt;
    use holon_api::SystemClock;
    use holon_api::Value;

    /// `execute_operation` deserializes `params_json` into
    /// `HashMap<String, holon_api::Value>`. `Value` is `#[serde(untagged)]`,
    /// so plain JSON primitives (strings, numbers, bools) must round-trip
    /// without any discriminator tags on the JS side. If this ever breaks
    /// — e.g. someone adds `#[serde(tag = "type")]` to Value — every
    /// frontend call to `engine_execute_operation` starts failing at
    /// runtime. Lock it in here.
    #[test]
    fn execute_operation_params_round_trip_untagged_json() {
        let js_input = r#"{
            "id": "block:foo",
            "content": "hello world",
            "priority": 3,
            "done": true,
            "ratio": 0.5
        }"#;
        let parsed: HashMap<String, Value> =
            serde_json::from_str(js_input).expect("parse params_json");

        assert_eq!(parsed["id"], Value::String("block:foo".into()));
        assert_eq!(parsed["content"], Value::String("hello world".into()));
        assert_eq!(parsed["priority"], Value::Integer(3));
        assert_eq!(parsed["done"], Value::Boolean(true));
        assert_eq!(parsed["ratio"], Value::Float(0.5));
    }

    /// The worker returns the operation's own response, never the `OpOutcome`
    /// envelope. Serializing the envelope instead would hand JS
    /// `{"response":…,"delivery":…}` and break every caller that reads the
    /// result directly.
    #[test]
    fn op_outcome_serializes_as_the_bare_response() {
        let with_value = holon_api::OpOutcome::proven(Some(Value::String("ok".into())));
        assert_eq!(
            serde_json::to_string(super::op_wire_response("t", &with_value)).unwrap(),
            r#""ok""#
        );

        let empty = holon_api::OpOutcome::proven(None);
        assert_eq!(
            serde_json::to_string(super::op_wire_response("t", &empty)).unwrap(),
            "null"
        );
    }

    /// An unproven delivery still yields the bare response — it is disclosed
    /// via WARN, not encoded into the wire value.
    #[test]
    fn unproven_delivery_does_not_change_the_wire_value() {
        let outcome = holon_api::OpOutcome {
            response: Some(Value::String("sent".into())),
            delivery: holon_api::Delivery::Unproven {
                detail: "provider could not confirm".into(),
            },
        };
        assert_eq!(
            serde_json::to_string(super::op_wire_response("t", &outcome)).unwrap(),
            r#""sent""#
        );
    }

    #[test]
    fn a_watch_change_with_no_json_form_is_omitted_by_name_and_the_others_are_delivered() {
        use holon_api::Change;
        use holon_api::ChangeOrigin;
        let origin = || ChangeOrigin::local_with_trace(None, None);
        let row = |id: &str, d: Value| {
            holon_api::StorageEntity::from([
                ("id".into(), Value::String(id.into())),
                ("d".into(), d),
            ])
        };
        let changes = vec![
            Change::Created {
                data: row("ok1", Value::Float(1.5)),
                origin: origin(),
            },
            Change::Created {
                data: row("bad", Value::Float(f64::INFINITY)),
                origin: origin(),
            },
            Change::FieldsChanged {
                entity_id: "bad2".into(),
                fields: vec![("d".into(), Value::Null, Value::Float(f64::NAN))],
                origin: origin(),
            },
            Change::Updated {
                id: "ok2".into(),
                data: row("ok2", Value::Integer(2)),
                origin: origin(),
            },
        ];
        let mut pending = Vec::new();
        super::buffer_mcp_batch(
            &mut pending,
            Some("one row left out".into()),
            changes.into_iter(),
        );
        let poll = super::take_mcp_poll(&mut pending);

        let delivered: Vec<&str> = poll["changes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["entity_id"].as_str().unwrap())
            .collect();
        assert_eq!(delivered, ["ok1", "ok2"], "{poll}");
        let omitted = poll["omitted"].as_array().unwrap();
        assert_eq!(omitted.len(), 2, "{poll}");
        assert!(omitted[0].as_str().unwrap().contains("bad"), "{poll}");
        assert!(omitted[0].as_str().unwrap().contains("'d'"), "{poll}");
        assert!(omitted[1].as_str().unwrap().contains("bad2"), "{poll}");
        assert_eq!(poll["degraded"], serde_json::json!(["one row left out"]));
        assert!(pending.is_empty());
    }

    #[test]
    fn a_non_finite_watch_envelope_is_sent_as_an_error_view_model() {
        use holon_frontend::view_model::ViewKind;
        use holon_frontend::view_model::ViewModel;
        use holon_frontend::view_model::WatchEnvelope;

        let mut view_model = ViewModel::from_kind(ViewKind::Empty);
        view_model.entity = std::sync::Arc::new(HashMap::from([(
            "ratio".to_string(),
            Value::Float(f64::INFINITY),
        )]));
        let envelope = WatchEnvelope {
            view_model,
            focused_block: Some("block:a".to_string()),
            caret_offset: None,
        };

        let json = super::watch_envelope_json(&envelope, 7);
        let sent: WatchEnvelope = serde_json::from_str(&json).expect("the page gets valid JSON");
        match sent.view_model.kind {
            ViewKind::Error { message } => assert!(
                message.contains("handle=7") && message.contains("inf"),
                "the error must name the watch and the value, got {message}"
            ),
            other => panic!("expected an error ViewModel, got {other:?}"),
        }
    }

    /// A null JS value should map to `Value::Null`, not deserialize-fail.
    #[test]
    fn execute_operation_params_accepts_null() {
        let parsed: HashMap<String, Value> =
            serde_json::from_str(r#"{"content": null}"#).expect("parse params_json");
        assert_eq!(parsed["content"], Value::Null);
    }

    /// Nested objects are valid — they come through as `Value::Object`.
    #[test]
    fn execute_operation_params_accepts_nested_object() {
        let parsed: HashMap<String, Value> =
            serde_json::from_str(r#"{"meta": {"k": "v"}}"#).expect("parse params_json");
        match &parsed["meta"] {
            Value::Object(m) => assert_eq!(m["k"], Value::String("v".into())),
            other => panic!("expected Value::Object, got {other:?}"),
        }
    }

    /// Exhaustive over boundary values instead of proptest: this crate is its
    /// own workspace without proptest, and the paused clock makes each pair
    /// deterministic. The timeout polls the future before the deadline, so a
    /// future ready exactly at the limit counts as ready.
    #[tokio::test(start_paused = true)]
    async fn await_ready_within_is_ok_iff_ready_by_the_limit() {
        let ms = [0u64, 1, 4_999, 5_000, 5_001];
        for ready_ms in ms {
            for limit_ms in ms {
                let ready = SystemClock.sleep(Duration::from_millis(ready_ms));
                let result = super::await_ready_within(
                    &SystemClock,
                    "describe_ui block:x",
                    Duration::from_millis(limit_ms),
                    ready,
                )
                .await;
                assert_eq!(
                    result.is_ok(),
                    ready_ms <= limit_ms,
                    "ready after {ready_ms} ms, limit {limit_ms} ms: {result:?}"
                );
            }
        }
        let never = super::await_ready_within(
            &SystemClock,
            "snapshot_view block:x",
            Duration::from_secs(5),
            std::future::pending(),
        )
        .await;
        assert!(never.is_err(), "a future that never completes times out");
    }
}
