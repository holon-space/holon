//! Mobile entry points for iOS and Android.
//!
//! These are activated only with `--features mobile` and compile only on their
//! respective target OS.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use gpui::*;
use holon_app::BootComponent;
use holon_app::BootError;
use holon_app::BootStage;
use holon_frontend::FrontendSession;
use holon_frontend::HolonConfig;
use holon_frontend::SessionConfig;

use crate::geometry::BoundsRegistry;

/// Logs `err` on every platform (android_logger bridges `log`; iOS routes
/// `tracing` to os_log; stderr always) and records it, so the next start
/// discloses it too.
fn record_boot_failure(err: &BootError) {
    let report = format!("BOOT FAILED\n{}", err.structured_report());
    log_boot_failure(&report);
    if let Err(e) = holon_frontend::panic_record::record_exit(report) {
        log_boot_failure(&format!(
            "the next start cannot show this boot failure: {e}"
        ));
    }
}

/// The single mobile boot-failure funnel: shows `err` on screen and keeps the
/// process alive. An `exit` here runs the static destructors while the GPU
/// driver's threads still use the surface, and they crash.
fn boot_failed(cx: &mut App, err: BootError, vault: Option<&Path>) {
    record_boot_failure(&err);
    crate::boot_error_view::show_boot_error(
        &err,
        vault,
        |text| crate::boot_error_view::open_boot_error_window(cx, text, safe_area_top_px()),
        |e| {
            log_boot_failure(&format!(
                "the boot error window did not open, so the process ends: {e:#}"
            ));
            std::process::exit(1);
        },
    );
}

/// A boot failure before the platform can open a window: nothing can show
/// it, so the process ends after the record.
#[cfg(target_os = "android")]
fn boot_failed_without_window(err: BootError) -> ! {
    record_boot_failure(&err);
    std::process::exit(1);
}

fn log_boot_failure(message: &str) {
    #[cfg(target_os = "android")]
    log::error!("{message}");
    #[cfg(not(target_os = "android"))]
    tracing::error!("{message}");
    eprintln!("{message}");
}

/// Register the embedded DejaVu Sans coverage font so Android renders the
/// app's monochrome Unicode icon glyphs (☰ ◧ ⚙, chevrons, checkboxes, …).
///
/// Android's bundled fonts (Roboto, Noto Sans — loaded by the gpui-mobile
/// platform) do NOT cover the Miscellaneous-Symbols / Geometric-Shapes /
/// Dingbats Unicode blocks these icons live in, so they render as tofu boxes.
/// DejaVu Sans (permissive Bitstream Vera license, shipped unmodified in
/// `assets/fonts/`) has broad symbol coverage; adding it to the cosmic-text
/// font database lets cosmic-text's per-glyph resolution find the icon glyphs.
/// Color-emoji icons (🎨 🔗 …) are handled separately by `crate::icon` since
/// swash cannot rasterise the device's COLR v1 emoji font. mac/iOS use their
/// own system text systems and never call this.
///
/// Fails loud: a registration error is logged at error level, not swallowed.
#[cfg(target_os = "android")]
fn register_android_icon_fonts(cx: &mut App) {
    const DEJAVU_SANS: &[u8] = include_bytes!("../../../assets/fonts/DejaVuSans.ttf");
    match cx
        .text_system()
        .add_fonts(vec![std::borrow::Cow::Borrowed(DEJAVU_SANS)])
    {
        Ok(()) => log::info!(
            "registered DejaVu Sans coverage font ({} bytes) for Android icon glyphs",
            DEJAVU_SANS.len()
        ),
        Err(e) => log::error!("failed to register DejaVu Sans coverage font: {e:#}"),
    }
}

/// Derive the three writable storage locations Holon needs on Android from the
/// platform-provided data dirs.
///
/// The process CWD on Android is `/` (read-only), so any path that resolves
/// *relative* (like [`resolve_config_dir`]'s `.holon` default) lands on a
/// read-only filesystem and a config write SIGABRTs the process. Route ALL
/// writable state through the app-private dirs the platform hands us:
///
/// - `config` + `db` → INTERNAL storage (`internal_data_path`, always writable,
///   not user-visible) — the config dir MUST be here so preference writes never
///   hit the read-only relative `.holon`.
/// - `orgmode_root` → EXTERNAL app-private storage (`external_data_path`), so
///   the vault is reachable via the Files app / MTP for the user to inspect.
///
/// Kept as a free function (not inlined into `android_main`) so it is unit-
/// testable host-side — it is pure path joining with no Android dependency.
#[cfg(any(target_os = "android", test))]
fn android_storage_paths(
    internal: Option<PathBuf>,
    external: Option<PathBuf>,
) -> AndroidStoragePaths {
    AndroidStoragePaths {
        config_dir: internal.as_ref().map(|p| p.join("config")),
        db_path: internal.as_ref().map(|p| p.join("holon.db")),
        orgmode_root: external.as_ref().map(|p| p.join("holon-pkm")),
    }
}

