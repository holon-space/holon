//! The blit frontend in a native window: the terminal's renderer and key
//! handling on blit-desktop's CPU backend.

use std::cell::Cell;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use blit_desktop::Application;
use blit_desktop::Config;
use blit_desktop::DesktopContext;
use blit_desktop::EventLoopProxy;
use blit_desktop::TaskScope;
use blit_desktop::cpu;
use holon_app::session::first_then;
use holon_app::stop_signal::StopSignals;
use holon_blit::app_main::Screen;
use holon_blit::app_main::TuiState;
use holon_blit::desktop;
use holon_blit::shell;

type Context = DesktopContext<cpu::Backend>;

/// What `main` hands to the window, which blit-desktop constructs itself.
struct Booted {
    state: TuiState,
    stopping: Arc<AtomicBool>,
    proxy: Arc<Mutex<Option<EventLoopProxy<()>>>>,
}

thread_local! {
    static BOOTED: RefCell<Option<Booted>> = const { RefCell::new(None) };
}

fn main() -> miette::Result<()> {
    // ALLOW(login_keychain_grant_callers): a shipped entry point. This process
    // is a user's installed app, so it may hold the user's credentials, and
    // nothing below reaches the login keychain without the grant.
    holon_secrets::grant_login_keychain();

    let log = shell::log_path("blit-desktop.log").map_err(|e| miette::miette!("{e:#}"))?;
    let _log_guard = if std::env::var("HOLON_LOG").is_ok() {
        holon_frontend::logging::init()
    } else {
        holon_frontend::logging::init_from(&format!("file://{}", log.display()))
    };
    let result = run().map_err(|e| miette::miette!("{e:#}"));
    if let Err(e) = &result {
        tracing::error!("holon-blit-desktop exits with an error: {e}");
    }
    result
}

/// Boots the session on a runtime off the main thread, draws the window on
/// the main thread (the platform requires it) until it closes, then shuts the
/// session down.
fn run() -> anyhow::Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    let module = shell::module()?;
    let mut stop = {
        let _entered = runtime.enter();
        StopSignals::install()?
    };
    let app = runtime.block_on(shell::boot(module))?;
    if let Some(signal) = stop.arrived() {
        tracing::info!("Received {signal} during boot, shutting the session down");
        return runtime.block_on(shell::shut_down(app));
    }
    let state = {
        let _entered = runtime.enter();
        shell::state(&app)
    };

    let stopping = Arc::new(AtomicBool::new(false));
    let proxy: Arc<Mutex<Option<EventLoopProxy<()>>>> = Arc::default();
    runtime.spawn({
        let stopping = stopping.clone();
        let proxy = proxy.clone();
        async move {
            let signal = stop.recv().await;
            tracing::info!("{signal} received, closing the window");
            stopping.store(true, Ordering::SeqCst);
            if let Some(proxy) = proxy.lock().unwrap().as_ref() {
                // A closed loop has already ended the window.
                let _ = proxy.send_event(());
            }
        }
    });
    BOOTED.with(|booted| {
        *booted.borrow_mut() = Some(Booted {
            state,
            stopping,
            proxy,
        })
    });
    let ran = blit_desktop::run::<Window>(Config {
        title: "Holon".into(),
        width: desktop::CELL_W as u32 * 120,
        height: desktop::CELL_H as u32 * 40,
        context: DesktopContext::new(cpu::Backend::new(
            desktop::text_system(),
            cpu::Config::default(),
        )),
    })
    .map_err(|e| anyhow::anyhow!("running the window: {e}"));
    let session_shut_down = runtime.block_on(shell::shut_down(app));
    first_then(ran, session_shut_down)
}

struct Window {
    state: TuiState,
    screen: Screen<Context>,
    stopping: Arc<AtomicBool>,
    wake: Arc<dyn Fn() + Send + Sync>,
    /// Set when a frame was painted. The desktop loop has no after-paint
    /// hook and may build several inputs per paint, so the next build
    /// installs the painted geometry.
    painted: Rc<Cell<bool>>,
}

impl Application for Window {
    type Input = ();
    type Graphics = cpu::Backend;
    type Context = Context;

    fn new(input: EventLoopProxy<()>, _: TaskScope<Self>, _: &mut Context) -> Self {
        let Booted {
            mut state,
            stopping,
            proxy,
        } = BOOTED
            .with(|booted| booted.borrow_mut().take())
            .expect("main boots the session before it opens the window");
        *proxy.lock().unwrap() = Some(input.clone());
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            // After the window closed a wake has nothing left to draw.
            let _ = input.send_event(());
        });
        state.wake = wake.clone();
        Self {
            state,
            screen: Screen::default(),
            stopping,
            wake,
            painted: Rc::default(),
        }
    }

    fn input(&mut self, (): ()) {}

    fn build(&mut self, mut ui: blit::Ui<'_, Context>) {
        if self.painted.replace(false) {
            self.state.after_paint(&mut self.screen);
        }
        if self.screen.quit() || self.stopping.load(Ordering::SeqCst) {
            ui.context_mut().quit = true;
            return;
        }
        let painted = self.painted.clone();
        ui.paint(move |_, _| painted.set(true));
        self.state.build(ui, &mut self.screen);
        if self.screen.quit() {
            (self.wake)();
        }
    }
}
