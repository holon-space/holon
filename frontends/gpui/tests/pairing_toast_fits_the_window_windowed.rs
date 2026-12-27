//! A toast or banner the user can read: every line inside the window.
//!
//! The pairing disclosure's lines carry an absolute archive path and the query
//! that finds the conflict copies (D93.a). Both are longer than the toast box,
//! and neither can be recovered from anywhere else in the UI, so a line that
//! runs past the window edge is the disclosure not arriving at all.
//!
//! The banners (device key, deferred re-import, oracle) carry the same kind of
//! text: a keychain cause with a device id, an archive path, a finding. On a
//! phone the right part of each was off screen.
//!
//! `share_ui`'s own tests judge the STRINGS `toast_lines` returns; only a real
//! window judges where those strings land.
//!
//! Run: `cargo test -p holon-gpui --features pbt --test
//! main pairing_toast_fits_the_window_windowed:: -- --test-threads=1`
//! ⚠ `--test-threads=1` mandatory (gpui `HeadlessAppContext` is not
//! parallel-safe).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use gpui::AssetSource;
use gpui::HeadlessAppContext;
use gpui::InputEvent;
use holon_conditions::Condition;
use holon_conditions::ConditionBus;
use holon_conditions::ConditionKind;
use holon_frontend::geometry::ElementInfo;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::reactive::ReactiveEngine;
use holon_gpui::RebindHandle;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::launch_holon_window_rebindable;
use holon_gpui::navigation_state::NavigationState;
use holon_gpui::oracles_ui::ORACLE_BANNER;
use holon_gpui::oracles_ui::ORACLE_BANNER_COPY;
use holon_gpui::oracles_ui::ORACLE_BANNER_HEADLINE;
use holon_gpui::oracles_ui::ORACLE_BANNER_LINE;
use holon_gpui::share_ui::BANNER_COLUMN;
use holon_gpui::share_ui::COPY_LABEL;
use holon_gpui::share_ui::DEFERRED_REIMPORT_BANNER;
use holon_gpui::share_ui::DEFERRED_REIMPORT_COPY;
use holon_gpui::share_ui::DEFERRED_REIMPORT_HEADLINE;
use holon_gpui::share_ui::DEFERRED_REIMPORT_LOCATION;
use holon_gpui::share_ui::DEFERRED_REIMPORT_RETRY;
use holon_gpui::share_ui::DEGRADED_TOAST_STACK;
use holon_gpui::share_ui::DEVICE_KEY_ACTION;
use holon_gpui::share_ui::DEVICE_KEY_BANNER;
use holon_gpui::share_ui::DEVICE_KEY_BODY;
use holon_gpui::share_ui::DEVICE_KEY_COPY;
use holon_gpui::share_ui::DEVICE_KEY_HEADLINE;
use holon_gpui::share_ui::TOAST_LINE;
use holon_integration_tests::pbt::composed::builder::ComposedSut;
use holon_integration_tests::pbt::composed::builder::compose_sut_windowed_base_seeded;
use holon_integration_tests::pbt::op_write_cap::IdResolver;
use holon_oracles::status::Finding;
use holon_oracles::status::OracleStatus;
use holon_pbt_core::ComponentSet;
use pbt_harness::windowed_wide::real_text_system;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use crate::pbt_harness;
use crate::pbt_harness::settle::settle_window;
use crate::pbt_harness::text_fit::DISCLOSURE_TEXT_EXAMPLES;
use crate::pbt_harness::text_fit::disclosure_text;
use crate::pbt_harness::text_fit::text_outside_window;
use crate::pbt_harness::windowed_wide::SETTLE_DEADLINE;

const WINDOW: &str = "1512x900";
const WINDOW_W: f32 = 1512.0;
const WINDOW_H: f32 = 900.0;

/// A phone in portrait.
const PHONE: &str = "360x780";
const PHONE_W: f32 = 360.0;
const PHONE_H: f32 = 780.0;

/// Banner text size (`share_ui.rs`, `oracles_ui.rs`): text at least twice this
/// high holds two lines or more.
const BANNER_TEXT_PX: f32 = 12.0;

/// Each case is a full window settle, so the count stays small; the static
/// examples run first through the same check.
const BANNER_CASES: u32 = 4;

/// The stack's own inset from the right and bottom window edges
/// (`share_ui.rs`).
const STACK_INSET: f32 = 16.0;

