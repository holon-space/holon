//! Settings paints on a session whose secret store refuses every read, in a
//! REAL window at phone width, and each secret row says the store cannot be
//! read.
//!
//! This is the render path of an Android or iOS build: the store there is
//! the platform fallback that refuses every operation. The refusal, not where
//! the store came from, is what the modal must survive and disclose, so the
//! session is bound to that same refusing store here.
//!
//! Run: `cargo test -p holon-gpui --features pbt --test
//! main settings_unreadable_secret_store_windowed:: -- --test-threads=1`
//! ⚠ `--test-threads=1` mandatory (gpui `HeadlessAppContext` is not
//! parallel-safe).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;

use gpui::AssetSource;
use gpui::HeadlessAppContext;
use gpui::InputEvent;
use gpui::MouseButton;
use gpui::Pixels;
use gpui::Point;
use holon_frontend::geometry::GeometryProvider;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::launch_holon_window_rebindable;
use holon_gpui::navigation_state::NavigationState;
use holon_gpui::share_ui::COPY_LABEL;
use holon_integration_tests::pbt::composed::builder::compose_sut_windowed_base_with_secret_store;
use holon_integration_tests::pbt::op_write_cap::IdResolver;
use holon_pbt_core::ComponentSet;
use pbt_harness::windowed_wide::real_text_system;

use crate::pbt_harness;
use crate::pbt_harness::settle::HangDeadline;
use crate::pbt_harness::settle::settle_window;
use crate::pbt_harness::windowed_wide::SETTLE_DEADLINE;

fn settle_frame(
    app: &HeadlessAppContext,
    bounds: &BoundsRegistry,
    engine: &holon_frontend::reactive::ReactiveEngine,
    deadline: HangDeadline,
) {
    settle_window(app, bounds, engine.ui_watermark(), &mut || {}, deadline)
        .unwrap_or_else(|e| panic!("window settle: {e}"));
}

/// The toolbar affordance that opens Settings — the modal's only door.
const SETTINGS_GEAR: &str = "settings-gear";

/// What the Todoist row's note must open with. Kept in step with
/// `pref_field.rs`'s `SECRET_UNREADABLE` by this test failing if it changes.
const UNREADABLE_NOTE: &str = "Can't read the keychain";

const NOT_SET: &str = "Not set";

const TODOIST_NOTE_ELEMENT: &str = "pref-note-todoist.api_key";
const TODOIST_VALUE_ELEMENT: &str = "pref-value-todoist.api_key";

/// Click the note's copy control (a [`COPY_LABEL`] element inside the note)
/// and read the clipboard back. `None`: the note offers no such control.
fn note_copy(
    app: &mut HeadlessAppContext,
    window: gpui::AnyWindowHandle,
    bounds: &BoundsRegistry,
    engine: &holon_frontend::reactive::ReactiveEngine,
) -> Option<Option<String>> {
    let all = bounds.all_elements();
    let parent_of: BTreeMap<&str, Option<&str>> = all
        .iter()
        .map(|(id, info)| (id.as_str(), info.parent_id.as_deref()))
        .collect();
    let in_note = |id: &str| {
        let mut next = Some(id);
        while let Some(cur) = next {
            if cur == TODOIST_NOTE_ELEMENT {
                return true;
            }
            next = parent_of.get(cur).copied().flatten();
        }
        false
    };
    let (_, copy) = all
        .iter()
        .find(|(id, info)| info.displayed_text.as_deref() == Some(COPY_LABEL) && in_note(id))?;
    app.update(|cx| {
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(
            "clipboard before the copy".to_string(),
        ))
    });
    click_at(app, window, center_of(copy), "note copy");
    settle_frame(app, bounds, engine, SETTLE_DEADLINE);
    Some(
        app.update(|cx| cx.read_from_clipboard())
            .and_then(|item| item.text()),
    )
}