#[cfg(any(target_os = "android", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct AndroidStoragePaths {
    config_dir: Option<PathBuf>,
    db_path: Option<PathBuf>,
    orgmode_root: Option<PathBuf>,
}

/// Open the main Holon window, or the boot-error window when the boot fails.
/// `config_dir` holds `holon.toml` and other app-local config; the entry
/// point has armed the panic record there.
fn open_holon_window(
    cx: &mut App,
    db_path: Option<PathBuf>,
    orgmode_root: Option<PathBuf>,
    config_dir: PathBuf,
) {
    let vault = orgmode_root.clone();
    if let Err(e) = boot_holon_window(cx, db_path, orgmode_root, config_dir) {
        boot_failed(cx, e, vault.as_deref());
    }
}

fn boot_holon_window(
    cx: &mut App,
    db_path: Option<PathBuf>,
    orgmode_root: Option<PathBuf>,
    config_dir: PathBuf,
) -> Result<(), BootError> {
    // Register the embedded icon-coverage font before the window renders any
    // text, so the toolbar/menu Unicode symbols resolve on their first frame.
    #[cfg(target_os = "android")]
    register_android_icon_fonts(cx);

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

    let booted = rt.block_on(async {
        let widgets = crate::render_supported_widgets();
        let ui_info = holon_api::UiInfo {
            available_widgets: widgets,
            screen_size: None,
        };
        // Load the PERSISTED config from `config_dir` (not `::default()`), so a
        // `ui.theme` (and any other preference) saved by the settings UI in a
        // prior session is applied at boot — desktop reads this via
        // `load_config`; mobile skipping it booted the built-in `holonLight`
        // every restart (dogfood 2026-07-19). CRDT is force-enabled: mobile is
        // a first-class sharing target and without it `LoroModule` is never
        // configured → `Arc<LoroShareBackend>` unregistered → share/accept ops
        // fail with "No provider registered for entity: tree".
        // A malformed holon.toml stops the boot with the parse error. Booting
        // on defaults would silently run against the wrong vault and drop every
        // stored credential — the outcome mobile already shipped once.
        let holon_config = HolonConfig::load_runtime_with_platform_overrides(
            &config_dir,
            db_path,
            orgmode_root,
            true,
        )
        .map_err(|e| BootError::new(BootComponent::Config, BootStage::ConfigLoad, e))?;
        let session_config =
            SessionConfig::new(ui_info, std::sync::Arc::new(holon_api::SystemClock));

        // Bootstrap through `GpuiModule` (same path as desktop `main.rs`)
        // instead of `holon_app::new_from_config`. This starts the embedded
        // MCP server in `GpuiModule::on_start`, making mobile a first-class
        // debuggable / automatable target. The iOS simulator shares the
        // host's loopback, so the MCP HTTP server (default `:8520`, override
        // with `MCP_SERVER_PORT`) is reachable from the host — set a distinct
        // port when a desktop Holon already holds 8520.
        let mut app = fluxdi::Application::new(crate::di::GpuiModule::new(
            holon_config,
            session_config,
            config_dir,
            std::collections::HashSet::new(),
        ));
        app.bootstrap()
            .await
            .map_err(BootError::from_bootstrap_error)?;

        let injector = app.injector();
        let session = injector.resolve::<FrontendSession>();
        let engine = injector.resolve::<holon_frontend::reactive::ReactiveEngine>();
        let debug = injector.resolve::<holon_mcp::server::DebugServices>();

        let degraded_bus =
            (*injector.resolve::<std::sync::Arc<holon_conditions::ConditionBus>>()).clone();
        let share_backend = (*injector
            .try_resolve::<std::sync::Arc<holon_loro::loro_share_backend::LoroShareBackend>>()
            .map_err(|e| {
                BootError::new(
                    BootComponent::Loro,
                    BootStage::SessionResolve,
                    anyhow::anyhow!("resolve the subtree share backend: {e}"),
                )
            })?)
        .clone();

        Ok::<_, BootError>((session, engine, debug, degraded_bus, share_backend, app))
    });
    let (session, engine, debug, degraded_bus, share_backend, app) = match booted {
        Ok(booted) => booted,
        Err(e) => {
            // A plain drop would wait on this UI thread for the failed boot's
            // blocking tasks.
            rt.shutdown_background();
            return Err(e);
        }
    };

    // Keep the runtime AND the DI application alive for the process lifetime:
    // the spawned MCP server task and background factories hold services
    // resolved from `app`'s injector, and the `NavigationState` built below
    // shares `debug.input_router` so MCP-injected input reaches the window.
    std::thread::spawn(move || {
        let _app = app;
        rt.block_on(std::future::pending::<()>());
    });

    // Phase 1 Option A: open a REBINDABLE window so a per-case `reset_vault`
    // MCP call can swap the engine+session in place (keeping this one window,
    // one MCP server). Mirror `launch_holon_window_with_engine`'s nav wiring so
    // MCP-injected input still reaches the window.
    let mut nav =
        crate::navigation_state::NavigationState::with_input_router(debug.input_router.clone());
    nav.set_navigation_debug(debug.navigation_state.clone());
    let bounds_registry = BoundsRegistry::new();
    let handle = crate::launch_holon_window_rebindable_with_share(
        session,
        engine,
        rt_handle,
        nav,
        bounds_registry,
        Some(debug.clone()),
        degraded_bus,
        share_backend,
        "Holon",
        cx,
    )
    .ok_or_else(|| {
        BootError::new(
            BootComponent::Platform,
            BootStage::SessionResolve,
            anyhow::anyhow!("rebindable Holon window failed to open"),
        )
    })?;

    // Install the gpui-side reset builder so the (tokio) `reset_vault` tool can
    // boot a fresh SUT without a second MCP server. It runs on whatever runtime
    // the tool awaits it on — the MCP server runs on `rt`, so this lands there.
    let reset_builder: holon_mcp::server::ResetBuilderFn = Arc::new(|files| {
        Box::pin(crate::reset::build_fresh_sut_from_files(files))
            as futures::future::BoxFuture<
                'static,
                anyhow::Result<holon_mcp::server::ResetBuildOutput>,
            >
    });
    debug.reset_builder.set(reset_builder).ok();

    // Main-thread reset pump: owns the `!Send` `RebindHandle` and re-points the
    // live window when a `ResetRequest` arrives. Mirrors
    // `setup_interaction_pump`.
    let (reset_tx, mut reset_rx) =
        futures::channel::mpsc::channel::<holon_mcp::server::ResetRequest>(4);
    debug.reset_tx.set(reset_tx).ok();
    cx.spawn(async move |cx| {
        use futures::StreamExt;
        while let Some(req) = reset_rx.next().await {
            let holon_mcp::server::ResetRequest {
                session,
                engine,
                ack,
            } = req;
            // `AsyncApp::update` is infallible on the gpui-mobile fork (returns
            // the closure result directly), so the rebind always runs on the
            // main thread here; report success once it has.
            cx.update(|cx| handle.rebind(session, engine, cx));
            ack.send(Ok(())).ok();
        }
    })
    .detach();
    Ok(())
}

