//! While a join runs, the Settings "Devices" section says that the copy goes
//! on, and calls it no error, in a REAL window over a REAL booted session.
//!
//! One fixed sequence: the join is held by an address that never answers, so
//! each case costs the 30 s of a dead dial, and the only state to reach is
//! "this many joins run". The ops around a join are drawn in
//! `pairing_entry_windowed`.
//!
//! Run: `cargo test -p holon-gpui --features pbt --test
//! main pairing_copy_line_windowed:: -- --test-threads=1`
//! ⚠ `--test-threads=1` mandatory (gpui `HeadlessAppContext` is not
//! parallel-safe).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::net::UdpSocket;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use gpui::AssetSource;
use gpui::ClipboardItem;
use gpui::HeadlessAppContext;
use gpui::InputEvent;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::reactive::ReactiveEngine;
use holon_gpui::RebindHandle;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::launch_holon_window_rebindable;
use holon_gpui::navigation_state::NavigationState;
use holon_gpui::share_ui::DEGRADED_TOAST_STACK;
use holon_integration_tests::pbt::composed::builder::compose_sut_windowed_base_seeded;
use holon_integration_tests::pbt::op_write_cap::IdResolver;
use holon_loro::device_pairing_op::DevicePairing;
use holon_loro::device_pairing_op::DevicePairingOperations;
use holon_loro::device_pairing_op::PairingInvite;
use holon_pbt_core::ComponentSet;
use pbt_harness::windowed_wide::real_text_system;

use crate::pbt_harness;
use crate::pbt_harness::settle::HANG_DEADLINE;
use crate::pbt_harness::settle::Pump;
use crate::pbt_harness::settle::pump_parks;
use crate::pbt_harness::settle::settle_window;
use crate::pbt_harness::settle::wait_until;
use crate::pbt_harness::touch::touch_tap;

const WINDOW: &str = "1512x900";
const WINDOW_W: f32 = 1512.0;
const WINDOW_H: f32 = 900.0;

/// Bounds ids of the section, spelled out so that the test compiles, and goes
/// red, on a build without the line.
const SETTINGS_GEAR: &str = "settings-gear";
const PASTE: &str = "pairing-paste";
const CONFIRM_ADOPT: &str = "pairing-confirm-adopt";
const STATUS: &str = "pairing-status";
const COPYING: &str = "pairing-copying";

/// A valid node key that no device here holds (RFC 8032, test 1).
const NOBODY: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";

struct Screen {
    app: RefCell<HeadlessAppContext>,
    bounds: BoundsRegistry,
    rebind: RebindHandle,
    engine: Arc<ReactiveEngine>,
}

impl Screen {
    fn settle(&self) {
        settle_window(
            &*self.app.borrow(),
            &self.bounds,
            self.engine.ui_watermark(),
            &mut || {},
            HANG_DEADLINE,
        )
        .unwrap_or_else(|e| panic!("window settle: {e}"));
    }

    fn text(&self, id: &str) -> Option<String> {
        self.bounds
            .element_info(id)
            .and_then(|i| i.displayed_text.map(|t| t.to_string()))
    }

    /// Pump until `ready`; a settle would wait for the end of the join.
    fn wait(&self, ready: impl Fn(&Self) -> bool) -> bool {
        let app = self.app.borrow();
        wait_until(
            &*app,
            self.engine.ui_watermark(),
            &mut || {
                pump_parks(|go_on| Pump::run_until_parked(&*app, go_on));
                self.bounds.flush();
            },
            &mut || ready(self),
            HANG_DEADLINE.at_most(Duration::from_secs(10)),
        )
    }

    /// Tap `id`, after a scroll of the modal until it lies inside the window.
    fn tap(&self, id: &str) -> Result<(), String> {
        if !self.wait(|s| s.bounds.element_info(id).is_some()) {
            return Err(format!("the window paints no {id}"));
        }
        let window = self.rebind.window();
        for _ in 0..40 {
            let info = self.bounds.element_info(id).expect("painted");
            let r = info.clip.layout;
            let lines = if r.y < 0.0 {
                3.0
            } else if r.y + r.height > WINDOW_H {
                -3.0
            } else {
                let (x, y) = info.center();
                let at = gpui::point(gpui::px(x), gpui::px(y));
                touch_tap(&mut self.app.borrow_mut(), window, at);
                return Ok(());
            };
            let position = gpui::point(gpui::px(WINDOW_W / 2.0), gpui::px(WINDOW_H / 2.0));
            self.app.borrow_mut().update(|cx| {
                window
                    .update(cx, |_, win, cx| {
                        let to = gpui::MouseMoveEvent {
                            position,
                            pressed_button: None,
                            modifiers: Default::default(),
                        };
                        win.dispatch_event(to.to_platform_input(), cx);
                        let scroll = gpui::ScrollWheelEvent {
                            position,
                            delta: gpui::ScrollDelta::Lines(gpui::point(0.0, lines)),
                            modifiers: Default::default(),
                            touch_phase: gpui::TouchPhase::Moved,
                        };
                        win.dispatch_event(scroll.to_platform_input(), cx);
                    })
                    .expect("window alive for the scroll")
            });
            self.wait(|_| true);
        }
        Err(format!("no scroll brings {id} inside the window"))
    }

