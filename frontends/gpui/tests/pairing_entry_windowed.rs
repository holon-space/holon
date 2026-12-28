//! The Settings "Devices" section pairs a second own device, in a REAL window
//! over a REAL booted session.
//!
//! Stateful: a drawn sequence of taps (the Android path, `touch_tap`) and
//! clicks on Offer, Copy invite, Cancel, Paste, Confirm adopt, Dismiss and a
//! Settings close-and-reopen. After every settled step:
//! - the invite is painted ⇔ the backend advertises the offer (read from the
//!   session's advertiser, not from a label);
//! - every refused op paints its cause in the section AND in a toast;
//! - Copy puts exactly the painted invite on the clipboard;
//! - only Confirm adopt dispatches `device.pair_with_owner`;
//! - no toast and no condition holds an invite this session minted.
//!
//! Run: `cargo test -p holon-gpui --features pbt --test
//! main pairing_entry_windowed:: -- --test-threads=1`
//! ⚠ `--test-threads=1` mandatory (gpui `HeadlessAppContext` is not
//! parallel-safe).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;

use gpui::AssetSource;
use gpui::HeadlessAppContext;
use gpui::InputEvent;
use holon_conditions::ConditionBus;
use holon_frontend::geometry::ElementInfo;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::reactive::ReactiveEngine;
use holon_gpui::RebindHandle;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::launch_holon_window_rebindable;
use holon_gpui::navigation_state::NavigationState;
use holon_gpui::share_ui::DEGRADED_TOAST_STACK;
use holon_gpui::share_ui::NotifyShareUi;
use holon_gpui::share_ui::ShareTicket;
use holon_gpui::share_ui::ShareUiState;
use holon_integration_tests::pbt::composed::builder::ComposedSut;
use holon_integration_tests::pbt::composed::builder::compose_sut_windowed_base_seeded;
use holon_integration_tests::pbt::op_write_cap::IdResolver;
use holon_loro::device_pairing_op::DevicePairing;
use holon_loro::device_pairing_op::DevicePairingOperations;
use holon_loro::device_pairing_op::PairingInvite;
use holon_loro::iroh_advertiser::IrohAdvertiser;
use holon_loro::shared_tree::SharedTreeId;
use holon_pbt_core::ComponentSet;
use pbt_harness::windowed_wide::real_text_system;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use crate::pbt_harness;
use crate::pbt_harness::settle::HANG_DEADLINE;
use crate::pbt_harness::settle::HangDeadline;
use crate::pbt_harness::settle::settle_window;
use crate::pbt_harness::touch::touch_tap;

const WINDOW: &str = "1512x900";
const WINDOW_W: f32 = 1512.0;
const WINDOW_H: f32 = 900.0;

/// Bounds ids of the Devices section (`holon_gpui::pairing_ui`). Spelled out
/// here so the test compiles, and goes red, on a build without the section.
const SETTINGS_GEAR: &str = "settings-gear";
const DEVICES_SECTION: &str = "devices-section";
const OFFER: &str = "pairing-offer";
const INVITE: &str = "pairing-invite";
const COPY_INVITE: &str = "pairing-copy-invite";
const CANCEL: &str = "pairing-cancel";
const PASTE: &str = "pairing-paste";
const CONFIRM_ADOPT: &str = "pairing-confirm-adopt";
const DISMISS: &str = "pairing-dismiss";
const STATUS: &str = "pairing-status";
const FIELD: &str = "pairing-invite-field";
const JOIN: &str = "pairing-join";

/// Tab presses that must reach any Devices control from the open modal.
const MAX_TABS: usize = 16;

/// The chars of an invite typed key by key: each key costs a frame, and an
/// invite is hundreds of chars.
const TYPED_CHARS: usize = 16;

/// What the section says when the field holds no invite (the join's Pre).
const NO_INVITE: &str = "no invite";
const OP_SETTLE: HangDeadline = HANG_DEADLINE;

/// Each case replays several window settles, so few cases.
const CASES: u32 = 6;

#[derive(Debug, Clone, Copy)]
enum Input {
    Tap,
    Click,
    /// Tab until the control holds focus, then Enter.
    Key,
}

#[derive(Debug, Clone, Copy)]
enum Drawn {
    /// The invite this window painted last; a closed one when none is painted.
    OwnLive,
    Empty,
    Whitespace,
    Garbage,
    /// A well-formed invite for a container this device has no document for.
    UnknownContainer,
    /// An invite whose offer was cancelled before the test started.
    ClosedOffer,
}