// ─── iOS ─────────────────────────────────────────────────────────────────

#[cfg(target_os = "ios")]
fn ios_data_paths() -> (Option<PathBuf>, Option<PathBuf>) {
    // On iOS the app sandbox exposes a writable home directory; HOME points
    // at `…/data/Containers/Data/Application/<UUID>`. Put the DB inside
    // Library/ (not backed up to the cloud but persistent) and the org-mode
    // working copy inside Documents/ so the user sees it from the Files app.
    let home = std::env::var("HOME").ok().map(PathBuf::from);
    let db_path = home.as_ref().map(|h| h.join("Library").join("holon.db"));
    let orgmode_root = home.as_ref().map(|h| h.join("Documents").join("holon-pkm"));
    (db_path, orgmode_root)
}

#[cfg(target_os = "ios")]
#[no_mangle]
pub extern "C" fn gpui_ios_register_app() {
    // ALLOW(login_keychain_grant_callers): a shipped entry point. This process
    // is a user's installed app, so it may hold the user's credentials, and
    // nothing below reaches the platform keychain without the grant.
    holon_secrets::grant_login_keychain();
    // Route `tracing` to BOTH stderr and Apple's unified logging (os_log). iOS
    // installed no subscriber, so every `tracing::{error,warn,info,debug}!` —
    // including the `dispatch_intent_chain` failure logs that explain why an
    // operation didn't commit — was silently dropped, leaving the app
    // undebuggable on device (a fail-loud violation).
    //
    // A simulator app's stderr is NOT captured by `xcrun simctl log show` or
    // Console.app, so the stderr layer alone (captured only via
    // `simctl launch --console-pty`) was invisible during live debugging. The
    // os_log layer surfaces the same events to the unified log, queryable via
    // `xcrun simctl log show --predicate 'process == "Holon"'` and Console.app
    // (subsystem `space.holon.gpui`). Both layers share one `EnvFilter`;
    // `RUST_LOG` overrides the default `info` filter (pass through
    // `SIMCTL_CHILD_RUST_LOG`).
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    let filter = holon_frontend::logging::env_filter_with_default("info");
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .with(tracing_oslog::OsLogger::new("space.holon.gpui", "rust"))
        .try_init();

    std::panic::set_hook(Box::new(|info| {
        eprintln!("GPUI PANIC: {info}");
    }));
    // Resolves under the sandbox `$HOME`, which is writable on iOS.
    let config_dir = holon_frontend::config::resolve_config_dir(None);
    holon_frontend::panic_record::arm(&config_dir);

    gpui_mobile::ios::ffi::set_app_callback(Box::new(move |cx: &mut App| {
        let (db_path, orgmode_root) = ios_data_paths();
        eprintln!("GPUI iOS: db_path={db_path:?} orgmode_root={orgmode_root:?}");
        open_holon_window(cx, db_path, orgmode_root, config_dir.clone());
    }));
}

