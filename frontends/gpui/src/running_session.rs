//! The one Holon session of a process. A mobile process outlives its windows:
//! each new window joins the session that runs, or boots it when none does.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::Once;

use futures::channel::oneshot;
use gpui::AnyWindowHandle;
use gpui::App;
use holon::di::SessionDatabase;
use holon::di::session_database::FREE_WITHIN;
use holon_app::BootComponent;
use holon_app::BootError;
use holon_app::BootStage;
use holon_frontend::FrontendSession;
use holon_frontend::HolonConfig;
use holon_frontend::SessionConfig;
use holon_frontend::reactive::ReactiveEngine;
use holon_frontend::starting::StartStep;
use holon_frontend::starting::Starting;

use crate::geometry::BoundsRegistry;
use crate::start_view::ProcessStart;

/// What every window of the process shares. The runtime and the DI
/// application stay alive for the life of the process.
pub struct RunningSession {
    pub session: Arc<FrontendSession>,
    pub engine: Arc<ReactiveEngine>,
    pub debug: Arc<holon_mcp::server::DebugServices>,
    pub degraded_bus: Arc<holon_conditions::ConditionBus>,
    pub share_backend: Arc<holon_loro::loro_share_backend::LoroShareBackend>,
    pub rt_handle: tokio::runtime::Handle,
    /// Asks the thread that owns the DI application to save and end it.
    end: Mutex<Option<oneshot::Sender<Saved>>>,
}

type Saved = std::sync::mpsc::Sender<anyhow::Result<()>>;

static SESSION: LazyLock<SessionSlot<RunningSession>> =
    LazyLock::new(|| SessionSlot::new(process_start().clone()));

static PROCESS: LazyLock<ProcessStart> =
    LazyLock::new(|| ProcessStart::now(Arc::new(holon_api::SystemClock)));

/// When this process started: the time of the first call, so an entry point
/// calls it first.
pub fn process_start() -> &'static ProcessStart {
    &PROCESS
}

/// The slot of the session of this process.
pub fn session_slot() -> &'static SessionSlot<RunningSession> {
    &SESSION
}

/// Saves the session of this process and ends the process. The calling window
/// stands still until then, so nothing is typed into a session that ends.
pub fn save_and_end_process() -> ! {
    let running = match &*SESSION.state.lock().expect("session slot poisoned") {
        Slot::Running(running) => running.clone(),
        Slot::Empty | Slot::Failed | Slot::Booting(_) => {
            unreachable!("a window asks, and it has a session")
        }
    };
    let end = running.end.lock().expect("session end poisoned").take();
    let (saved, answer) = std::sync::mpsc::channel();
    end.expect("the first ask ends the process")
        .send(saved)
        .expect("the session's thread lives as long as the process");
    let status = match answer.recv() {
        Ok(Ok(())) => 0,
        failed => {
            let report = match failed {
                Ok(Err(e)) => format!("Holon did not save everything when it closed: {e:#}"),
                _ => "Holon stopped with a panic while it saved and closed".to_string(),
            };
            log_error(&report);
            if let Err(e) = holon_frontend::panic_record::record_exit(report) {
                log_error(&format!("the next start cannot show this: {e}"));
            }
            1
        }
    };
    _exit(status)
}

unsafe extern "C" {
    /// Ends the process without the static destructors, which crash beside the
    /// threads of a phone's GPU driver.
    safe fn _exit(status: std::ffi::c_int) -> !;
}

/// Runs `init` for the first window of the process only: the panic hook, the
/// panic record and the logger belong to the process, and a second panic hook
/// would replace the panic record's.
pub fn once_per_process(init: impl FnOnce()) {
    static PROCESS: Once = Once::new();
    PROCESS.call_once(init);
}

/// At most one boot runs, every caller during it gets the same session, and a
/// boot that fails or panics leaves the slot empty for the next caller.
pub struct SessionSlot<T> {
    state: Mutex<Slot<T>>,
    starting: Starting,
    process: ProcessStart,
}

enum Slot<T> {
    /// No boot has run yet.
    Empty,
    Failed,
    Booting(Vec<oneshot::Sender<Arc<T>>>),
    Running(Arc<T>),
}

enum Step<T> {
    Boot(oneshot::Receiver<Result<Arc<T>, BootError>>),
    Wait(oneshot::Receiver<Arc<T>>),
}