/// A phone viewport, as on Android and iOS.
const PHONE_VIEWPORT: (f32, f32) = (390.0, 780.0);
const PHONE_WINDOW: &str = "390x780";

/// The note's text size (`text_xs`): a note at least twice this high holds
/// two lines or more.
const NOTE_TEXT_PX: f32 = 12.0;

fn painted_texts(bounds: &BoundsRegistry) -> Vec<String> {
    bounds
        .all_elements()
        .into_iter()
        .filter_map(|(_, info)| info.displayed_text.as_deref().map(str::to_string))
        .collect()
}

fn click_at(
    app: &mut HeadlessAppContext,
    window: gpui::AnyWindowHandle,
    center: Point<Pixels>,
    what: &str,
) {
    app.update(|cx| {
        window
            .update(cx, |_, win, cx| {
                win.dispatch_event(
                    gpui::MouseMoveEvent {
                        position: center,
                        pressed_button: None,
                        modifiers: Default::default(),
                    }
                    .to_platform_input(),
                    cx,
                );
                win.dispatch_event(
                    gpui::MouseDownEvent {
                        position: center,
                        button: MouseButton::Left,
                        modifiers: Default::default(),
                        click_count: 1,
                        first_mouse: false,
                    }
                    .to_platform_input(),
                    cx,
                );
                win.dispatch_event(
                    gpui::MouseUpEvent {
                        position: center,
                        button: MouseButton::Left,
                        modifiers: Default::default(),
                        click_count: 1,
                    }
                    .to_platform_input(),
                    cx,
                );
            })
            .unwrap_or_else(|e| panic!("window alive for the {what} click: {e}"));
    });
}

fn center_of(info: &holon_frontend::geometry::ElementInfo) -> Point<Pixels> {
    let (x, y) = info.center();
    Point {
        x: Pixels::from(x),
        y: Pixels::from(y),
    }
}

fn census(bounds: &BoundsRegistry) -> String {
    let mut tags: BTreeMap<String, usize> = BTreeMap::new();
    for (_, info) in bounds.all_elements() {
        if let Some(node) = &info.vm_node {
            *tags.entry(node.tag.to_string()).or_default() += 1;
        }
    }
    format!("{tags:?}")
}