/// The archive the pair writes into: an absolute path under the user's
/// Application Support, which is where the length comes from.
const ARCHIVE: &str =
    "/Users/martin/Library/Application Support/holon/loro-store/archive/20260908-011500";

struct Booted {
    app: std::cell::RefCell<HeadlessAppContext>,
    bundle: ComposedSut,
    engine: Arc<ReactiveEngine>,
    bus: Arc<ConditionBus>,
    bounds: BoundsRegistry,
    rebind: RebindHandle,
    _runtime: Arc<tokio::runtime::Runtime>,
}

impl Booted {
    fn scroll_at(&self, (x, y): (f32, f32), lines: f32) {
        let position = gpui::point(gpui::px(x), gpui::px(y));
        let window = self.rebind.window();
        self.app.borrow_mut().update(|cx| {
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
                        gpui::ScrollWheelEvent {
                            position,
                            delta: gpui::ScrollDelta::Lines(gpui::point(0.0, lines)),
                            modifiers: Default::default(),
                            touch_phase: gpui::TouchPhase::Moved,
                        }
                        .to_platform_input(),
                        cx,
                    );
                })
                .unwrap_or_else(|e| panic!("window alive for the scroll: {e}"));
        });
        self.settle();
    }

    /// Scrolls the banner column until `id` is painted whole inside the
    /// window; `None` when it never gets there.
    fn reveal(&self, id: &str) -> Option<ElementInfo> {
        for _ in 0..120 {
            let info = self.bounds.element_info(id)?;
            let whole = info.height + 0.5 >= info.clip.layout.height
                && info.width + 0.5 >= info.clip.layout.width
                && info.y + info.height <= PHONE_H;
            if whole {
                return Some(info);
            }
            let column = self.bounds.element_info(BANNER_COLUMN)?;
            let lines = if info.clip.layout.y < column.y {
                1.0
            } else {
                -1.0
            };
            self.scroll_at(column.center(), lines);
        }
        None
    }

    fn settle(&self) {
        settle_window(
            &*self.app.borrow(),
            &self.bounds,
            self.engine.ui_watermark(),
            &mut || {},
            SETTLE_DEADLINE,
        )
        .unwrap_or_else(|e| panic!("window settle: {e}"));
    }

    fn click(&self, info: &ElementInfo) {
        let (x, y) = info.center();
        let position = gpui::point(gpui::px(x), gpui::px(y));
        let window = self.rebind.window();
        self.app.borrow_mut().update(|cx| {
            window
                .update(cx, |_, win, cx| {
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
                .unwrap_or_else(|e| panic!("window alive for the click: {e}"));
        });
        self.settle();
    }

    fn clipboard(&self) -> Option<String> {
        self.app
            .borrow_mut()
            .update(|cx| cx.read_from_clipboard())
            .and_then(|item| item.text())
    }

    fn set_clipboard(&self, text: &str) {
        self.app
            .borrow_mut()
            .update(|cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.to_string())));
    }

    /// Tear down BEFORE asserting: a red inside a live window also trips
    /// gpui's leak detector, which buries the real failure under a handle dump.
    fn shutdown(self) {
        let Booted {
            app,
            bundle,
            rebind,
            ..
        } = self;
        drop(rebind);
        let mut app = app.into_inner();
        app.update(|cx| cx.shutdown());
        app.run_until_parked();
        std::mem::forget(app);
        std::mem::forget(bundle);
    }
}

fn boot(window: &str, title: &'static str) -> Booted {
    // Read by `launch_holon_window_impl`; must be set before the window opens.
    // SAFETY: single-threaded test setup, before any window or runtime thread
    // reads the environment.
    unsafe { std::env::set_var("HOLON_INITIAL_WINDOW_SIZE", window) };
    let text_system = real_text_system();
    let assets: Arc<dyn AssetSource> = Arc::new(());
    let mut app = HeadlessAppContext::with_platform(text_system, assets, || {
        gpui_platform::current_headless_renderer()
    });

    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    let resolver: IdResolver = Arc::new(Mutex::new(BTreeMap::new()));

    let set = ComponentSet::full_headless();
    let bundle = runtime
        .block_on(async { compose_sut_windowed_base_seeded(&set, &resolver, &[], &[]).await });
    let session = bundle
        .session
        .clone()
        .expect("full_headless -> booted FrontendSession");
    let engine = bundle
        .reactive
        .clone()
        .expect("full_headless -> booted ReactiveEngine");
    let bus = bundle
        .frontend
        .clone()
        .expect("full_headless -> booted frontend component")
        .degraded_bus()
        .expect("the booted session's degraded bus");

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
                Some(bus.clone()),
                None,
                title,
                cx,
            )
        })
        .expect("window opened over the booted session");

    let booted = Booted {
        app: std::cell::RefCell::new(app),
        bundle,
        engine,
        bus,
        bounds,
        rebind,
        _runtime: runtime,
    };
    booted.settle();
    booted
}