impl<T: Send + Sync + 'static> SessionSlot<T> {
    pub fn new(process: ProcessStart) -> Self {
        Self {
            state: Mutex::new(Slot::Empty),
            starting: Starting::default(),
            process,
        }
    }

    /// The step of the boot that runs, for every window that waits for it.
    pub fn starting(&self) -> &Starting {
        &self.starting
    }

    pub fn process(&self) -> &ProcessStart {
        &self.process
    }

    /// The running session, or the result of `boot` when none runs. The boot
    /// starts at the first poll, on its own thread, so the window that awaits
    /// this stays responsive, and a window that ends drops only its wait.
    pub fn join_or_boot(
        &'static self,
        boot: impl FnOnce() -> Result<T, BootError> + Send + 'static,
    ) -> impl Future<Output = Result<Arc<T>, BootError>> {
        let mut boot = Some(boot);
        async move {
            loop {
                let step = {
                    let mut state = self.state.lock().expect("session slot poisoned");
                    match &mut *state {
                        Slot::Running(session) => {
                            log_join("joined");
                            return Ok(session.clone());
                        }
                        Slot::Booting(waiters) => {
                            let (tx, rx) = oneshot::channel();
                            waiters.push(tx);
                            Step::Wait(rx)
                        }
                        Slot::Empty | Slot::Failed => {
                            if matches!(*state, Slot::Failed) {
                                self.process.begins_again();
                            }
                            *state = Slot::Booting(Vec::new());
                            let boot = boot.take().expect("a caller boots at most once");
                            Step::Boot(self.spawn_boot(boot))
                        }
                    }
                };
                match step {
                    Step::Boot(booted) => {
                        log_join("started");
                        return booted.await.expect("the boot thread always answers");
                    }
                    Step::Wait(running) => {
                        if let Ok(session) = running.await {
                            log_join("joined");
                            return Ok(session);
                        }
                        // The boot failed: boot again.
                    }
                }
            }
        }
    }

    fn spawn_boot(
        &'static self,
        boot: impl FnOnce() -> Result<T, BootError> + Send + 'static,
    ) -> oneshot::Receiver<Result<Arc<T>, BootError>> {
        let (tx, rx) = oneshot::channel();
        self.starting.runs(StartStep::Opening);
        std::thread::Builder::new()
            .name("holon-session-boot".into())
            .spawn(move || {
                let booted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(boot))
                    .unwrap_or_else(|payload| {
                        Err(BootError::new(
                            BootComponent::Platform,
                            BootStage::SessionResolve,
                            anyhow::anyhow!("the session boot panicked: {}", panic_text(&*payload)),
                        ))
                    })
                    .map(Arc::new);
                let mut state = self.state.lock().expect("session slot poisoned");
                self.starting.ended();
                let waiters = match std::mem::replace(&mut *state, Slot::Failed) {
                    Slot::Booting(waiters) => waiters,
                    Slot::Empty | Slot::Failed | Slot::Running(_) => {
                        unreachable!("only the boot thread leaves the booting state")
                    }
                };
                if let Ok(session) = &booted {
                    *state = Slot::Running(session.clone());
                    for waiter in waiters {
                        // A waiter whose window ended has dropped its receiver.
                        let _ = waiter.send(session.clone());
                    }
                }
                drop(state);
                if let Err(Err(e)) = tx.send(booted) {
                    log_error(&format!(
                        "the session boot failed after its window ended: {}",
                        e.structured_report()
                    ));
                }
            })
            .expect("spawn the session boot thread");
        rx
    }
}

fn panic_text(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or("a panic without a message")
}

fn log_error(message: &str) {
    #[cfg(target_os = "android")]
    log::error!("{message}");
    #[cfg(not(target_os = "android"))]
    tracing::error!("{message}");
}

fn log_join(outcome: &str) {
    #[cfg(target_os = "android")]
    log::info!("join_or_boot: {outcome}");
    #[cfg(not(target_os = "android"))]
    tracing::info!("join_or_boot: {outcome}");
}

/// The database of the last failed boot on each path. A blocking task that
/// outlives the boot's runtime may still have it open.
static FAILED_BOOTS: Mutex<BTreeMap<PathBuf, SessionDatabase>> = Mutex::new(BTreeMap::new());