#[derive(Debug, Clone, Copy)]
enum Step {
    Offer(Input),
    CopyInvite(Input),
    Cancel(Input),
    /// Clipboard holds the drawn invite; Paste fills the field and asks to
    /// confirm when the field is not blank.
    Paste(Drawn, Input),
    /// The clipboard holds a picture and no text. Paste says so and leaves the
    /// field as it is.
    PasteNoText(Input),
    /// The drawn invite entered into the field from the keyboard; its last
    /// [`TYPED_CHARS`] key by key, what is before them with the paste shortcut.
    /// First the given number of Backspace presses erase the old text's end.
    Type(Drawn, usize),
    /// The drawn invite entered key by key to its last char, after
    /// Backspace has erased the old text char by char.
    TypeWhole(Drawn),
    /// Select the whole text of the field and copy it, or cut it.
    TakeFromField(Take),
    Join(Input),
    ConfirmAdopt(Input),
    Dismiss(Input),
    Reopen(Input),
}

#[derive(Debug, Clone, Copy)]
enum Take {
    Copy,
    Cut,
}

fn input() -> impl Strategy<Value = Input> {
    prop_oneof![Just(Input::Tap), Just(Input::Click), Just(Input::Key)]
}

/// The settings gear has no keyboard path.
fn pointer() -> impl Strategy<Value = Input> {
    prop_oneof![Just(Input::Tap), Just(Input::Click)]
}

fn drawn() -> impl Strategy<Value = Drawn> {
    prop_oneof![
        Just(Drawn::OwnLive),
        Just(Drawn::Empty),
        Just(Drawn::Whitespace),
        Just(Drawn::Garbage),
        Just(Drawn::UnknownContainer),
        Just(Drawn::ClosedOffer),
    ]
}

/// Backspace presses on the text the field holds.
fn erased() -> impl Strategy<Value = usize> {
    0..4usize
}

/// A drawn invite entered by keyboard: mostly its end, sometimes the whole of
/// it, over whatever the section shows.
fn typed() -> impl Strategy<Value = Step> {
    prop_oneof![
        3 => (drawn(), erased()).prop_map(|(d, n)| Step::Type(d, n)),
        1 => drawn().prop_map(Step::TypeWhole),
    ]
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        3 => input().prop_map(Step::Offer),
        2 => input().prop_map(Step::CopyInvite),
        2 => input().prop_map(Step::Cancel),
        3 => (drawn(), input()).prop_map(|(d, i)| Step::Paste(d, i)),
        1 => input().prop_map(Step::PasteNoText),
        1 => prop_oneof![Just(Take::Copy), Just(Take::Cut)].prop_map(Step::TakeFromField),
        2 => typed(),
        2 => input().prop_map(Step::Join),
        3 => input().prop_map(Step::ConfirmAdopt),
        1 => input().prop_map(Step::Dismiss),
        1 => pointer().prop_map(Step::Reopen),
    ]
}

/// The fixed sequences, in a test of their own: the hang limit holds per test.
fn static_examples() -> Vec<Vec<Step>> {
    use Input::*;
    vec![
        // A second Offer while one is live: the refusal is painted.
        vec![Step::Offer(Tap), Step::Offer(Click), Step::Cancel(Tap)],
        // An empty paste: nothing comes into the field, nothing is dispatched.
        vec![Step::Paste(Drawn::Empty, Tap), Step::ConfirmAdopt(Tap)],
        vec![Step::Paste(Drawn::Whitespace, Click), Step::Dismiss(Click)],
        vec![
            Step::Paste(Drawn::Garbage, Tap),
            Step::ConfirmAdopt(Tap),
            Step::Paste(Drawn::UnknownContainer, Click),
            Step::ConfirmAdopt(Click),
        ],
        vec![
            Step::Offer(Tap),
            Step::CopyInvite(Tap),
            Step::Reopen(Tap),
            Step::CopyInvite(Click),
            Step::Cancel(Click),
        ],
        vec![
            Step::Paste(Drawn::ClosedOffer, Tap),
            Step::ConfirmAdopt(Tap),
        ],
        // No text to paste: over an empty field, and over an invite that waits
        // for its confirm.
        vec![
            Step::PasteNoText(Tap),
            Step::Paste(Drawn::Garbage, Tap),
            Step::PasteNoText(Click),
            Step::ConfirmAdopt(Tap),
        ],
        // An invite leaves the field again.
        vec![
            Step::Paste(Drawn::ClosedOffer, Tap),
            Step::TakeFromField(Take::Copy),
            Step::TakeFromField(Take::Cut),
            Step::TakeFromField(Take::Copy),
        ],
        // Keyboard only: every control reached by Tab and pressed by Enter,
        // and invites typed into the field.
        vec![
            Step::Offer(Key),
            Step::CopyInvite(Key),
            Step::Cancel(Key),
            Step::Type(Drawn::Whitespace, 0),
            Step::Join(Key),
            Step::Type(Drawn::Garbage, 0),
            Step::Join(Key),
            Step::ConfirmAdopt(Key),
            Step::Paste(Drawn::UnknownContainer, Key),
            Step::Dismiss(Key),
        ],
        vec![
            Step::Paste(Drawn::ClosedOffer, Click),
            Step::Type(Drawn::UnknownContainer, 1),
            Step::Join(Key),
            Step::ConfirmAdopt(Key),
        ],
        // Join with this device's own live invite: refused by name, never a
        // self-pair.
        vec![
            Step::Offer(Tap),
            Step::Paste(Drawn::OwnLive, Tap),
            Step::ConfirmAdopt(Tap),
            Step::Cancel(Tap),
        ],
    ]
}