#[test]
fn every_pairing_toast_line_is_inside_the_window() {
    let booted = boot(WINDOW, "Holon-PairingToastFits-Windowed");

    // The disclosure a real pair raises (`device_pairing_op`), carried over the
    // session's own bus so the toast is built by the production bridge.
    booted.bus.emit(Condition {
        subject: "device".into(),
        reason: ConditionKind::PairingReimportedLocalContent {
            blocks: 4,
            conflict_copies: 1,
            types: vec!["recipe".into()],
            rows: [("person".to_string(), 2)].into(),
            replaced_types: vec![],
            kept_rows: vec!["person:ada".into()],
            archive: ARCHIVE.into(),
        },
    });

    let query = holon_loro::device_pairing_op::conflict_copies_query();
    booted.settle();
    assert!(
        booted.bounds.all_elements().iter().any(|(id, info)| {
            id.starts_with(TOAST_LINE)
                && info
                    .displayed_text
                    .as_deref()
                    .is_some_and(|t| t.contains(&query))
        }),
        "the settled window paints no toast line naming {query:?}"
    );

    let lines: Vec<(String, ElementInfo)> = booted
        .bounds
        .all_elements()
        .into_iter()
        .filter(|(id, _)| id.starts_with(TOAST_LINE))
        .collect();

    booted.shutdown();

    let painted: Vec<String> = lines
        .iter()
        .filter_map(|(_, i)| i.displayed_text.as_deref().map(str::to_string))
        .collect();
    assert!(
        painted.iter().any(|l| l.contains(&query)),
        "precondition: the disclosure must have painted its query line, else the bounds below \
         judge a toast that never opened. painted: {painted:?}"
    );

    for (id, info) in &lines {
        // The laid-out box: `ElementInfo`'s own rect is cut at the clip edge.
        let r = info.clip.layout;
        assert!(
            r.width > 0.0
                && r.height > 0.0
                && r.x >= 0.0
                && r.y >= 0.0
                && r.x + r.width <= WINDOW_W - STACK_INSET
                && r.y + r.height <= WINDOW_H - STACK_INSET,
            "the toast line {id} must lie inside the {WINDOW} window: what falls off the right \
             edge is the archive path and the predicate of the query, and neither is reachable \
             anywhere else. It is laid out at x={} y={} w={} h={} and reads {:?}",
            r.x,
            r.y,
            r.width,
            r.height,
            info.displayed_text
        );
    }
}

/// Every text line and control of the three banners: a button pushed off the
/// edge is as lost as a cut line.
fn is_banner_text(id: &str) -> bool {
    [
        DEVICE_KEY_HEADLINE,
        DEVICE_KEY_BODY,
        DEVICE_KEY_ACTION,
        DEVICE_KEY_COPY,
        DEFERRED_REIMPORT_HEADLINE,
        DEFERRED_REIMPORT_LOCATION,
        DEFERRED_REIMPORT_RETRY,
        DEFERRED_REIMPORT_COPY,
        ORACLE_BANNER_HEADLINE,
        ORACLE_BANNER_COPY,
    ]
    .contains(&id)
        || id.starts_with(ORACLE_BANNER_LINE)
}