/// Refuses a boot whose database a failed boot still owns: the open would get
/// that boot's object and not read the file.
fn failed_boot_is_gone(
    rt: &tokio::runtime::Runtime,
    database_path: &Path,
) -> Result<(), BootError> {
    let failed = FAILED_BOOTS
        .lock()
        .expect("failed boots poisoned")
        .get(database_path)
        .cloned();
    let Some(database) = failed else {
        return Ok(());
    };
    rt.block_on(database.freed(FREE_WITHIN)).map_err(|e| {
        BootError::new(
            BootComponent::Turso,
            BootStage::EngineResolve,
            e.context("the last start of Holon has not ended, start Holon again"),
        )
    })
}

/// Ends what a failed boot left. Its tasks get a limit, because a blocking
/// task may never end.
fn end_failed_boot(app: fluxdi::Application, rt: tokio::runtime::Runtime, database_path: PathBuf) {
    if let Some(database) =
        holon_core::resolve_if_bound::<SessionDatabase>(&app.injector(), "[end_failed_boot]")
    {
        FAILED_BOOTS
            .lock()
            .expect("failed boots poisoned")
            .insert(database_path, (*database).clone());
    }
    {
        let _in_runtime = rt.enter();
        drop(app);
    }
    rt.shutdown_timeout(FREE_WITHIN);
}

/// Boot the session without a window: config, storage, the DI application
/// and its MCP server.
pub fn boot_session(
    db_path: Option<PathBuf>,
    orgmode_root: Option<PathBuf>,
    config_dir: PathBuf,
    starting: Starting,
) -> Result<RunningSession, BootError> {
    if let Some(dir) = db_path.as_deref().and_then(Path::parent) {
        std::fs::create_dir_all(dir).map_err(|e| {
            BootError::new(
                BootComponent::Config,
                BootStage::ConfigLoad,
                anyhow::anyhow!("create the database dir {}: {e}", dir.display()),
            )
        })?;
    }
    if let Some(vault) = orgmode_root.as_deref() {
        holon_app::vault_lock::ensure_vault_dir(vault)
            .map_err(|e| BootError::new(BootComponent::Config, BootStage::ConfigLoad, e))?;
    }

    let rt = tokio::runtime::Runtime::new().map_err(|e| {
        BootError::new(
            BootComponent::Platform,
            BootStage::ConfigLoad,
            anyhow::anyhow!("Failed to create tokio runtime: {e}"),
        )
    })?;
    let rt_handle = rt.handle().clone();

    let ui_info = holon_api::UiInfo {
        available_widgets: crate::render_supported_widgets(),
        screen_size: None,
    };
    // The persisted config, so a saved `ui.theme` applies. A malformed
    // holon.toml stops the boot: defaults would run against the wrong
    // vault without the stored credentials. CRDT is on: mobile shares.
    let holon_config =
        HolonConfig::load_runtime_with_platform_overrides(&config_dir, db_path, orgmode_root, true)
            .map_err(|e| BootError::new(BootComponent::Config, BootStage::ConfigLoad, e))?;
    let database_path = holon_config.resolve_db_path(&config_dir);
    failed_boot_is_gone(&rt, &database_path)?;
    let session_config =
        SessionConfig::new(ui_info, Arc::new(holon_api::SystemClock)).with_starting(starting);

    // `GpuiModule` starts the embedded MCP server (default `:8520`,
    // `MCP_SERVER_PORT` overrides it).
    let mut app = fluxdi::Application::new(crate::di::GpuiModule::new(
        holon_config,
        session_config,
        config_dir,
        std::collections::HashSet::new(),
    ));

    let booted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        rt.block_on(async {
            app.bootstrap()
                .await
                .map_err(BootError::from_bootstrap_error)?;

            let injector = app.injector();
            let session = injector.resolve::<FrontendSession>();
            let engine = injector.resolve::<ReactiveEngine>();
            let debug = injector.resolve::<holon_mcp::server::DebugServices>();
            let degraded_bus = (*injector.resolve::<Arc<holon_conditions::ConditionBus>>()).clone();
            let share_backend = (*injector
                .try_resolve::<Arc<holon_loro::loro_share_backend::LoroShareBackend>>()
                .map_err(|e| {
                    BootError::new(
                        BootComponent::Loro,
                        BootStage::SessionResolve,
                        anyhow::anyhow!("resolve the subtree share backend: {e}"),
                    )
                })?)
            .clone();

            Ok::<_, BootError>((session, engine, debug, degraded_bus, share_backend))
        })
    }));
    let (session, engine, debug, degraded_bus, share_backend) = match booted {
        Ok(Ok(booted)) => booted,
        Ok(Err(e)) => {
            end_failed_boot(app, rt, database_path);
            return Err(e);
        }
        Err(panic) => {
            end_failed_boot(app, rt, database_path);
            std::panic::resume_unwind(panic);
        }
    };

    let reset_builder: holon_mcp::server::ResetBuilderFn = Arc::new(|files| {
        Box::pin(crate::reset::build_fresh_sut_from_files(files))
            as futures::future::BoxFuture<
                'static,
                anyhow::Result<holon_mcp::server::ResetBuildOutput>,
            >
    });
    debug.reset_builder.set(reset_builder).map_err(|_| {
        BootError::new(
            BootComponent::Platform,
            BootStage::SessionResolve,
            anyhow::anyhow!("the reset builder of a fresh session was already set"),
        )
    })?;

    let (end, ended) = oneshot::channel::<Saved>();
    // The MCP server task and background factories hold services of `app`.
    std::thread::Builder::new()
        .name("holon-session-runtime".into())
        .spawn(move || match rt.block_on(ended) {
            Ok(saved) => {
                let injector = app.injector();
                let result = rt.block_on(quit(app, injector));
                saved.send(result).expect("the window waits for the save");
            }
            Err(oneshot::Canceled) => {
                let _app = app;
                rt.block_on(std::future::pending::<()>());
            }
        })
        .map_err(|e| {
            BootError::new(
                BootComponent::Platform,
                BootStage::SessionResolve,
                anyhow::anyhow!("spawn the session runtime thread: {e}"),
            )
        })?;

    Ok(RunningSession {
        session,
        engine,
        debug,
        degraded_bus,
        share_backend,
        rt_handle,
        end: Mutex::new(Some(end)),
    })
}

