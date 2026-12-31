//! A previous run's panic record counts as seen only after a frame that drew
//! its toast inside the viewport, so a run that dies before that, or a window
//! that cannot show it, shows it again at the next start.
//!
//! @pbt kind windowed
//! @pbt covers panic-record-seen-after-draw — the window acknowledges the
//! records `install` showed only on the frame after one whose previous-run
//! toast lay inside the viewport with the newest crash site in its laid out
//! headline (BugFunnel
//! 2026-10-08-arm-consumes-the-previous-panic-record-unshown); the toast fits
//! every window from the 300x200 minimum and phone sizes up, whatever the
//! message's length or glyph width, and the acknowledged records keep their
//! bytes in the history
//! @pbt covers crash-history-view — the gear opens Settings, whose crash
//! history paints the full message of every kept record, shown or not, and
//! reading it changes no record (D-crash-history.a); its Copy button puts the
//! whole history on the clipboard as text
//! @pbt overlaps general_e2e_composed_pbt — kept: the keystone is headless and
//! draws no frame

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gpui::AnyWindowHandle;
use gpui::AssetSource;
use gpui::InputEvent;
use gpui::TestApp;
use holon_conditions::SettingsSection;
use holon_frontend::crash_history::CrashHistory;
use holon_frontend::geometry::ElementInfo;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::panic_record::DROPPED_FILE;
use holon_frontend::panic_record::KEPT_UNSHOWN;
use holon_frontend::panic_record::PanicRecord;
use holon_frontend::panic_record::SEEN_DIR;
use holon_frontend::panic_record::UNSHOWN_DIR;
use holon_gpui::CRASH_HISTORY_COPY_ID;
use holon_gpui::SETTINGS_GEAR_ID;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::launch_holon_window_with_engine_and_share;
use holon_gpui::share_ui::DEGRADED_TOAST_STACK;
use holon_gpui::share_ui::PREVIOUS_RUN_TOAST;
use holon_gpui::share_ui::open_settings_id;
use holon_integration_tests::test_environment::TestEnvironment;

use crate::pbt_harness::settle::HANG_DEADLINE;
use crate::pbt_harness::settle::pause_async;