/// A whole invite entered by keyboard, over a pasted one and while an offer is
/// live. In a test of its own, because each erased or typed char costs a frame.
fn whole_invite_typed() -> Vec<Step> {
    use Input::*;
    vec![
        Step::Offer(Tap),
        Step::Paste(Drawn::ClosedOffer, Click),
        Step::TypeWhole(Drawn::UnknownContainer),
        Step::Join(Key),
        Step::ConfirmAdopt(Key),
        Step::Cancel(Tap),
    ]
}

struct Booted {
    app: RefCell<HeadlessAppContext>,
    bundle: ComposedSut,
    engine: Arc<ReactiveEngine>,
    bus: Arc<ConditionBus>,
    bounds: BoundsRegistry,
    rebind: RebindHandle,
    runtime: Arc<tokio::runtime::Runtime>,
    advertiser: Arc<IrohAdvertiser>,
    store_dir: std::path::PathBuf,
}

impl Booted {
    fn settle(&self, deadline: HangDeadline) {
        settle_window(
            &*self.app.borrow(),
            &self.bounds,
            self.engine.ui_watermark(),
            &mut || {},
            deadline,
        )
        .unwrap_or_else(|e| panic!("window settle: {e}"));
    }

    fn press(&self, id: &str, input: Input) -> Result<(), String> {
        if let Input::Key = input {
            self.focus_by_tab(id)?;
            self.key("enter", None);
            return Ok(());
        }
        let info = self.reveal(id)?;
        let (x, y) = info.center();
        let at = gpui::point(gpui::px(x), gpui::px(y));
        let window = self.rebind.window();
        let mut app = self.app.borrow_mut();
        match input {
            Input::Key => unreachable!("handled above"),
            Input::Tap => touch_tap(&mut app, window, at),
            Input::Click => {
                drop(app);
                self.click(at);
            }
        }
        Ok(())
    }

    fn click(&self, at: gpui::Point<gpui::Pixels>) {
        let window = self.rebind.window();
        self.app.borrow_mut().update(|cx| {
            window
                .update(cx, |_, win, cx| {
                    for event in [
                        gpui::MouseMoveEvent {
                            position: at,
                            pressed_button: None,
                            modifiers: Default::default(),
                        }
                        .to_platform_input(),
                        gpui::MouseDownEvent {
                            position: at,
                            button: gpui::MouseButton::Left,
                            modifiers: Default::default(),
                            click_count: 1,
                            first_mouse: false,
                        }
                        .to_platform_input(),
                        gpui::MouseUpEvent {
                            position: at,
                            button: gpui::MouseButton::Left,
                            modifiers: Default::default(),
                            click_count: 1,
                        }
                        .to_platform_input(),
                    ] {
                        win.dispatch_event(event, cx);
                    }
                })
                .unwrap_or_else(|e| panic!("window alive for the click: {e}"))
        });
    }

    /// Dispatch one key; returns whether gpui handled it and the key contexts
    /// it was dispatched through.
    fn key(&self, key: &str, key_char: Option<String>) -> (bool, String) {
        self.keystroke(gpui::Keystroke {
            modifiers: Default::default(),
            key: key.to_string(),
            key_char,
        })
    }

    /// Press `key` with the platform's shortcut modifier.
    fn shortcut(&self, key: &str) {
        self.keystroke(gpui::Keystroke {
            modifiers: gpui::Modifiers::secondary_key(),
            key: key.to_string(),
            key_char: None,
        });
    }

    fn keystroke(&self, keystroke: gpui::Keystroke) -> (bool, String) {
        let window = self.rebind.window();
        let pressed = keystroke.to_string();
        self.app.borrow_mut().update(|cx| {
            window
                .update(cx, |_, win, cx| {
                    let contexts = format!("{:?}", win.context_stack());
                    (win.dispatch_keystroke(keystroke, cx), contexts)
                })
                .unwrap_or_else(|e| panic!("window alive for the {pressed} key: {e}"))
        })
    }

    fn focused(&self, id: &str) -> bool {
        self.bounds
            .element_info(id)
            .is_some_and(|i| i.focused == Some(true))
    }

