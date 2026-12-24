//! Session boot and teardown shared by the terminal and the desktop binary.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;

use anyhow::Context;
use holon_app::vault_lock::SessionVault;
use holon_frontend::FrontendSession;
use holon_frontend::ReactiveViewModel;
use holon_frontend::cli;
use holon_frontend::reactive::ReactiveEngine;
use holon_tui::di::TuiModule;

use crate::app_main::NO_FOCUS;
use crate::app_main::TuiState;

/// `$HOME/.config/holon/<file>`, created if missing.
pub fn log_path(file: &str) -> anyhow::Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or_else(|| {
        anyhow::anyhow!("HOME is not set; holon-blit logs to $HOME/.config/holon")
    })?;
    let dir = PathBuf::from(home).join(".config").join("holon");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir.join(file))
}

/// The DI module of a session from the command line, with the vault locked.
pub fn module() -> anyhow::Result<TuiModule> {
    let widgets = crate::render_supported_widgets();
    let (holon_config, session_config, config_dir, locked) = cli::build_session(widgets)?;
    let vault = SessionVault::acquire(holon_config.vault.root.as_deref())?;
    Ok(TuiModule::new(
        holon_config,
        session_config,
        config_dir,
        locked,
        vault,
    ))
}

pub async fn boot(module: TuiModule) -> anyhow::Result<fluxdi::Application> {
    tracing::info!("Starting blit frontend...");
    let mut app = fluxdi::Application::new(module);
    app.bootstrap()
        .await
        .map_err(|e| anyhow::anyhow!("Bootstrap failed: {e}"))?;
    tracing::info!("Session ready");
    Ok(app)
}

/// The frame loop's state over a booted session; it draws nothing until a
/// frame loop sets `wake`.
pub fn state(app: &fluxdi::Application) -> TuiState {
    let injector = app.injector();
    TuiState {
        session: injector.resolve::<FrontendSession>(),
        engine: injector.resolve::<ReactiveEngine>(),
        rt_handle: tokio::runtime::Handle::current(),
        status_message: String::new(),
        current_model: Arc::new(Mutex::new(Arc::new(ReactiveViewModel::empty()))),
        watch_started: Arc::new(AtomicBool::new(false)),
        last_registry: holon_tui::geometry::TuiGeometry::new(),
        focus_index: Arc::new(AtomicUsize::new(NO_FOCUS)),
        focus_pin: Arc::new(Mutex::new(None)),
        edit_state: Arc::new(Mutex::new(None)),
        leader_pending: Arc::new(AtomicBool::new(false)),
        wake: Arc::new(|| {}),
    }
}

pub async fn shut_down(app: fluxdi::Application) -> anyhow::Result<()> {
    holon_app::quit_session(app)
        .await
        .map_err(|e| anyhow::anyhow!("Session shutdown failed: {e:#}"))
}
