use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Context;
use blit_tui::Session;
use blit_tui::TuiContext;
use blit_tui::WakeHandle;
use holon_app::session::first_then;
use holon_app::stop_signal::StopSignals;
use holon_blit::app_main::Screen;
use holon_blit::app_main::TuiState;
use holon_blit::boot_tty::BootTty;
use holon_blit::kitty_keys;
use holon_blit::shell;
use holon_tui::di::TuiModule;
use holon_tui::stderr_to_log::StderrToLog;

#[tokio::main]
async fn main() -> miette::Result<()> {
    // A stop during boot waits for the boot to finish and then takes the one
    // shutdown path, so the vault is left as a clean quit leaves it. Installed
    // first, so no stop signal ends the process in the terminal's boot mode.
    let stop = StopSignals::install().map_err(|e| miette::miette!("{e:#}"))?;
    let tty = BootTty::enter().map_err(|e| miette::miette!("{e:#}"))?;
    let ran = logged(stop).await;
    first_then(ran, tty.restore()).map_err(|e| miette::miette!("{e:#}"))
}

async fn logged(stop: StopSignals) -> anyhow::Result<()> {
    // ALLOW(login_keychain_grant_callers): a shipped entry point. This process
    // is a user's installed app, so it may hold the user's credentials, and
    // nothing below reaches the login keychain without the grant.
    holon_secrets::grant_login_keychain();

    let log = shell::log_path("blit.log")?;
    // TUI defaults to file logging (stderr/stdout would corrupt the terminal).
    // Override with HOLON_LOG env var if set.
    let _log_guard = if std::env::var("HOLON_LOG").is_ok() {
        holon_frontend::logging::init()
    } else {
        holon_frontend::logging::init_from(&format!("file://{}", log.display()))
    };

    let stderr = StderrToLog::redirect(&log)
        .map_err(|e| anyhow::anyhow!("pointing stderr at {}: {e}", log.display()))?;
    let ran = run(stop).await;
    let restored = stderr
        .restore()
        .map_err(|e| anyhow::anyhow!("pointing stderr back at the terminal: {e}"));
    let result = first_then(ran, restored);
    // Once the terminal is gone, the log is the only place an error reaches.
    if let Err(e) = &result {
        tracing::error!("holon-blit exits with an error: {e:#}");
    }
    result
}

/// Set, the boot panics: the seam of the process test that a panic during the
/// boot gives the terminal its mode back.
const PANIC_DURING_BOOT_ENV: &str = "HOLON_BLIT_PANIC_DURING_BOOT";

async fn run(stop: StopSignals) -> anyhow::Result<()> {
    if std::env::var_os(PANIC_DURING_BOOT_ENV).is_some() {
        panic!("{PANIC_DURING_BOOT_ENV} is set");
    }
    let module = shell::module()?;
    run_session(module, stop).await
}

/// Boot the session, draw it until a quit, then shut it down.
async fn run_session(module: TuiModule, mut stop: StopSignals) -> anyhow::Result<()> {
    let app = shell::boot(module).await?;
    if let Some(signal) = stop.arrived() {
        tracing::info!("Received {signal} during boot, shutting the session down");
        return shell::shut_down(app).await;
    }
    let state = shell::state(&app);

    let stopping = Arc::new(AtomicBool::new(false));
    let waker: Arc<OnceLock<WakeHandle>> = Arc::new(OnceLock::new());
    let mut frames = tokio::task::spawn_blocking({
        let stopping = stopping.clone();
        let waker = waker.clone();
        move || draw_until_quit(state, &stopping, &waker)
    });

    let ran = tokio::select! {
        drawn = &mut frames => drawn.context("the frame loop panicked")?,
        hung_up = holon_tui::terminal_hangup::hung_up() => {
            tracing::info!("the terminal hung up, quitting");
            let drawn = stop_frames(&stopping, &waker, frames).await?;
            // A terminal that hung up cannot be restored; its write error is expected.
            if let Err(e) = drawn {
                tracing::warn!("restoring the hung-up terminal failed: {e:#}");
            }
            hung_up.map_err(|e| anyhow::anyhow!("watching the terminal for a hangup failed: {e}"))
        }
        signal = stop.recv() => {
            tracing::info!("{signal} received, quitting");
            stop_frames(&stopping, &waker, frames).await?
        }
    };
    let session_shut_down = shell::shut_down(app).await;
    first_then(ran, session_shut_down)
}

/// Asks the frame loop to stop and waits until it has restored the terminal.
async fn stop_frames(
    stopping: &AtomicBool,
    waker: &OnceLock<WakeHandle>,
    frames: tokio::task::JoinHandle<anyhow::Result<()>>,
) -> anyhow::Result<anyhow::Result<()>> {
    stopping.store(true, Ordering::SeqCst);
    if let Some(waker) = waker.get() {
        waker.wake();
    }
    frames.await.context("the frame loop panicked")
}

/// Draws frames on this thread until Ctrl+Q or `stopping`, then restores
/// the terminal. The view model's watch task wakes the loop through
/// `state.wake`.
fn draw_until_quit(
    mut state: TuiState,
    stopping: &AtomicBool,
    waker: &OnceLock<WakeHandle>,
) -> anyhow::Result<()> {
    // The probe must run before the session enables the protocol and reads the
    // tty.
    let answer = kitty_keys::probe(Duration::from_millis(500))?;
    state.status_message =
        kitty_keys::startup_status(answer.reply == kitty_keys::Reply::Confirmed).to_string();
    // Keys typed while the probe waited go to the session's parser first, so
    // they mean what they mean in the session.
    let mut session =
        Session::<TuiContext>::with_input(&answer.typed).context("opening the terminal")?;
    let wake_handle = session.wake_handle();
    waker
        .set(wake_handle.clone())
        .map_err(|_| anyhow::anyhow!("the frame loop started twice"))?;
    state.wake = Arc::new(move || wake_handle.wake());
    let mut context = TuiContext::default();
    let mut screen = Screen::<TuiContext>::default();
    while !stopping.load(Ordering::SeqCst) {
        let open = session
            .pump(&mut context, |ui| state.build(ui, &mut screen))
            .context("drawing a frame")?;
        if !open {
            return Ok(());
        }
        state.after_paint(&mut screen);
        if screen.quit() {
            break;
        }
    }
    session
        .finish(&mut context)
        .context("restoring the terminal")
}