    /// Tab from wherever focus is until `id` holds it.
    fn focus_by_tab(&self, id: &str) -> Result<(), String> {
        if self.bounds.element_info(id).is_none() {
            return Err(format!(
                "the window paints no {id}; painted: {:?}",
                self.painted_ids()
            ));
        }
        let mut presses = Vec::new();
        for _ in 0..MAX_TABS {
            if self.focused(id) {
                return Ok(());
            }
            presses.push(self.key("tab", None));
            self.settle(OP_SETTLE);
        }
        if self.focused(id) {
            return Ok(());
        }
        let focused: Vec<String> = self
            .bounds
            .all_elements()
            .into_iter()
            .filter(|(_, i)| i.focused == Some(true))
            .map(|(id, _)| id)
            .collect();
        Err(format!(
            "{MAX_TABS} Tab presses never focus {id}; focused: {focused:?}; (handled, key \
             contexts) per press: {presses:?}"
        ))
    }

    /// Press Backspace `presses` times: each takes the last char of the field.
    fn erase_by_key(&self, presses: usize) -> Result<(), String> {
        self.focus_by_tab(FIELD)?;
        let mut left = self.text(FIELD).unwrap_or_default();
        for _ in 0..presses {
            self.key("backspace", None);
            left.pop();
        }
        self.settle(OP_SETTLE);
        let got = self.text(FIELD).unwrap_or_default();
        if got != left {
            return Err(format!(
                "{presses} Backspace presses left {} chars in {FIELD}, not the first {}",
                got.chars().count(),
                left.chars().count()
            ));
        }
        Ok(())
    }

    /// Clear the invite field and enter `text`: at most its last `typed` chars
    /// key by key, what is before them with the paste shortcut.
    fn type_into_field(&self, text: &str, typed: usize) -> Result<(), String> {
        self.focus_by_tab(FIELD)?;
        self.shortcut("a");
        self.key("backspace", None);
        let pasted = text.chars().count().saturating_sub(typed);
        if pasted > 0 {
            self.set_clipboard(&text.chars().take(pasted).collect::<String>());
            self.shortcut("v");
        }
        for c in text.chars().skip(pasted) {
            let key = if c == ' ' {
                "space".to_string()
            } else {
                c.to_string()
            };
            self.key(&key, Some(c.to_string()));
        }
        self.settle(OP_SETTLE);
        let got = self.text(FIELD).unwrap_or_default();
        if got != text {
            return Err(format!(
                "typing {} chars left {} chars in {FIELD}",
                text.chars().count(),
                got.chars().count()
            ));
        }
        Ok(())
    }

    /// Scroll the Settings modal, as a user would, until `id` lies whole
    /// inside the window.
    fn reveal(&self, id: &str) -> Result<ElementInfo, String> {
        for _ in 0..40 {
            let info = self.bounds.element_info(id).ok_or_else(|| {
                format!(
                    "the window paints no {id}; painted: {:?}",
                    self.painted_ids()
                )
            })?;
            let r = info.clip.layout;
            let lines = if r.y < 0.0 {
                3.0
            } else if r.y + r.height > WINDOW_H {
                -3.0
            } else {
                return Ok(info);
            };
            let position = gpui::point(gpui::px(WINDOW_W / 2.0), gpui::px(WINDOW_H / 2.0));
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
                    .unwrap_or_else(|e| panic!("window alive for the scroll: {e}"))
            });
            self.settle(OP_SETTLE);
        }
        Err(format!(
            "scrolling the Settings modal never brings {id} inside the {WINDOW} window: {:?}",
            self.bounds.element_info(id).map(|i| i.clip.layout)
        ))
    }

    fn painted_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .bounds
            .all_elements()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        ids.sort();
        ids
    }

    fn text(&self, id: &str) -> Option<String> {
        self.bounds
            .element_info(id)
            .and_then(|i: ElementInfo| i.displayed_text.map(|t| t.to_string()))
    }

    fn toasts(&self) -> String {
        self.text(DEGRADED_TOAST_STACK).unwrap_or_default()
    }

    fn offer_live(&self) -> bool {
        self.runtime
            .block_on(self.advertiser.is_active(SharedTreeId::root().as_str()))
    }

    fn paired(&self) -> bool {
        holon_loro::pairing_swap::read_record(&self.store_dir)
            .expect("reading the pairing record")
            .is_some()
    }

    fn set_clipboard(&self, text: &str) {
        self.app
            .borrow_mut()
            .update(|cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.to_string())));
    }

    fn set_clipboard_picture(&self) {
        let picture = gpui::Image::from_bytes(gpui::ImageFormat::Png, vec![0x89, b'P', b'N', b'G']);
        self.app
            .borrow_mut()
            .update(|cx| cx.write_to_clipboard(gpui::ClipboardItem::new_image(&picture)));
    }

    /// The clipboard holds `text`, marked as sensitive.
    fn expect_secret_copy(&self, text: &str, what: &str) -> Result<(), String> {
        let item = self
            .app
            .borrow_mut()
            .update(|cx| cx.read_from_clipboard())
            .ok_or_else(|| format!("{what} left an empty clipboard"))?;
        let got = item.text().unwrap_or_default();
        if got != text {
            return Err(format!(
                "{what} left {} chars on the clipboard, not {}",
                got.len(),
                text.len()
            ));
        }
        if item.metadata().map(String::as_str) != Some("sensitive") {
            return Err(format!("{what} did not mark the text as sensitive"));
        }
        Ok(())
    }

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

