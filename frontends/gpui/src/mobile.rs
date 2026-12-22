//! Mobile entry points for iOS and Android.
//!
//! These are activated only with `--features mobile` and compile only on their
//! respective target OS.

use std::path::Path;
use std::path::PathBuf;

use gpui::*;
use holon_app::BootError;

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

/// Open the main Holon window on the session of the process, which this
/// window boots when none runs; the boot-error window when the boot fails.
/// The window thread never waits for the boot: a window that ends first
/// opens nothing, and the boot goes on for the next window.
fn open_holon_window(
    cx: &mut App,
    db_path: Option<PathBuf>,
    orgmode_root: Option<PathBuf>,
    config_dir: PathBuf,
) {
    let vault = orgmode_root.clone();
    let joined = crate::running_session::join_or_boot(move || {
        crate::running_session::boot_session(db_path, orgmode_root, config_dir)
    });
    cx.spawn(async move |cx| {
        let opened = match joined.await {
            Ok(running) => cx.update(|cx| {
                // Before the first frame, so its icons resolve.
                #[cfg(target_os = "android")]
                register_android_icon_fonts(cx);
                crate::running_session::open_window(cx, &running)
            }),
            Err(e) => Err(e),
        };
        if let Err(e) = opened {
            cx.update(|cx| boot_failed(cx, e, vault.as_deref()));
        }
    })
    .detach();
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
    let internal = app.internal_data_path();
    let external = app.external_data_path();
    let AndroidStoragePaths {
        config_dir,
        db_path,
        orgmode_root,
    } = android_storage_paths(internal.clone(), external.clone());
    // Only a missing internal data path leaves the relative `.holon` default,
    // on the read-only CWD `/`; `arm` then discloses that it cannot write.
    let config_dir = config_dir.unwrap_or_else(|| holon_frontend::config::resolve_config_dir(None));

    // Android may start a new window in this process; these belong to the
    // process, and a second panic hook would replace the panic record's.
    crate::running_session::once_per_process(|| {
        // ALLOW(login_keychain_grant_callers): a shipped entry point. This
        // process is a user's installed app, so it may hold the user's
        // credentials, and nothing below reaches the platform keychain
        // without the grant.
        holon_secrets::grant_login_keychain();
        android_logger::init_once(
            android_logger::Config::default()
                .with_max_level(log::LevelFilter::Info)
                .with_tag("holon-gpui"),
        );
        gpui_mobile::android::jni::install_panic_hook();
        holon_frontend::panic_record::arm(&config_dir);
    });
    log::info!("android_main: entered");
    log::info!("android_main: internal_data_path={internal:?}, external_data_path={external:?}");
    log::info!(
        "android_main: config_dir={config_dir:?}, db_path={db_path:?}, orgmode_root={orgmode_root:?}"
    );

    gpui_mobile::android::jni::run_window(app, |platform| {
        log::info!("android_main: platform initialised");
        let shared = gpui_mobile::android::SharedPlatform::new(std::sync::Arc::clone(platform));
        Application::with_platform(std::rc::Rc::new(shared)).run(move |cx| {
            open_holon_window(cx, db_path, orgmode_root, config_dir);
        });
    });
}

/// `f` on the platform of the newest living window. Only a living window
/// renders or boots, so none is an impossible state.
#[cfg(target_os = "android")]
fn current_window<R>(
    call: &'static str,
    f: impl FnOnce(&gpui_mobile::android::AndroidPlatform) -> R,
) -> R {
    gpui_mobile::android::jni::with_current_window(call, f)
        .unwrap_or_else(|e| panic!("{e}, but a window of this process asked"))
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
        let from_platform = current_window("safe_area_top_px", |p| {
            p.primary_window()
                .map(|w| w.safe_area_insets_logical().top)
                .unwrap_or(0.0)
        });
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
    #[cfg(target_os = "android")]
    {
        return gpui_mobile::android::jni::keyboard_height()
            .unwrap_or_else(|e| panic!("{e}, but a window of this process asked"));
    }
    #[cfg(target_os = "ios")]
    {
        return gpui_mobile::keyboard_height();
    }
    #[allow(unreachable_code)]
    0.0
}

pub fn safe_area_bottom_px() -> f32 {
    #[cfg(target_os = "android")]
    {
        return current_window("safe_area_bottom_px", |p| {
            p.primary_window()
                .map(|w| w.safe_area_insets_logical().bottom)
                .unwrap_or(0.0)
        });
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
