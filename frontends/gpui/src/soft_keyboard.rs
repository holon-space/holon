//! Soft-keyboard focus lifecycle.
//!
//! The platform keyboard is up while a text field has the focus. Each window
//! has one slot: the [`crate::text_field::TextField`] the keyboard is up for. A
//! field drawn with the focus takes the slot and shows the keyboard when the
//! slot named another field. Whenever the field in the slot may have lost the
//! focus (a draw without it, a blur), [`check_soon`] looks again
//! after [`KEYBOARD_HIDE_GRACE`] and hides the keyboard if that field still has
//! no focus. It reads only the state then, so the order in which gpui delivers
//! focus, blur and draws does not matter.
//!
//! A field that is no longer drawn keeps the focus, because the window's `Root`
//! holds it: the caret line scrolled out of sight keeps its keyboard, and who
//! closes a popup or layer with a field must move the focus.
//!
//! A tap on a text field asks for the keyboard again even when the field
//! already has the focus: the system's back key closes the keyboard and
//! leaves the focus where it was ([`input_tapped`]).
//!
//! Only [`platform_show_keyboard`] / [`platform_hide_keyboard`] are
//! platform-specific. The decision *policy* compiles on every target so a
//! windowed PBT on the desktop can drive it and read back
//! [`keyboard_hide_requests`].

use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use gpui::AnyWindowHandle;
use gpui::App;
use gpui::AppContext;
use gpui::FocusHandle;
use gpui::Global;
use gpui::MouseButton;
use gpui::MouseDownEvent;
use gpui::SharedString;
use gpui::WeakFocusHandle;
use gpui::Window;
use gpui::WindowId;

use crate::text_field::TextFieldKind;

static KEYBOARD_SHOW_REQUESTS: AtomicU64 = AtomicU64::new(0);
static KEYBOARD_HIDE_REQUESTS: AtomicU64 = AtomicU64::new(0);

/// How long a check waits before it looks at the focus. A focus that moves
/// from field to field lands within it, also when the next field is drawn
/// only in a later frame.
pub const KEYBOARD_HIDE_GRACE: std::time::Duration = std::time::Duration::from_millis(150);

/// Number of raise requests the lifecycle has issued to the platform.
pub fn keyboard_show_requests() -> u64 {
    KEYBOARD_SHOW_REQUESTS.load(Ordering::SeqCst)
}

/// Number of dismiss requests the lifecycle has issued to the platform.
/// The soft-keyboard invariant is observable through this counter: it may
/// only advance while no text input holds window focus.
pub fn keyboard_hide_requests() -> u64 {
    KEYBOARD_HIDE_REQUESTS.load(Ordering::SeqCst)
}

/// The field the keyboard is up for.
struct Slot {
    key: SharedString,
    focus: WeakFocusHandle,
}

#[derive(Default)]
struct Slots(HashMap<WindowId, Option<Slot>>);

impl Global for Slots {}

fn slot<'a>(window: &Window, cx: &'a mut App) -> &'a mut Option<Slot> {
    if !cx.has_global::<Slots>() {
        cx.set_global(Slots::default());
        cx.on_window_closed(window_closed).detach();
    }
    let id = window.window_handle().window_id();
    cx.global_mut::<Slots>().0.entry(id).or_default()
}

/// A window that closes takes its keyboard with it.
fn window_closed(cx: &mut App, window: WindowId) {
    if let Some(field) = cx.global_mut::<Slots>().0.remove(&window).flatten() {
        tracing::debug!(key = %field.key, "soft keyboard: hide (the window closed)");
        platform_hide_keyboard();
    }
}

/// A text field is drawn in this frame.
pub(crate) fn field_drawn(
    kind: TextFieldKind,
    key: &SharedString,
    focus: &FocusHandle,
    window: &Window,
    cx: &mut App,
) {
    let focused = focus.is_focused(window);
    let slot = slot(window, cx);
    let mine = slot.as_ref().is_some_and(|field| field.key == *key);
    if focused {
        *slot = Some(Slot {
            key: key.clone(),
            focus: focus.downgrade(),
        });
        if !mine {
            tracing::debug!(?kind, %key, "soft keyboard: show (a text field has the focus)");
            platform_show_keyboard();
        }
    } else if mine {
        check_soon(window.window_handle(), cx);
    }
}

/// After the grace, hides the keyboard unless the field in the slot has the
/// focus.
pub(crate) fn check_soon(window: AnyWindowHandle, cx: &mut App) {
    cx.spawn(async move |cx| {
        cx.background_executor().timer(KEYBOARD_HIDE_GRACE).await;
        if let Err(e) = cx.update_window(window, |_, window, cx| check(window, cx)) {
            tracing::debug!("soft keyboard: no check, the window is gone: {e:#}");
        }
    })
    .detach();
}

fn check(window: &Window, cx: &mut App) {
    let slot = slot(window, cx);
    let Some(field) = slot.as_ref() else {
        return;
    };
    let focused = field
        .focus
        .upgrade()
        .is_some_and(|focus| focus.is_focused(window));
    if focused {
        return;
    }
    tracing::debug!(key = %field.key, "soft keyboard: hide (the field lost the focus)");
    *slot = None;
    platform_hide_keyboard();
}

/// A press on a text input, in the capture phase so the input cannot stop it.
/// Only a left press is a tap: the touch classifier sends a long press as a
/// right press and a scroll as wheel events.
pub fn input_tapped(event: &MouseDownEvent, _: &mut Window, _: &mut App) {
    if event.button != MouseButton::Left {
        return;
    }
    tracing::debug!("soft keyboard: show (tap on a text input)");
    platform_show_keyboard();
}

fn platform_show_keyboard() {
    KEYBOARD_SHOW_REQUESTS.fetch_add(1, Ordering::SeqCst);
    #[cfg(any(target_os = "ios", target_os = "android"))]
    gpui_mobile::show_keyboard();
    #[cfg(all(feature = "mobile", not(any(target_os = "ios", target_os = "android"))))]
    tracing::warn!(
        "soft keyboard show requested but this platform has no soft-keyboard backend (mobile \
         feature enabled on a desktop OS) — input continues via hardware keyboard"
    );
}

fn platform_hide_keyboard() {
    KEYBOARD_HIDE_REQUESTS.fetch_add(1, Ordering::SeqCst);
    #[cfg(any(target_os = "ios", target_os = "android"))]
    gpui_mobile::hide_keyboard();
    #[cfg(all(feature = "mobile", not(any(target_os = "ios", target_os = "android"))))]
    tracing::warn!(
        "soft keyboard hide requested but this platform has no soft-keyboard backend (mobile \
         feature enabled on a desktop OS)"
    );
}