fn boot() -> (Booted, Arc<DevicePairing>) {
    // SAFETY: single-threaded test setup, before any window or runtime thread
    // reads the environment.
    unsafe { std::env::set_var("HOLON_INITIAL_WINDOW_SIZE", WINDOW) };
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
    let session = bundle.session.clone().expect("booted FrontendSession");
    let engine = bundle.reactive.clone().expect("booted ReactiveEngine");
    let frontend = bundle.frontend.clone().expect("booted frontend component");
    let bus = frontend.degraded_bus().expect("the session's degraded bus");
    let pairing = frontend
        .device_pairing()
        .expect("the session's DevicePairing");
    let advertiser = runtime
        .block_on(frontend.share_backend())
        .expect("the session's share backend")
        .advertiser_for_test();
    let store_dir = frontend
        .loro_doc_store()
        .expect("the session's Loro store")
        .storage_dir()
        .to_path_buf();

    let bounds = BoundsRegistry::new();
    let rebind = app
        .update(|cx| {
            launch_holon_window_rebindable(
                session.clone(),
                engine.clone(),
                runtime.handle().clone(),
                NavigationState::new(),
                bounds.clone(),
                None,
                Some(bus.clone()),
                None,
                "Holon-PairingEntry-Windowed",
                cx,
            )
        })
        .expect("window opened over the booted session");
    let booted = Booted {
        app: RefCell::new(app),
        bundle,
        engine,
        bus,
        bounds,
        rebind,
        runtime,
        advertiser,
        store_dir,
    };
    booted.settle(OP_SETTLE);
    (booted, pairing)
}

/// The test's knowledge of the run: what each drawn invite is, and every
/// invite this session minted (none may reach a toast or a condition).
struct Fixture {
    closed: String,
    unknown_container: String,
    minted: Vec<String>,
    /// The kind of invite the field holds.
    field: Option<Drawn>,
    /// The kind of invite a Confirm adopt would dispatch.
    pasted: Option<Drawn>,
    /// The invite the window painted last.
    last_shown: Option<String>,
}

fn invite_of(response: holon_api::Value) -> String {
    let raw = response
        .as_string()
        .expect("pair_offer responds with a string");
    serde_json::from_str::<serde_json::Value>(raw).expect("pair_offer response is JSON")["invite"]
        .as_str()
        .expect("pair_offer response holds an invite")
        .to_string()
}

fn fixture(booted: &Booted, pairing: &DevicePairing) -> Fixture {
    let closed = booted.runtime.block_on(async {
        let offer = pairing
            .pair_offer("write".to_string())
            .await
            .expect("a fresh session can offer");
        pairing
            .pair_cancel()
            .await
            .expect("the offer just made cancels");
        invite_of(offer.response.expect("pair_offer responds"))
    });
    let mut json =
        serde_json::to_value(PairingInvite::decode(&closed).expect("own invite decodes"))
            .expect("invite to JSON");
    json["containers"][0]["shared_tree_id"] = serde_json::json!("no-such-container");
    let unknown_container = serde_json::from_value::<PairingInvite>(json)
        .expect("the edited invite still matches the schema")
        .encode()
        .expect("invite encodes");
    Fixture {
        minted: vec![closed.clone(), unknown_container.clone()],
        closed,
        unknown_container,
        field: None,
        pasted: None,
        last_shown: None,
    }
}

fn open_settings(booted: &Booted) -> Result<(), String> {
    booted.press(SETTINGS_GEAR, Input::Tap)?;
    booted.settle(OP_SETTLE);
    if booted.bounds.element_info(DEVICES_SECTION).is_none() {
        return Err(format!(
            "the Settings modal paints no {DEVICES_SECTION}; painted: {:?}",
            booted.painted_ids()
        ));
    }
    Ok(())
}

/// The cause a refused join must name. Every invite the fixture holds was
/// minted on this device, so a well-formed one for a known container is the
/// device's own.
fn join_cause(kind: Drawn) -> &'static str {
    match kind {
        Drawn::Garbage => "not valid base64",
        Drawn::UnknownContainer => "has no document for",
        Drawn::OwnLive | Drawn::ClosedOffer => "made by this device",
        Drawn::Empty | Drawn::Whitespace => unreachable!("an empty paste offers no confirm"),
    }
}