#[cfg(target_os = "ios")]
pub fn ios_main() {
    gpui_ios_register_app();
    gpui_mobile::ios::ffi::run_app();
}

// ─── Android ─────────────────────────────────────────────────────────────

#[cfg(target_os = "android")]
#[no_mangle]
fn android_main(app: android_activity::AndroidApp) {
    // ALLOW(login_keychain_grant_callers): a shipped entry point. This process
    // is a user's installed app, so it may hold the user's credentials, and
    // nothing below reaches the platform keychain without the grant.
    holon_secrets::grant_login_keychain();
    android_logger::init_once(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Info)
            .with_tag("holon-gpui"),
    );

    gpui_mobile::android::jni::install_panic_hook();
    log::info!("android_main: entered");

    let internal = app.internal_data_path();
    let external = app.external_data_path();
    log::info!("android_main: internal_data_path={internal:?}, external_data_path={external:?}");

    let AndroidStoragePaths {
        config_dir,
        db_path,
        orgmode_root,
    } = android_storage_paths(internal, external);
    log::info!(
        "android_main: config_dir={config_dir:?}, db_path={db_path:?}, orgmode_root={orgmode_root:?}"
    );
    // Only a missing internal data path leaves the relative `.holon` default,
    // on the read-only CWD `/`; `arm` then discloses that it cannot write.
    let config_dir = config_dir.unwrap_or_else(|| holon_frontend::config::resolve_config_dir(None));
    holon_frontend::panic_record::arm(&config_dir);

    let _platform = gpui_mobile::android::jni::init_platform(&app);
    log::info!("android_main: platform initialised");

    let shared = gpui_mobile::android::jni::shared_platform().unwrap_or_else(|| {
        boot_failed_without_window(BootError::new(
            BootComponent::Platform,
            BootStage::ContainerConfigure,
            anyhow::anyhow!("shared_platform() returned None after init_platform"),
        ))
    });

    let gpui_app = Application::with_platform(std::rc::Rc::new(shared));
    gpui_app.run(move |cx| {
        open_holon_window(cx, db_path, orgmode_root, config_dir);
    });
}