    fn join(&self, invite: &str) -> Result<(), String> {
        self.app
            .borrow_mut()
            .update(|cx| cx.write_to_clipboard(ClipboardItem::new_string(invite.to_string())));
        self.tap(PASTE)?;
        self.tap(CONFIRM_ADOPT)
    }

    fn check(&self) -> Result<(), String> {
        if !self.wait(|s| s.text(COPYING).is_some()) {
            return Err("a join runs and the section does not say so".into());
        }
        let told = (self.text(STATUS), self.text(DEGRADED_TOAST_STACK));
        if told != (None, None) {
            return Err(format!("a running join is told as an error: {told:?}"));
        }

        // A press outside the modal closes it; a press on the gear closes it
        // and opens it again.
        let corner = gpui::point(gpui::px(4.0), gpui::px(WINDOW_H - 4.0));
        touch_tap(&mut self.app.borrow_mut(), self.rebind.window(), corner);
        if !self.wait(|s| s.bounds.element_info(PASTE).is_none()) {
            return Err("the Settings modal did not close".into());
        }
        self.tap(SETTINGS_GEAR)?;
        if !self.wait(|s| s.text(COPYING).is_some()) {
            return Err("the line is lost when Settings opens again".into());
        }

        self.join("no invite at all")?;
        if !self.wait(|s| s.text(STATUS).is_some()) {
            return Err("the refused second join says nothing".into());
        }
        if self.text(COPYING).is_none() {
            return Err("the end of the second join hides the first one".into());
        }

        self.settle();
        let status = self.text(STATUS).unwrap_or_default();
        if !status.contains("pairing dial") {
            return Err(format!("the ended join names no cause: {status:?}"));
        }
        match self.text(COPYING) {
            Some(line) => Err(format!("no join runs, but the section says {line:?}")),
            None => Ok(()),
        }
    }
}

/// An invite of this session, changed to name a device that never answers.
async fn invite_of_nobody(pairing: &DevicePairing, mute: &UdpSocket) -> String {
    let offer = pairing
        .pair_offer("write".to_string())
        .await
        .expect("a fresh session can offer");
    pairing.pair_cancel().await.expect("the offer cancels");
    let response = offer.response.expect("pair_offer responds");
    let holon_api::Value::String(json) = response else {
        panic!("pair_offer responds with {response:?}");
    };
    let response: serde_json::Value = serde_json::from_str(&json).expect("the response is JSON");
    let invite = response["invite"].as_str().expect("the response's invite");
    let mut json = serde_json::to_value(PairingInvite::decode(invite).expect("own invite"))
        .expect("invite to JSON");
    let at = mute.local_addr().expect("the mute socket's address");
    json["containers"][0]["addr"] =
        serde_json::json!({ "id": NOBODY, "addrs": [{ "Ip": at.to_string() }] });
    serde_json::from_value::<PairingInvite>(json)
        .expect("the edited invite still matches the schema")
        .encode()
        .expect("invite encodes")
}

#[test]
fn a_running_join_says_that_the_copy_goes_on() {
    // SAFETY: single-threaded test setup, before any window or runtime thread
    // reads the environment.
    unsafe { std::env::set_var("HOLON_INITIAL_WINDOW_SIZE", WINDOW) };
    let assets: Arc<dyn AssetSource> = Arc::new(());
    let mut app = HeadlessAppContext::with_platform(real_text_system(), assets, || {
        gpui_platform::current_headless_renderer()
    });
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let resolver: IdResolver = Arc::new(Mutex::new(BTreeMap::new()));
    let set = ComponentSet::full_headless();
    let bundle = runtime.block_on(compose_sut_windowed_base_seeded(&set, &resolver, &[], &[]));
    let engine = bundle.reactive.clone().expect("booted ReactiveEngine");
    let frontend = bundle.frontend.clone().expect("booted frontend component");
    let pairing = frontend
        .device_pairing()
        .expect("the session's DevicePairing");
    let mute = UdpSocket::bind("127.0.0.1:0").expect("a socket that nobody reads");
    let invite = runtime.block_on(invite_of_nobody(&pairing, &mute));

    let bounds = BoundsRegistry::new();
    let rebind = app
        .update(|cx| {
            launch_holon_window_rebindable(
                bundle.session.clone().expect("booted FrontendSession"),
                engine.clone(),
                runtime.handle().clone(),
                NavigationState::new(),
                bounds.clone(),
                None,
                Some(frontend.degraded_bus().expect("the session's bus")),
                None,
                "Holon-PairingCopyLine-Windowed",
                cx,
            )
        })
        .expect("window opened over the booted session");
    let screen = Screen {
        app: RefCell::new(app),
        bounds,
        rebind,
        engine,
    };
    screen.settle();

    let verdict = screen
        .tap(SETTINGS_GEAR)
        .map(|()| screen.settle())
        .and_then(|()| screen.join(&invite))
        .and_then(|()| screen.check());

    // Torn down before the verdict: a red inside a live window also trips
    // gpui's leak detector.
    let Screen { app, rebind, .. } = screen;
    drop(rebind);
    let mut app = app.into_inner();
    app.update(|cx| cx.shutdown());
    app.run_until_parked();
    std::mem::forget(app);
    std::mem::forget(bundle);
    verdict.unwrap_or_else(|e| panic!("{e}"));
}