/// Raise all three banners with `text` in the place a real condition puts its
/// variable part, and judge every banner text line of the settled frame.
fn banners_fit(booted: &Booted, text: &str) -> Result<(), String> {
    booted.bus.emit(Condition {
        subject: holon_conditions::condition_bus::DEVICE_KEY_SUBJECT.into(),
        reason: ConditionKind::DeviceKeyUnavailable {
            cause: text.to_string(),
        },
    });
    booted.bus.emit(Condition {
        subject: "device".into(),
        reason: ConditionKind::PairingReimportDeferred {
            orphans: 3,
            archive: text.to_string(),
        },
    });
    OracleStatus::global().set_structural(vec![Finding::violation(
        "inv-disclosure-fits",
        text.to_string(),
        UNIX_EPOCH,
    )]);
    booted.settle();

    let lines: Vec<(String, ElementInfo)> = booted
        .bounds
        .all_elements()
        .into_iter()
        .filter(|(id, _)| is_banner_text(id))
        .collect();
    let carrier = |id: String| -> Result<ElementInfo, String> {
        lines
            .iter()
            .find(|(i, info)| {
                *i == id
                    && info
                        .displayed_text
                        .as_deref()
                        .is_some_and(|t| t.contains(text))
            })
            .map(|(_, info)| info.clone())
            .ok_or_else(|| {
                format!("{id} does not paint the drawn text {text:?}; banner texts: {lines:?}")
            })
    };
    for id in [
        DEVICE_KEY_BODY.to_string(),
        DEFERRED_REIMPORT_LOCATION.to_string(),
        format!("{ORACLE_BANNER_LINE}0"),
    ] {
        let info = carrier(id.clone())?;
        // Non-vacuity: the text needs more than one line at this width, so
        // it either wraps (two lines high) or runs past the edge.
        let r = info.clip.layout;
        if !(r.x + r.width > PHONE_W || r.height >= 2.0 * BANNER_TEXT_PX) {
            return Err(format!(
                "vacuous: {id} fits one line ({info:?}), so it judges nothing"
            ));
        }
    }
    let mut errors = Vec::new();
    let outside = text_outside_window(&lines, PHONE_W);
    if !outside.is_empty() {
        errors.push(format!(
            "banner text runs out of the {PHONE} window:\n{}",
            outside.join("\n")
        ));
    }
    errors.extend(copy_misses(booted, text));
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
}

/// Each banner offers a control labelled [`COPY_LABEL`] that puts the full
/// text on the clipboard. Read back from the platform clipboard after a
/// click, so a control that writes nothing or a part fails.
fn copy_misses(booted: &Booted, text: &str) -> Vec<String> {
    let all = booted.bounds.all_elements();
    let parent_of: BTreeMap<&str, Option<&str>> = all
        .iter()
        .map(|(id, info)| (id.as_str(), info.parent_id.as_deref()))
        .collect();
    let under = |id: &str, banner: &str| {
        let mut next = Some(id);
        while let Some(cur) = next {
            if cur == banner {
                return true;
            }
            next = parent_of.get(cur).copied().flatten();
        }
        false
    };
    let mut misses = Vec::new();
    for banner in [DEVICE_KEY_BANNER, DEFERRED_REIMPORT_BANNER, ORACLE_BANNER] {
        let Some((copy_id, _)) = all.iter().find(|(id, info)| {
            info.displayed_text.as_deref() == Some(COPY_LABEL) && under(id, banner)
        }) else {
            misses.push(format!("{banner} offers no {COPY_LABEL:?} control"));
            continue;
        };
        let Some(copy) = booted.reveal(copy_id) else {
            misses.push(format!(
                "{COPY_LABEL:?} on {banner} never lies whole inside the {PHONE} window: {:?}",
                booted.bounds.element_info(copy_id).map(|i| i.clip.layout)
            ));
            continue;
        };
        booted.set_clipboard("clipboard before the copy");
        booted.click(&copy);
        match booted.clipboard() {
            Some(got) if got.contains(text) => {}
            got => misses.push(format!(
                "{COPY_LABEL:?} on {banner} left {got:?} on the clipboard, not the full text; \
                 click at {:?} (layout {:?}), toast stack {:?}",
                copy.center(),
                copy.clip.layout,
                booted
                    .bounds
                    .element_info(DEGRADED_TOAST_STACK)
                    .map(|s| (s.x, s.y, s.width, s.height)),
            )),
        }
    }
    misses
}

#[test]
fn every_banner_line_is_inside_a_phone_window() {
    let booted = boot(PHONE, "Holon-BannerTextFits-Windowed");

    let mut verdict: Result<(), String> = DISCLOSURE_TEXT_EXAMPLES
        .iter()
        .try_for_each(|t| banners_fit(&booted, t).map_err(|e| format!("example {t:?}: {e}")));
    if verdict.is_ok() {
        let mut runner = TestRunner::new(Config {
            cases: BANNER_CASES,
            failure_persistence: None,
            ..Config::default()
        });
        verdict = runner
            .run(&disclosure_text(), |text| {
                banners_fit(&booted, &text).map_err(TestCaseError::fail)
            })
            .map_err(|e| e.to_string());
    }

    booted.shutdown();
    verdict.unwrap_or_else(|e| panic!("{e}"));
}