/// Paints the Android status bar in `background` with `icons` glyphs, through
/// `GpuiNativeActivity.applyStatusBar`, which hops to the UI thread.
#[cfg(target_os = "android")]
pub fn apply_status_bar(
    background: holon_frontend::theme::Rgba8,
    icons: holon_frontend::theme::StatusBarIcons,
) -> anyhow::Result<()> {
    let dark_icons = match icons {
        holon_frontend::theme::StatusBarIcons::Dark => true,
        holon_frontend::theme::StatusBarIcons::Light => false,
    };
    let rgb = (u32::from(background[0]) << 16)
        | (u32::from(background[1]) << 8)
        | u32::from(background[2]);
    gpui_mobile::android::jni::with_env(|jenv| {
        let activity = gpui_mobile::android::jni::activity(jenv)?;
        let called = jenv.call_method(
            &activity,
            jni::jni_str!("applyStatusBar"),
            jni::jni_sig!("(IZ)V"),
            &[
                jni::objects::JValue::Int(rgb as i32),
                jni::objects::JValue::Bool(dark_icons),
            ],
        );
        match called {
            Ok(_) => Ok(()),
            Err(call_err) => Err(match jenv.exception_catch() {
                Err(java_exception) => java_exception.to_string(),
                Ok(()) => call_err.to_string(),
            }),
        }
    })
    .map_err(|e| {
        anyhow::anyhow!(
            "GpuiNativeActivity.applyStatusBar(0x{rgb:06x}, darkIcons={dark_icons}): {e}"
        )
    })
}

pub fn safe_area_top_px() -> f32 {
    #[cfg(target_os = "android")]
    {
        let from_platform = gpui_mobile::android::jni::platform()
            .and_then(|p| p.primary_window())
            .map(|w| w.safe_area_insets_logical().top)
            .unwrap_or(0.0);
        return from_platform.max(32.0);
    }
    #[cfg(target_os = "ios")]
    {
        return gpui_mobile::safe_area_insets().0.max(20.0);
    }
    #[allow(unreachable_code)]
    0.0
}

/// Height of the SOFT KEYBOARD alone, in logical points. `0.0` when it is down.
///
/// Deliberately not [`safe_area_bottom_px`]: that is the total unusable bottom
/// strip, which on every real phone is non-zero with the keyboard down (a home
/// indicator, a nav bar, a gesture area). Layout wants the total; a caller
/// asking "is the keyboard up" wants only this. Both platforms publish through
/// the same `gpui_mobile` signal — iOS from its keyboard notifications, Android
/// from the IME window inset.
pub fn keyboard_height_px() -> f32 {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        return gpui_mobile::keyboard_height();
    }
    #[allow(unreachable_code)]
    0.0
}

pub fn safe_area_bottom_px() -> f32 {
    #[cfg(target_os = "android")]
    {
        return gpui_mobile::android::jni::platform()
            .and_then(|p| p.primary_window())
            .map(|w| w.safe_area_insets_logical().bottom)
            .unwrap_or(0.0);
    }
    #[cfg(target_os = "ios")]
    {
        let safe = gpui_mobile::safe_area_insets().1;
        let kb = gpui_mobile::keyboard_height();
        return safe.max(kb);
    }
    #[allow(unreachable_code)]
    0.0
}

#[cfg(test)]
mod tests {
    // NB: import only what's needed — a `use super::*` glob would pull gpui's
    // `test` attribute macro (via the module's `use gpui::*`) into scope and
    // shadow the std `#[test]`, causing "recursion limit reached while
    // expanding #[test]".
    use std::path::PathBuf;

    use super::android_storage_paths;

    /// Regression for the Android SIGABRT (dogfood 2026-07-19): the CONFIG dir
    /// MUST resolve under app-private INTERNAL storage — never a relative
    /// `.holon` on the read-only CWD `/`. DB co-locates with config (internal);
    /// the org vault goes to EXTERNAL app-private storage.
    #[test]
    fn android_storage_paths_routes_config_to_internal_app_private() {
        let internal = PathBuf::from("/data/data/space.holon.gpui/files");
        let external = PathBuf::from("/storage/emulated/0/Android/data/space.holon.gpui/files");

        let paths = android_storage_paths(Some(internal.clone()), Some(external.clone()));

        assert_eq!(paths.config_dir, Some(internal.join("config")));
        assert_eq!(paths.db_path, Some(internal.join("holon.db")));
        assert_eq!(paths.orgmode_root, Some(external.join("holon-pkm")));

        // The critical invariant: config never resolves relative (which would
        // land on the read-only `/` and SIGABRT on the first preference write).
        assert!(
            paths.config_dir.as_ref().unwrap().is_absolute(),
            "config dir must be absolute app-private storage, not relative .holon"
        );
    }

    /// Missing platform dirs propagate as `None` (defers to
    /// `resolve_config_dir`) rather than fabricating a bogus path.
    #[test]
    fn android_storage_paths_passes_through_none() {
        let paths = android_storage_paths(None, None);
        assert_eq!(paths.config_dir, None);
        assert_eq!(paths.db_path, None);
        assert_eq!(paths.orgmode_root, None);
    }
}