/// The records `install` showed and nothing has marked seen yet.
fn unshown(dir: &Path) -> Vec<String> {
    let mut left: Vec<String> = std::fs::read_dir(dir.join(UNSHOWN_DIR))
        .expect("list the unshown records")
        .map(|entry| {
            entry
                .expect("an unshown entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    if dir.join(DROPPED_FILE).exists() {
        left.push(DROPPED_FILE.to_string());
    }
    left.sort();
    left
}

/// The bytes of every record file in `dir`, in record order.
fn record_bytes(dir: &Path) -> Vec<Vec<u8>> {
    let mut records: Vec<(u64, Vec<u8>)> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("list {}: {e}", dir.display()))
        .map(|entry| {
            let path = entry.expect("an entry").path();
            let n: u64 = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_else(|| panic!("{} has no text name", path.display()))
                .parse()
                .unwrap_or_else(|e| panic!("{} is not <n>.json: {e}", path.display()));
            (n, std::fs::read(&path).expect("read a record"))
        })
        .collect();
    records.sort();
    records.into_iter().map(|(_, bytes)| bytes).collect()
}

fn the_window(app: &mut TestApp) -> AnyWindowHandle {
    let windows = app.update(|cx| cx.windows());
    assert_eq!(windows.len(), 1, "the launch opens one window");
    windows[0]
}

/// Seeds the records of earlier runs into a config dir, and returns where the
/// newest of them panicked.
type Seed = fn(&Path) -> String;

fn one_previous_run(config: &Path) -> String {
    one_run(config, "the previous run")
}

fn one_run(config: &Path, message: &str) -> String {
    PanicRecord {
        message: message.to_string(),
        location: "prior.rs:1:1".to_string(),
        thread: "main".to_string(),
    }
    .write_to(config)
    .expect("seed the previous run's record");
    "prior.rs:1:1".to_string()
}

/// A panic message of wide glyphs, which a width estimate measured on latin
/// text under-counts.
fn a_wide_glyph_message(config: &Path) -> String {
    one_run(config, &"数据库在启动时崩溃了".repeat(130))
}

/// Ten kept records, each from another site, and the summary of three dropped
/// ones: the most a crash loop leaves `install` to show.
fn a_crash_loop(config: &Path) -> String {
    crash_loop_with(config, |run| {
        format!("called `Result::unwrap()` on an `Err` value: crash loop run {run}")
    })
}

/// [`a_crash_loop`] whose messages are as long as a real `io::Error` unwrap.
fn a_crash_loop_with_long_messages(config: &Path) -> String {
    crash_loop_with(config, |run| {
        let message = format!(
            "called `Result::unwrap()` on an `Err` value: run {run} Os {{ code: 2, kind: \
             NotFound, message: \"No such file or directory\" }} while opening {}",
            "/data/user/0/space.holon.app/files/vault/Projects/Holon/".repeat(10)
        );
        message.chars().take(576).collect()
    })
}

fn crash_loop_with(config: &Path, message: fn(usize) -> String) -> String {
    let unshown_dir = config.join(UNSHOWN_DIR);
    std::fs::create_dir_all(&unshown_dir).expect("create the unshown dir");
    let mut newest = String::new();
    for run in 1..=KEPT_UNSHOWN {
        let record = PanicRecord {
            message: message(run),
            location: format!("crates/holon/src/boot.rs:{}:9", 400 + run),
            thread: "main".to_string(),
        };
        std::fs::write(
            unshown_dir.join(format!("{run}.json")),
            serde_json::to_vec_pretty(&record).expect("serialize a record"),
        )
        .expect("seed a kept record");
        newest = record.location;
    }
    std::fs::write(
        config.join(DROPPED_FILE),
        r#"{"count":3,"first_ended":"2026-10-01T08:00:00Z","last_ended":"2026-10-01T08:02:00Z"}"#,
    )
    .expect("seed the dropped summary");
    newest
}

fn inside(rect: &ElementInfo, width: f32, height: f32) -> bool {
    rect.width > 0.0
        && rect.height > 0.0
        && rect.x >= 0.0
        && rect.y >= 0.0
        && rect.x + rect.width <= width
        && rect.y + rect.height <= height
}

/// A window whose previous-run toast was drawn and whose records were
/// acknowledged. Its fields are leaked, never dropped: tearing gpui down trips
/// its leak detector.
struct Acknowledged {
    app: TestApp,
    window: AnyWindowHandle,
    bounds: BoundsRegistry,
    config: tempfile::TempDir,
    test_env: TestEnvironment,
}

fn records_are_seen_after_a_drawn_frame(size: &str, seed: Seed) {
    let shown = open_and_acknowledge(size, seed);
    std::mem::forget(shown);
}

/// Open a window of `size` over a bus `install` filled from `seed`, and check
/// that the frame paints the previous-run toast inside the viewport and that
/// its records move to the history, byte for byte, exactly on the frame after
/// it.
fn open_and_acknowledge(size: &str, seed: Seed) -> Acknowledged {
    // Read by `launch_holon_window_impl`; set before the window opens.
    // SAFETY: single-threaded test setup, before any window or runtime thread
    // reads the environment.
    unsafe { std::env::set_var("HOLON_INITIAL_WINDOW_SIZE", size) };
    let mut app = TestApp::with_text_system_and_assets(
        gpui_platform::current_text_system(),
        Arc::new(()) as Arc<dyn AssetSource>,
    );
    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    let env = runtime.block_on(async { TestEnvironment::new(runtime.clone()).unwrap() });
    env.set_enable_loro(false);
    runtime.block_on(async { env.start_app(true).await.expect("start_app") });
    let session = env.session_arc();
    let engine = env
        .reactive_engine
        .get()
        .cloned()
        .expect("reactive engine after start_app");
    let debug_services = env.debug_services().cloned().expect("debug services");

    let config = tempfile::tempdir().expect("temp config dir");
    let newest_site = seed(config.path());
    let bus = holon_frontend::panic_record::install(config.path());
    let seeded = unshown(config.path());
    assert!(!seeded.is_empty(), "install shows the records on its bus");
    let seen_dir = config.path().join(SEEN_DIR);
    let mut history_bytes = if seen_dir.exists() {
        record_bytes(&seen_dir)
    } else {
        Vec::new()
    };
    history_bytes.extend(record_bytes(&config.path().join(UNSHOWN_DIR)));

    let bounds = app.update(|cx| {
        launch_holon_window_with_engine_and_share(
            session,
            engine,
            debug_services,
            None,
            bus.clone(),
            runtime.handle().clone(),
            cx,
        )
    });
    runtime.block_on(pause_async(
        HANG_DEADLINE.at_most(Duration::from_millis(50)),
    ));
    app.run_until_parked();
    let window = the_window(&mut app);
    let (width, height) = size.split_once('x').expect("a WxH size");
    let viewport = app.update(|cx| {
        window
            .update(cx, |_, window, _| {
                let size = window.viewport_size();
                (f32::from(size.width), f32::from(size.height))
            })
            .expect("read the viewport")
    });
    assert_eq!(
        (viewport.0.to_string(), viewport.1.to_string()),
        (width.to_string(), height.to_string()),
        "the window opens at {size}"
    );
    assert_eq!(
        unshown(config.path()),
        seeded,
        "the window holds the toast but has drawn no frame with it"
    );

    app.update(|cx| {
        window
            .update(cx, |_, window, cx| window.draw(cx).clear(cx))
            .expect("draw the window");
    });
    bounds.flush();
    let toast = bounds
        .element_info(PREVIOUS_RUN_TOAST)
        .expect("the previous-run toast records its box");
    let painted = toast.displayed_text.as_deref().unwrap_or_default();
    assert!(
        painted.contains(newest_site.as_str()),
        "the {size} frame must paint the newest crash site {newest_site} in the clamped \
         headline; it paints {painted:?}"
    );
    let stack = bounds
        .element_info(DEGRADED_TOAST_STACK)
        .expect("the toast stack is drawn");
    assert!(
        stack.y > 0.0 && stack.y + stack.height < viewport.1,
        "the toast stack is clipped by the {size} viewport: {stack:?}"
    );
    assert!(
        inside(&toast, viewport.0, viewport.1),
        "the previous-run toast lies inside the {size} viewport: {toast:?}"
    );
    assert_eq!(
        unshown(config.path()),
        seeded,
        "the frame that draws the toast is not yet presented"
    );

    let ran = app.update(|cx| {
        window
            .update(cx, |_, window, cx| window.simulate_next_frame(cx))
            .expect("deliver the next frame")
    });
    assert!(
        ran > 0,
        "the drawn frame scheduled the acknowledgement of {seeded:?}"
    );
    assert_eq!(
        unshown(config.path()),
        Vec::<String>::new(),
        "the next frame marks every shown record seen"
    );
    assert_eq!(
        record_bytes(&seen_dir),
        history_bytes,
        "every acknowledged record keeps its bytes in the history, after the ones it held"
    );
    Acknowledged {
        app,
        window,
        bounds,
        config,
        test_env: env,
    }
}

/// A message longer than the toast's one-line headline, over several lines.
const LONG_MESSAGE: &str = "called `Result::unwrap()` on an `Err` value: the vault index is \
                            corrupt\nfirst bad entry: Projects/Holon/Now.org\nsecond bad entry: \
                            Projects/Holon/Plain-Text Layer.org, Projects/Holon/Dogfooding & \
                            Agents.org, Projects/Holon/Cross-Cutting Concerns.org";

/// A record an earlier start already showed.
const SEEN_MESSAGE: &str = "an earlier crash, already shown\nwith a second line";

/// One unshown record with [`LONG_MESSAGE`], and one already in the seen dir.
fn a_long_record_and_a_seen_one(config: &Path) -> String {
    let seen_dir = config.join(SEEN_DIR);
    std::fs::create_dir_all(&seen_dir).expect("create the seen dir");
    let seen = PanicRecord {
        message: SEEN_MESSAGE.to_string(),
        location: "earlier.rs:7:3".to_string(),
        thread: "main".to_string(),
    };
    std::fs::write(
        seen_dir.join("1.json"),
        serde_json::to_vec_pretty(&seen).expect("serialize a record"),
    )
    .expect("seed a seen record");
    one_run(config, LONG_MESSAGE)
}

/// Dispatch a real left click at the centre of `info`.
fn click(app: &mut TestApp, window: AnyWindowHandle, info: &ElementInfo) {
    let (x, y) = info.center();
    let position = gpui::point(gpui::px(x), gpui::px(y));
    app.update(|cx| {
        window
            .update(cx, |_, win, cx| {
                win.dispatch_event(
                    gpui::MouseMoveEvent {
                        position,
                        pressed_button: None,
                        modifiers: Default::default(),
                    }
                    .to_platform_input(),
                    cx,
                );
                win.dispatch_event(
                    gpui::MouseDownEvent {
                        position,
                        button: gpui::MouseButton::Left,
                        modifiers: Default::default(),
                        click_count: 1,
                        first_mouse: false,
                    }
                    .to_platform_input(),
                    cx,
                );
                win.dispatch_event(
                    gpui::MouseUpEvent {
                        position,
                        button: gpui::MouseButton::Left,
                        modifiers: Default::default(),
                        click_count: 1,
                    }
                    .to_platform_input(),
                    cx,
                );
            })
            .expect("window alive for the click");
    });
}

fn wheel(app: &mut TestApp, window: AnyWindowHandle, x: f32, y: f32, dy: f32) {
    app.update(|cx| {
        window
            .update(cx, |_, win, cx| {
                win.dispatch_event(
                    gpui::ScrollWheelEvent {
                        position: gpui::point(gpui::px(x), gpui::px(y)),
                        delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(dy))),
                        ..Default::default()
                    }
                    .to_platform_input(),
                    cx,
                );
            })
            .expect("the window is alive for a wheel event")
    });
}