fn expect_refusal(booted: &Booted, cause: &str, what: &str) -> Result<(), String> {
    let status = booted.text(STATUS).unwrap_or_default();
    if !status.contains(cause) {
        return Err(format!(
            "{what}: the section must paint the cause {cause:?}; {STATUS} reads {status:?}"
        ));
    }
    let toasts = booted.toasts();
    if !toasts.contains(cause) {
        return Err(format!(
            "{what}: a toast must carry the cause {cause:?}; the toast stack reads {toasts:?}"
        ));
    }
    Ok(())
}

fn apply(booted: &Booted, fx: &mut Fixture, step: Step) -> Result<(), String> {
    match step {
        Step::Offer(input) => {
            let was_live = booted.offer_live();
            booted.press(OFFER, input)?;
            booted.settle(OP_SETTLE);
            if was_live {
                expect_refusal(booted, "already offering a pair", "a second Offer")?;
            } else if !booted.offer_live() {
                return Err("Offer on an idle device left no live offer".into());
            }
        }
        Step::CopyInvite(input) => {
            let Some(shown) = booted.text(INVITE) else {
                return absent(booted, COPY_INVITE, "no invite is painted");
            };
            booted.set_clipboard("clipboard before the copy");
            booted.press(COPY_INVITE, input)?;
            booted.settle(OP_SETTLE);
            booted.expect_secret_copy(&shown, "Copy invite")?;
        }
        Step::Cancel(input) => {
            if booted.text(INVITE).is_none() {
                return absent(booted, CANCEL, "no invite is painted");
            }
            booted.press(CANCEL, input)?;
            booted.settle(OP_SETTLE);
            if booted.offer_live() {
                return Err("Cancel left the offer live".into());
            }
        }
        Step::Paste(Drawn::Empty, input) => {
            booted.set_clipboard("");
            paste_without_text(booted, input)?;
        }
        Step::Paste(kind, input) => {
            let text = drawn_text(fx, kind, " \n\t ");
            booted.set_clipboard(&text);
            fx.field = Some(kind);
            ask_to_confirm(booted, fx, PASTE, input, &text)?;
        }
        Step::PasteNoText(input) => {
            booted.set_clipboard_picture();
            paste_without_text(booted, input)?;
        }
        Step::Type(kind, _) | Step::TypeWhole(kind) => {
            let text = drawn_text(fx, kind, "   ");
            let paired_before = booted.paired();
            let held = booted.text(FIELD).unwrap_or_default().chars().count();
            let (erased, typed) = match step {
                Step::Type(_, erased) => (erased, TYPED_CHARS),
                _ => (held + 1, usize::MAX),
            };
            booted.erase_by_key(erased)?;
            booted.type_into_field(&text, typed)?;
            if booted.paired() != paired_before {
                return Err("typing dispatched a join; only Confirm adopt may".into());
            }
            fx.field = Some(kind);
            fx.pasted = None;
            absent(
                booted,
                CONFIRM_ADOPT,
                "the field changed after the last ask",
            )?;
        }
        Step::TakeFromField(take) => {
            let held = booted.text(FIELD).unwrap_or_default();
            booted.set_clipboard("clipboard before the copy");
            booted.focus_by_tab(FIELD)?;
            booted.shortcut("a");
            booted.shortcut(match take {
                Take::Copy => "c",
                Take::Cut => "x",
            });
            booted.settle(OP_SETTLE);
            if !held.is_empty() {
                booted.expect_secret_copy(&held, "a copy from the field")?;
            }
            let left = booted.text(FIELD).unwrap_or_default();
            let wanted = match take {
                Take::Copy => held.as_str(),
                Take::Cut => "",
            };
            if left != wanted {
                return Err(format!(
                    "{take:?} left {} chars in the field, not {}",
                    left.len(),
                    wanted.len()
                ));
            }
            if matches!(take, Take::Cut) && !held.is_empty() {
                fx.field = Some(Drawn::Empty);
                fx.pasted = None;
                absent(booted, CONFIRM_ADOPT, "the field was cut")?;
            }
        }
        Step::Join(input) => {
            let text = booted.text(FIELD).unwrap_or_default();
            ask_to_confirm(booted, fx, JOIN, input, &text)?;
        }
        Step::ConfirmAdopt(input) => {
            let Some(kind) = fx.pasted.take() else {
                return absent(booted, CONFIRM_ADOPT, "nothing is pasted");
            };
            let cause = join_cause(kind);
            booted.press(CONFIRM_ADOPT, input)?;
            booted.settle(OP_SETTLE);
            expect_refusal(booted, cause, "a refused join")?;
        }
        Step::Dismiss(input) => {
            if booted.bounds.element_info(DISMISS).is_none() {
                return Ok(());
            }
            booted.press(DISMISS, input)?;
            booted.settle(OP_SETTLE);
            fx.pasted = None;
            absent(booted, CONFIRM_ADOPT, "the join was dismissed")?;
        }
        Step::Reopen(input) => {
            booted.press(SETTINGS_GEAR, input)?;
            booted.settle(OP_SETTLE);
            booted.press(SETTINGS_GEAR, input)?;
            booted.settle(OP_SETTLE);
        }
    }
    check_invariants(booted, fx)
}