#[test]
fn settings_paint_and_disclose_a_secret_store_that_cannot_be_read() {
    let text_system = real_text_system();
    let assets: Arc<dyn AssetSource> = Arc::new(());
    let mut app = HeadlessAppContext::with_platform(text_system, assets, || {
        gpui_platform::current_headless_renderer()
    });

    let home = tempfile::tempdir().expect("tempdir for HOME");
    // SAFETY: single-threaded test binary (`--test-threads=1`), set before the
    // app boots and before any thread reads the environment.
    unsafe { std::env::set_var("HOME", home.path()) };
    // The environment must NOT supply this one, or the row renders through the
    // locked path instead.
    // SAFETY: as above.
    unsafe { std::env::remove_var("TODOIST_API_KEY") };
    // The window, not only the viewport, is phone wide, or the note has room
    // to run past the viewport edge unseen.
    // SAFETY: as above.
    unsafe { std::env::set_var("HOLON_INITIAL_WINDOW_SIZE", PHONE_WINDOW) };

    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    let resolver: IdResolver = Arc::new(Mutex::new(BTreeMap::new()));
    let set = ComponentSet::full_headless();
    let bundle = runtime.block_on(async {
        compose_sut_windowed_base_with_secret_store(
            &set,
            &resolver,
            Arc::new(holon_secrets::UnavailableKeychainStore::new()),
        )
        .await
    });
    let session = bundle
        .session
        .clone()
        .expect("full_headless -> booted FrontendSession");
    let engine = bundle
        .reactive
        .clone()
        .expect("full_headless -> booted ReactiveEngine");

    let (_expr, rows) = session.preferences_render_data();
    let todoist = rows
        .iter()
        .find(|r| r.get("key").and_then(|v| v.as_string()) == Some("todoist.api_key"))
        .expect("the Todoist key is a settings row");
    assert!(
        matches!(
            todoist.get("secret_unreadable"),
            Some(holon_api::Value::String(_))
        ),
        "the session must be bound to the refusing store, or this test paints nothing new: \
         {todoist:?}"
    );

    let bounds = BoundsRegistry::new();
    let nav = NavigationState::new();
    let rebind = app
        .update(|cx| {
            launch_holon_window_rebindable(
                session.clone(),
                engine.clone(),
                runtime.handle().clone(),
                nav,
                bounds.clone(),
                None,
                None,
                None,
                "Holon-UnreadableSecretStore-Windowed",
                cx,
            )
        })
        .expect("window opened over the booted session");

    let (width_px, height_px) = PHONE_VIEWPORT;
    engine
        .ui_state()
        .set_viewport(holon_frontend::reactive::ViewportInfo {
            width_px,
            height_px,
            scale_factor: 1.0,
        });
    app.update(|cx| rebind.set_safe_area_bottom(0.0, cx));
    settle_frame(&app, &bounds, &engine, SETTLE_DEADLINE);

    let gear = bounds
        .element_info(SETTINGS_GEAR)
        .unwrap_or_else(|| panic!("the toolbar gear is the only door into Settings"));
    let window = rebind.window();
    click_at(&mut app, window, center_of(&gear), "gear");
    settle_frame(&app, &bounds, &engine, SETTLE_DEADLINE);

    let texts = painted_texts(&bounds);
    let widgets = census(&bounds);
    let note_info = bounds.element_info(TODOIST_NOTE_ELEMENT);
    let note = note_info.as_ref().and_then(|i| i.displayed_text.clone());
    let copied = note_copy(&mut app, window, &bounds, &engine);
    let value = bounds
        .element_info(TODOIST_VALUE_ELEMENT)
        .and_then(|i| i.displayed_text.clone());

    // Tear down BEFORE asserting: a red inside a live window also trips gpui's
    // leak detector, which buries the real failure under a handle dump.
    drop(rebind);
    app.update(|cx| cx.shutdown());
    app.run_until_parked();
    std::mem::forget(app);
    std::mem::forget(bundle);

    assert!(
        !texts.is_empty(),
        "the Settings modal painted nothing: {widgets}"
    );
    let note = note.unwrap_or_else(|| {
        let keychain: Vec<_> = texts.iter().filter(|t| t.contains("keychain")).collect();
        panic!(
            "the Todoist row painted no note {TODOIST_NOTE_ELEMENT:?}: {widgets}; painted keychain \
             texts {keychain:?}"
        )
    });
    assert!(
        note.starts_with(UNREADABLE_NOTE) && note.contains("refusing"),
        "the row must say the keychain cannot be read and why; it painted {note:?}"
    );
    let note_info = note_info.expect("the note painted text, so it has bounds");
    let layout = note_info.clip.layout;
    assert!(
        layout.x + layout.width > width_px || layout.height >= 2.0 * NOTE_TEXT_PX,
        "vacuous: the note fits one line ({layout:?}), so its fit judges nothing"
    );
    match &copied {
        None => panic!("the note offers no {COPY_LABEL:?} control"),
        Some(Some(got)) if got.contains(&*note) => {}
        Some(got) => panic!(
            "{COPY_LABEL:?} on the note left {got:?} on the clipboard, not the note {note:?}"
        ),
    }
    let note_line = [(TODOIST_NOTE_ELEMENT.to_string(), note_info)];
    pbt_harness::text_fit::assert_text_inside_window(
        &note_line,
        width_px,
        "the Todoist note in Settings",
    );
    let value =
        value.unwrap_or_else(|| panic!("the Todoist row's value painted nothing: {widgets}"));
    assert_eq!(
        value.trim(),
        NOT_SET,
        "an unreadable store holds nothing the row may claim"
    );
}