fn draw(app: &mut TestApp, window: AnyWindowHandle, bounds: &BoundsRegistry) {
    app.run_until_parked();
    app.update(|cx| {
        window
            .update(cx, |_, window, cx| window.draw(cx).clear(cx))
            .expect("draw the window");
    });
    bounds.flush();
}

/// The text every painted crash-history entry displays, keyed by element id.
fn painted_history(bounds: &BoundsRegistry) -> Vec<(String, String)> {
    let mut painted: Vec<(String, String)> = bounds
        .all_elements()
        .into_iter()
        .filter(|(id, _)| id.starts_with("text-crash-record:"))
        .map(|(id, info)| (id, info.displayed_text.as_deref().unwrap_or("").to_string()))
        .collect();
    painted.sort();
    painted
}

#[test]
fn settings_shows_every_crash_record_in_full() {
    let Acknowledged {
        mut app,
        window,
        bounds,
        config,
        test_env,
    } = open_and_acknowledge("1400x900", a_long_record_and_a_seen_one);
    let seen_before = record_bytes(&config.path().join(SEEN_DIR));

    let gear = bounds
        .element_info(SETTINGS_GEAR_ID)
        .expect("the toolbar gear records its box");
    click(&mut app, window, &gear);
    draw(&mut app, window, &bounds);

    let integrations = bounds
        .all_elements()
        .into_iter()
        .filter(|(id, _)| id.starts_with("text-integration:"))
        .count();
    assert!(
        integrations > 0,
        "the gear click opens the Settings modal, whose integrations section paints its rows"
    );
    // The crash history lies below the fold of the modal, and rows out of sight
    // are not built: scroll down to it as a person does.
    let (x, y) = bounds
        .all_elements()
        .into_iter()
        .find(|(id, _)| id.starts_with("text-integration:"))
        .map(|(_, info)| info.center())
        .expect("an integration row");
    for _ in 0..10 {
        let shown = painted_history(&bounds);
        if [LONG_MESSAGE, SEEN_MESSAGE]
            .iter()
            .all(|m| shown.iter().any(|(_, text)| text == m))
        {
            break;
        }
        wheel(&mut app, window, x, y, -400.0);
        draw(&mut app, window, &bounds);
    }
    let painted = painted_history(&bounds);
    let bodies: Vec<&str> = painted
        .iter()
        .filter(|(id, _)| id.ends_with("-body"))
        .map(|(_, text)| text.as_str())
        .collect();
    for message in [LONG_MESSAGE, SEEN_MESSAGE] {
        assert!(
            bodies.contains(&message),
            "the open Settings modal must paint the full message {message:?} of a kept crash \
             record; the crash history paints {painted:#?}"
        );
    }
    assert_eq!(
        record_bytes(&config.path().join(SEEN_DIR)),
        seen_before,
        "reading the crash history changes no record"
    );

    std::mem::forget((app, bounds, config, test_env));
}