fn drawn_text(fx: &Fixture, kind: Drawn, whitespace: &str) -> String {
    match kind {
        Drawn::OwnLive => fx.last_shown.clone().unwrap_or_else(|| fx.closed.clone()),
        Drawn::Empty => String::new(),
        Drawn::Whitespace => whitespace.to_string(),
        // 13 url-safe chars: typeable, and no base64 length.
        Drawn::Garbage => "notaninvite12".to_string(),
        Drawn::UnknownContainer => fx.unknown_container.clone(),
        Drawn::ClosedOffer => fx.closed.clone(),
    }
}

/// Paste says that there is no text, and the field keeps what it holds.
fn paste_without_text(booted: &Booted, input: Input) -> Result<(), String> {
    let held = booted.text(FIELD);
    booted.press(PASTE, input)?;
    booted.settle(OP_SETTLE);
    expect_refusal(booted, "the clipboard holds no text", "a paste of no text")?;
    let holds = booted.text(FIELD);
    if holds != held {
        return Err(format!(
            "a paste of no text changed the field from {} to {} chars",
            held.map_or(0, |t| t.len()),
            holds.map_or(0, |t| t.len())
        ));
    }
    Ok(())
}

/// Press Paste or Join: a blank field is refused by the Pre with no dispatch,
/// anything else asks to confirm the adopt.
fn ask_to_confirm(
    booted: &Booted,
    fx: &mut Fixture,
    control: &str,
    input: Input,
    text: &str,
) -> Result<(), String> {
    let paired_before = booted.paired();
    booted.press(control, input)?;
    booted.settle(OP_SETTLE);
    if booted.paired() != paired_before {
        return Err(format!(
            "{control} dispatched a join; only Confirm adopt may"
        ));
    }
    if text.trim().is_empty() {
        fx.pasted = None;
        let status = booted.text(STATUS).unwrap_or_default();
        if !status.contains(NO_INVITE) {
            return Err(format!(
                "{control} on a blank field must say {NO_INVITE:?}; {STATUS} reads {status:?}"
            ));
        }
        return absent(booted, CONFIRM_ADOPT, "the field holds no invite");
    }
    fx.pasted = fx.field;
    if booted.bounds.element_info(CONFIRM_ADOPT).is_none() {
        return Err(format!(
            "{control} with an invite in the field must offer {CONFIRM_ADOPT}; painted: {:?}",
            booted.painted_ids()
        ));
    }
    Ok(())
}

fn absent(booted: &Booted, id: &str, why: &str) -> Result<(), String> {
    match booted.bounds.element_info(id) {
        None => Ok(()),
        Some(_) => Err(format!("{id} is painted although {why}")),
    }
}

fn check_invariants(booted: &Booted, fx: &mut Fixture) -> Result<(), String> {
    let shown = booted.text(INVITE);
    let live = booted.offer_live();
    if shown.is_some() != live {
        return Err(format!(
            "invite painted = {} but the backend offer is live = {live}",
            shown.is_some()
        ));
    }
    if let Some(invite) = shown {
        if !fx.minted.contains(&invite) {
            fx.minted.push(invite.clone());
        }
        fx.last_shown = Some(invite);
    }
    let toasts = booted.toasts();
    let conditions = format!("{:?}", booted.bus.current());
    for invite in &fx.minted {
        if toasts.contains(invite.as_str()) {
            return Err("a toast holds an invite".into());
        }
        if conditions.contains(invite.as_str()) {
            return Err("a condition holds an invite".into());
        }
    }
    Ok(())
}

/// Back to idle between cases: withdraw a live offer and drop a pending join
/// through the section itself.
fn reset(booted: &Booted, fx: &mut Fixture) -> Result<(), String> {
    if booted.text(INVITE).is_some() {
        apply(booted, fx, Step::Cancel(Input::Click))?;
    }
    if booted.bounds.element_info(DISMISS).is_some() {
        apply(booted, fx, Step::Dismiss(Input::Click))?;
    }
    fx.pasted = None;
    Ok(())
}

fn run_case(booted: &Booted, fx: &mut Fixture, steps: &[Step]) -> Result<(), String> {
    let outcome = steps.iter().enumerate().try_for_each(|(i, step)| {
        apply(booted, fx, *step).map_err(|e| format!("step {i} {step:?}: {e}"))
    });
    outcome.and_then(|()| reset(booted, fx))
}