/// Ends the session of a process that ends.
pub async fn quit(
    app: fluxdi::Application,
    injector: fluxdi::Shared<fluxdi::Injector>,
) -> anyhow::Result<()> {
    // `SaveWorker` debounces shared-doc saves by 150 ms.
    if let Ok(backend) =
        injector.try_resolve::<std::sync::Arc<holon_loro::loro_share_backend::LoroShareBackend>>()
    {
        backend.flush_all().await;
    }
    drop(injector);
    holon_app::quit_session(app).await
}

/// Puts the pages of `running` into `window`. The window is rebindable, so the
/// `reset_vault` MCP tool can swap its engine and session in place; its MCP
/// input, geometry and reset channels replace those of any earlier window.
pub fn open_window(
    cx: &mut App,
    window: AnyWindowHandle,
    running: &RunningSession,
) -> Result<(), BootError> {
    let debug = &running.debug;
    // The focus is the session's, the editor the ended window's: a focus left
    // on a block makes the new window's click on it seat no caret.
    holon_frontend::reactive::BuilderServices::set_focus(&*running.engine, None);
    let mut nav =
        crate::navigation_state::NavigationState::with_input_router(debug.input_router.clone());
    nav.set_navigation_debug(debug.navigation_state.clone());
    let handle = crate::rebind_handle(crate::launch_holon_window_impl(
        running.session.clone(),
        running.engine.clone(),
        Some(debug.clone()),
        Some(running.share_backend.clone()),
        Some(running.degraded_bus.clone()),
        running.rt_handle.clone(),
        nav,
        BoundsRegistry::new(),
        Some("Holon".to_string()),
        Some(window),
        cx,
    ))
    .ok_or_else(|| {
        BootError::new(
            BootComponent::Platform,
            BootStage::SessionResolve,
            anyhow::anyhow!("the pages did not get into the window"),
        )
    })?;

    // Owns the `!Send` `RebindHandle` on the main thread.
    let (reset_tx, mut reset_rx) =
        futures::channel::mpsc::channel::<holon_mcp::server::ResetRequest>(4);
    debug.reset_tx.set(reset_tx);
    cx.spawn(async move |cx| {
        use futures::StreamExt;
        while let Some(req) = reset_rx.next().await {
            let holon_mcp::server::ResetRequest {
                session,
                engine,
                ack,
            } = req;
            cx.update(|cx| handle.rebind(session, engine, cx));
            ack.send(Ok(())).ok();
        }
    })
    .detach();
    Ok(())
}