#[test]
fn copy_puts_the_whole_crash_history_on_the_clipboard() {
    let Acknowledged {
        mut app,
        window,
        bounds,
        config,
        test_env,
    } = open_and_acknowledge("1400x900", a_long_record_and_a_seen_one);
    let open = bounds
        .element_info(&open_settings_id(SettingsSection::CrashHistory))
        .expect("the previous-run toast offers the crash history");
    click(&mut app, window, &open);
    draw(&mut app, window, &bounds);

    let copy = bounds
        .element_info(CRASH_HISTORY_COPY_ID)
        .unwrap_or_else(|| {
            panic!(
                "the crash history offers a {CRASH_HISTORY_COPY_ID:?} button; it paints {:#?}",
                painted_history(&bounds)
            )
        });
    assert!(
        inside(&copy, 1400.0, 900.0),
        "the Copy button lies inside the viewport: {copy:?}"
    );
    click(&mut app, window, &copy);
    app.run_until_parked();

    let copied = app
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("Copy leaves text on the clipboard");
    assert_eq!(copied, CrashHistory::of_this_process().to_text());
    for message in [LONG_MESSAGE, SEEN_MESSAGE] {
        assert!(
            copied.contains(message),
            "the copied history holds the full message {message:?}: {copied}"
        );
    }

    std::mem::forget((app, bounds, config, test_env));
}