/// Open the Devices section over a session of its own and `play` cases in it.
fn in_devices_section(play: impl FnOnce(&Booted, &mut Fixture) -> Result<(), String>) {
    let (booted, pairing) = boot();
    let mut fx = fixture(&booted, &pairing);

    let verdict = open_settings(&booted)
        .and_then(|()| check_invariants(&booted, &mut fx))
        .and_then(|()| play(&booted, &mut fx));

    booted.shutdown();
    verdict.unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn the_devices_section_offers_copies_cancels_and_joins_in_fixed_sequences() {
    in_devices_section(|booted, fx| {
        for (n, steps) in static_examples().iter().enumerate() {
            run_case(booted, fx, steps).map_err(|e| format!("example {n}: {e}"))?;
        }
        Ok(())
    });
}

#[test]
fn the_devices_section_offers_copies_cancels_and_joins_with_a_whole_invite_typed() {
    in_devices_section(|booted, fx| run_case(booted, fx, &whole_invite_typed()));
}

#[test]
fn the_devices_section_offers_copies_cancels_and_joins_in_drawn_sequences() {
    in_devices_section(|booted, fx| {
        let fx = RefCell::new(fx);
        let mut runner = TestRunner::new(Config {
            cases: CASES,
            failure_persistence: None,
            ..Config::default()
        });
        runner
            .run(&prop::collection::vec(step(), 1..8), |steps| {
                run_case(booted, &mut fx.borrow_mut(), &steps).map_err(TestCaseError::fail)
            })
            .map_err(|e| e.to_string())
    });
}

impl Booted {
    fn share_dialogs(&self, change: impl FnOnce(&mut ShareUiState)) {
        self.app.borrow_mut().update(|cx| {
            self.rebind.share_state(cx).update(cx, |s, cx| {
                change(s);
                cx.emit(NotifyShareUi);
                cx.notify();
            })
        });
        self.settle(OP_SETTLE);
    }

    /// Click down the lower half of the open share dialog, over its left
    /// button, until `answered`. The dialog's parts record no bounds.
    fn click_left_button(&self, answered: impl Fn(&Self) -> bool) -> Result<(), String> {
        for below_middle in (0..120).step_by(8) {
            self.click(gpui::point(
                gpui::px(WINDOW_W / 2.0 - 250.0),
                gpui::px(WINDOW_H / 2.0 + below_middle as f32),
            ));
            if answered(self) {
                return Ok(());
            }
        }
        Err("no click on the left button of the dialog had an effect".to_string())
    }

    fn accept_error(&self) -> Option<String> {
        self.app
            .borrow_mut()
            .update(|cx| self.rebind.share_state(cx).read(cx).accept_error.clone())
    }
}

fn copy_a_ticket(booted: &Booted) -> Result<(), String> {
    const TICKET: &str = "a-ticket-that-lets-its-holder-in";
    booted.set_clipboard("before");
    booted.share_dialogs(|s| {
        s.open_share(ShareTicket {
            ticket: TICKET.to_string(),
            shared_tree_id: "tree".to_string(),
            mount_block_id: "block:mount".to_string(),
        })
    });
    booted.click_left_button(|b| {
        let item = b.app.borrow_mut().update(|cx| cx.read_from_clipboard());
        item.and_then(|item| item.text()).as_deref() != Some("before")
    })?;
    booted.expect_secret_copy(TICKET, "Copy ticket")?;
    booted.share_dialogs(ShareUiState::close_share);
    Ok(())
}

fn accept_without_a_ticket(booted: &Booted, cause: &str) -> Result<(), String> {
    booted.share_dialogs(ShareUiState::open_accept);
    booted.click_left_button(|b| b.accept_error().is_some())?;
    let shown = booted.accept_error().unwrap_or_default();
    booted.share_dialogs(ShareUiState::close_accept);
    if shown != cause {
        return Err(format!("Paste & accept must say {cause:?}, not {shown:?}"));
    }
    Ok(())
}

/// An example, not a property: the two dialogs have one button each and no
/// inputs beside these three states of the clipboard.
#[test]
fn a_share_ticket_is_copied_as_sensitive_and_a_paste_without_one_says_why() {
    let (booted, _) = boot();
    let verdict = copy_a_ticket(&booted)
        .and_then(|()| {
            booted.set_clipboard_picture();
            accept_without_a_ticket(&booted, "Nothing pasted: the clipboard holds no text")
        })
        .and_then(|()| {
            booted.set_clipboard("  ");
            accept_without_a_ticket(&booted, "Nothing pasted: copy a ticket first")
        });
    booted.shutdown();
    verdict.unwrap_or_else(|e| panic!("{e}"));
}