#[test]
fn the_doorbell_opens_the_crash_history() {
    let Acknowledged {
        mut app,
        window,
        bounds,
        config,
        test_env,
    } = open_and_acknowledge("1400x900", a_long_record_and_a_seen_one);
    let viewport = (1400.0, 900.0);

    let open = open_settings_id(SettingsSection::CrashHistory);
    let button = bounds.element_info(&open).unwrap_or_else(|| {
        panic!(
            "the previous-run toast offers a {open:?} button into the crash history; the toast \
             stack paints {:?}",
            bounds
                .element_info(DEGRADED_TOAST_STACK)
                .and_then(|s| s.displayed_text)
        )
    });
    assert!(
        inside(&button, viewport.0, viewport.1),
        "the crash history button lies inside the viewport: {button:?}"
    );
    click(&mut app, window, &button);
    draw(&mut app, window, &bounds);

    let bodies: Vec<(String, ElementInfo)> = bounds
        .all_elements()
        .into_iter()
        .filter(|(id, _)| id.starts_with("text-crash-record:") && id.ends_with("-body"))
        .collect();
    let long = bodies
        .iter()
        .find(|(_, info)| info.displayed_text.as_deref() == Some(LONG_MESSAGE))
        .unwrap_or_else(|| {
            panic!("the button opens Settings on the crash history; it paints {bodies:#?}")
        });
    assert!(
        inside(&long.1, viewport.0, viewport.1),
        "the newest record is inside the viewport once the history opens: {:?}",
        long.1
    );

    std::mem::forget((app, bounds, config, test_env));
}

#[test]
fn a_previous_run_is_seen_on_the_frame_after_the_one_that_drew_it() {
    records_are_seen_after_a_drawn_frame("1400x900", one_previous_run);
}

#[test]
fn a_crash_loop_is_painted_and_seen_on_the_frame_after_the_one_that_drew_it() {
    records_are_seen_after_a_drawn_frame("1400x900", a_crash_loop);
}

#[test]
fn a_crash_loop_fits_a_600px_window() {
    records_are_seen_after_a_drawn_frame("1400x600", a_crash_loop);
}

#[test]
fn a_crash_loop_of_long_messages_fits_a_900px_window() {
    records_are_seen_after_a_drawn_frame("1400x900", a_crash_loop_with_long_messages);
}

#[test]
fn a_wide_glyph_message_fits_a_900px_window() {
    records_are_seen_after_a_drawn_frame("1400x900", a_wide_glyph_message);
}

#[test]
fn a_crash_loop_names_its_site_in_a_390px_phone_window() {
    records_are_seen_after_a_drawn_frame("390x844", a_crash_loop);
}

#[test]
fn a_crash_loop_names_its_site_in_a_360px_phone_window() {
    records_are_seen_after_a_drawn_frame("360x780", a_crash_loop);
}

#[test]
fn a_crash_loop_names_its_site_in_a_400px_tall_window() {
    records_are_seen_after_a_drawn_frame("820x400", a_crash_loop);
}

#[test]
fn a_crash_loop_fits_the_smallest_window() {
    records_are_seen_after_a_drawn_frame("300x200", a_crash_loop);
}
