//! The Settings "Devices" section: pair a second own device (ADR 0033 section
//! 9 "Surface").
//!
//! The owner side offers an invite, copies it, and cancels it. The joining
//! side pastes or types the invite and confirms the adopt, which archives and
//! re-imports this device's content at the next start of Holon; until then
//! the join can be cancelled. The invite is a
//! secret: it is painted only here after the user's own Offer, and it never
//! enters a toast, a log line or a condition.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::*;
use gpui_component::FocusTrapElement;
use gpui_component::input::Copy;
use gpui_component::input::Cut;
use gpui_component::input::InputEvent;
use gpui_component::input::InputState;
use holon_api::EntityName;
use holon_api::JoinEnd;
use holon_api::Value;
use holon_frontend::FrontendSession;
use holon_frontend::render_epoch::UiWatermark;

use crate::clipboard;
use crate::geometry::BoundsRegistry;
use crate::geometry::TransparentTracker;
use crate::share_ui::DegradedToast;
use crate::share_ui::DegradedToastSink;
use crate::share_ui::LocalToastKind;
use crate::share_ui::NotifyShareUi;
use crate::share_ui::ShareUiState;
use crate::share_ui::ToastKind;
use crate::text_field::TextField;
use crate::text_field::TextFieldKind;

pub const DEVICES_SECTION: &str = "devices-section";
pub const PAIRING_OFFER: &str = "pairing-offer";
pub const PAIRING_INVITE: &str = "pairing-invite";
pub const PAIRING_COPY_INVITE: &str = "pairing-copy-invite";
pub const PAIRING_CANCEL: &str = "pairing-cancel";
pub const PAIRING_INVITE_FIELD: &str = "pairing-invite-field";
pub const PAIRING_PASTE: &str = "pairing-paste";
pub const PAIRING_JOIN: &str = "pairing-join";
pub const PAIRING_CONFIRM_ADOPT: &str = "pairing-confirm-adopt";
pub const PAIRING_DISMISS: &str = "pairing-dismiss";
pub const PAIRING_STATUS: &str = "pairing-status";
pub const PAIRING_COPYING: &str = "pairing-copying";
pub const PAIRING_READY: &str = "pairing-ready";
pub const PAIRING_RESTART: &str = "pairing-restart";
pub const PAIRING_CANCEL_JOIN: &str = "pairing-cancel-join";

const PHONE: bool = cfg!(any(target_os = "android", target_os = "ios"));

const NO_INVITE: &str =
    "The field holds no invite: paste or type the invite the other device shows.";
const CONFIRM_TEXT: &str = "Join this device to the other device's store? At the next start of \
                            Holon, this device's own content is archived and re-imported into \
                            that store. You can cancel until then; after that start it cannot be \
                            undone.";
const READY: &str = if PHONE {
    "The copy is here. Holon finishes it at the next start. \"Close Holon now\" in Settings, \
     Devices saves your text and closes Holon; then open Holon again."
} else {
    "The copy is here. Holon finishes it at the next start."
};
const RESTART_LABEL: &str = if PHONE {
    "Close Holon now"
} else {
    "Restart Holon now"
};
const JOIN_CANCELLED: &str = "The join is cancelled. This device keeps its own store.";
const COPYING: &str = "The copy from the other device goes on. A large store takes some minutes.";
const WITHDRAWN: &str = "The offer is withdrawn; its invite no longer pairs anyone.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Control {
    Offer,
    CopyInvite,
    Cancel,
    Field,
    Paste,
    Join,
    ConfirmAdopt,
    Dismiss,
    Restart,
    CancelJoin,
}

pub struct PairingUiState {
    session: Arc<FrontendSession>,
    rt_handle: tokio::runtime::Handle,
    watermark: Arc<UiWatermark>,
    share_ui: Entity<ShareUiState>,
    /// The invite of this session's live offer.
    invite: Option<String>,
    field: TextField,
    /// The trimmed invite a Confirm adopt dispatches; set by Paste or Join.
    asked: Option<String>,
    status: Option<String>,
    /// The joins that have not ended yet.
    joins: usize,
    /// A complete copy waits for the next start, as the disk said last.
    ready: bool,
    focus: HashMap<&'static str, FocusHandle>,
    /// The section's focus trap: Tab cycles through its controls once Settings
    /// focused it on open.
    section_focus: FocusHandle,
    _field_changes: Subscription,
}

impl PairingUiState {
    pub fn new(
        session: Arc<FrontendSession>,
        rt_handle: tokio::runtime::Handle,
        watermark: Arc<UiWatermark>,
        share_ui: Entity<ShareUiState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let field = TextField::new(
            TextFieldKind::Invite,
            "invite",
            window,
            cx,
            |state, _, _| state.placeholder("Invite from the other device"),
        );
        // An edit after Paste or Join withdraws the ask: Confirm adopt must
        // dispatch exactly what the field holds.
        let field_changes = cx.subscribe(field.state(), |this, field, event, cx| {
            if let InputEvent::Change = event {
                let now = field.read(cx).value().trim().to_string();
                if this.asked.as_deref() != Some(now.as_str()) {
                    this.asked = None;
                    cx.notify();
                }
            }
        });
        let focus = [
            PAIRING_OFFER,
            PAIRING_COPY_INVITE,
            PAIRING_CANCEL,
            PAIRING_PASTE,
            PAIRING_JOIN,
            PAIRING_CONFIRM_ADOPT,
            PAIRING_DISMISS,
            PAIRING_RESTART,
            PAIRING_CANCEL_JOIN,
        ]
        .into_iter()
        .map(|id| (id, cx.focus_handle().tab_stop(true)))
        .collect();
        Self {
            session,
            rt_handle,
            watermark,
            share_ui,
            invite: None,
            field,
            asked: None,
            status: None,
            joins: 0,
            ready: false,
            focus,
            section_focus: cx.focus_handle(),
            _field_changes: field_changes,
        }
    }

    /// An agent can cancel the join too, and a window can open after the copy
    /// came, so whoever opens Settings calls this.
    pub fn look_for_ready_copy(&mut self, cx: &mut Context<Self>) {
        match self.session.join_copy_is_ready() {
            Ok(ready) => self.ready = ready,
            Err(e) => {
                self.status = Some(format!("{e:#}"));
                return;
            }
        }
        if !self.ready {
            self.share_ui.update(cx, |share_ui, cx| {
                share_ui.take_back_local_toast(READY);
                cx.emit(NotifyShareUi);
                cx.notify();
            });
        }
    }

    /// The controls painted now, in Tab order.
    fn visible(&self) -> Vec<Control> {
        let mut out = vec![Control::Offer];
        if self.invite.is_some() {
            out.extend([Control::CopyInvite, Control::Cancel]);
        }
        out.extend([Control::Field, Control::Paste, Control::Join]);
        if self.asked.is_some() {
            out.extend([Control::ConfirmAdopt, Control::Dismiss]);
        }
        if self.ready {
            out.push(Control::Restart);
        }
        if self.ready || self.joins > 0 {
            out.push(Control::CancelJoin);
        }
        out
    }

    fn handle(&self, control: Control, cx: &App) -> FocusHandle {
        match control {
            Control::Field => self.field.read(cx).focus_handle(cx),
            other => self.focus[id_of(other)].clone(),
        }
    }

    pub fn section_focus(&self) -> FocusHandle {
        self.section_focus.clone()
    }

    fn activate(&mut self, control: Control, window: &mut Window, cx: &mut Context<Self>) {
        match control {
            Control::Offer => {
                self.status = None;
                let params =
                    HashMap::from([("capability".to_string(), Value::String("write".into()))]);
                self.dispatch_device_op("pair_offer", params, cx, |this, result, cx| match result
                    .and_then(invite_of)
                {
                    Ok(invite) => this.invite = Some(invite),
                    Err(e) => this.fail(e, cx),
                });
            }
            Control::CopyInvite => {
                let invite = self
                    .invite
                    .clone()
                    .expect("Copy invite is painted only while an invite is shown");
                match clipboard::copy_secret(invite, cx) {
                    Ok(()) => toast(
                        LocalToastKind::Info,
                        "Invite copied to the clipboard".into(),
                        cx,
                    ),
                    Err(reason) => self.fail(reason, cx),
                }
            }
            Control::Cancel => {
                self.status = None;
                self.dispatch_device_op("pair_cancel", HashMap::new(), cx, |this, result, cx| {
                    match result {
                        Ok(_) => {
                            this.invite = None;
                            this.status = Some(WITHDRAWN.into());
                        }
                        Err(e) => this.fail(e, cx),
                    }
                });
            }
            Control::Field => {}
            Control::Paste => {
                let text = match clipboard::paste(cx) {
                    Ok(text) => text,
                    Err(reason) => return self.fail(reason, cx),
                };
                // The field is one line; gpui refuses to shape a line break.
                let text = text.trim().lines().collect::<Vec<_>>().join(" ");
                self.field
                    .update(cx, |field, cx| field.set_value(text, window, cx));
                self.ask(cx);
            }
            Control::Join => self.ask(cx),
            Control::ConfirmAdopt => {
                let invite = self
                    .asked
                    .take()
                    .expect("Confirm adopt is painted only after an ask");
                self.status = None;
                self.joins += 1;
                let join = self.session.join_device(invite);
                self.await_device_op("pair_with_owner", join, cx, |this, result, cx| {
                    this.joins -= 1;
                    this.look_for_ready_copy(cx);
                    match result {
                        Ok(JoinEnd::Ready) if this.ready => {
                            toast(LocalToastKind::Info, READY.into(), cx)
                        }
                        // A cancel was faster, or the disk cannot say.
                        Ok(JoinEnd::Ready) => {}
                        Ok(JoinEnd::Cancelled) => {
                            toast(LocalToastKind::Info, JOIN_CANCELLED.into(), cx)
                        }
                        Ok(JoinEnd::Stopped) => {
                            this.fail("Holon stopped before the join ended.".into(), cx)
                        }
                        Ok(JoinEnd::Failed(why)) | Err(why) => this.fail(why, cx),
                    }
                });
            }
            Control::Dismiss => {
                self.asked = None;
                self.status = None;
            }
            // `ready` stays set: only the next start ends the wait.
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            Control::Restart => cx.restart(),
            #[cfg(any(target_os = "android", target_os = "ios"))]
            Control::Restart => crate::running_session::save_and_end_process(),
            Control::CancelJoin => {
                self.status = None;
                self.dispatch_device_op(
                    "pair_cancel_join",
                    HashMap::new(),
                    cx,
                    |this, result, cx| {
                        this.look_for_ready_copy(cx);
                        if let Err(e) = result {
                            this.fail(e, cx);
                        }
                    },
                );
            }
        }
        // These controls vanish once they ran. Focus left on an unpainted
        // handle reaches no key binding, so Tab would stop working.
        if matches!(
            control,
            Control::Cancel | Control::ConfirmAdopt | Control::Dismiss | Control::CancelJoin
        ) {
            window.focus(&self.section_focus, cx);
        }
        cx.notify();
    }

    /// The join's Pre: a non-blank invite, then a confirm step.
    fn ask(&mut self, cx: &mut Context<Self>) {
        let invite = self.field.read(cx).value().trim().to_string();
        if invite.is_empty() {
            self.asked = None;
            self.status = Some(NO_INVITE.into());
        } else {
            self.asked = Some(invite);
            self.status = None;
        }
    }

    fn fail(&mut self, error: String, cx: &mut Context<Self>) {
        self.status = Some(error.clone());
        toast(LocalToastKind::CommandFailed, error, cx);
    }

    /// Run the `device` op `op` with `params` as the user's gesture and hand
    /// its response, or its error with the cause chain, to `done`.
    fn dispatch_device_op(
        &self,
        op: &'static str,
        params: HashMap<String, Value>,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, Result<Option<Value>, String>, &mut Context<Self>) + 'static,
    ) {
        let run = self
            .session
            .execute_operation(&EntityName::new("device"), op, params);
        let response = async move { run.await.map(|outcome| outcome.response) };
        self.await_device_op(op, response, cx, done);
    }

    /// Hand the result of `run`, or its error with the cause chain, to `done`.
    fn await_device_op<R: Send + 'static>(
        &self,
        op: &'static str,
        run: impl Future<Output = anyhow::Result<R>> + Send + 'static,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, Result<R, String>, &mut Context<Self>) + 'static,
    ) {
        let (tx, rx) = futures::channel::oneshot::channel::<Result<R, String>>();
        let owed = self
            .watermark
            .register_check(format!("device.{op} result"), || true);
        self.rt_handle.spawn(async move {
            // The receiver is gone only when the window closed; nobody is
            // left to show the result to.
            let _ = tx.send(run.await.map_err(|e| format!("{e:#}")));
        });
        cx.spawn(async move |this, cx| {
            let _owed = owed;
            let result = rx
                .await
                .unwrap_or_else(|_| Err(format!("device.{op} task dropped before responding")));
            let applied = this.update(cx, |this, cx| {
                done(this, result, cx);
                cx.notify();
            });
            if let Err(e) = applied {
                tracing::warn!("device.{op} finished after the Devices section was dropped: {e}");
            }
        })
        .detach();
    }
}

fn id_of(control: Control) -> &'static str {
    match control {
        Control::Offer => PAIRING_OFFER,
        Control::CopyInvite => PAIRING_COPY_INVITE,
        Control::Cancel => PAIRING_CANCEL,
        Control::Field => PAIRING_INVITE_FIELD,
        Control::Paste => PAIRING_PASTE,
        Control::Join => PAIRING_JOIN,
        Control::ConfirmAdopt => PAIRING_CONFIRM_ADOPT,
        Control::Dismiss => PAIRING_DISMISS,
        Control::Restart => PAIRING_RESTART,
        Control::CancelJoin => PAIRING_CANCEL_JOIN,
    }
}

fn invite_of(response: Option<Value>) -> Result<String, String> {
    let raw = response
        .as_ref()
        .and_then(|v| v.as_string())
        .ok_or_else(|| format!("device.pair_offer returned no response: {response:?}"))?;
    let json: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| format!("device.pair_offer response is not JSON: {e}"))?;
    json["invite"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| "device.pair_offer response holds no `invite`".to_string())
}

fn toast(kind: LocalToastKind, detail: String, cx: &mut App) {
    DegradedToastSink::push(
        DegradedToast {
            kind: ToastKind::Local(kind),
            subject: "device".into(),
            detail: detail.into(),
            condition: None,
            refusals: None,
            question: None,
        },
        cx,
    );
}

/// The field, whose own copy and cut would put the invite on the clipboard as a
/// text that the system may show.
fn invite_field(field: &TextField) -> Div {
    fn copy(field: &Entity<InputState>, cx: &mut App) -> bool {
        cx.stop_propagation();
        let selected = field.read(cx).selected_value().to_string();
        if selected.is_empty() {
            return false;
        }
        let copied = clipboard::copy_secret(selected, cx);
        let done = copied.is_ok();
        if let Err(reason) = copied {
            clipboard::say(Err(reason), cx);
        }
        done
    }
    let (copied, cut) = (field.state().clone(), field.state().clone());
    field
        .element()
        .capture_action(move |_: &Copy, _, cx| {
            copy(&copied, cx);
        })
        .capture_action(move |_: &Cut, window, cx| {
            if copy(&cut, cx) {
                cut.update(cx, |field, cx| field.replace("", window, cx));
            }
        })
}

/// The section, for the Settings modal.
pub fn render_devices_section(
    state: &Entity<PairingUiState>,
    bounds: &BoundsRegistry,
    border: Hsla,
    danger: Hsla,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let s = state.read(cx);
    let button = |control: Control, label: &'static str, window: &Window, cx: &App| {
        let handle = s.handle(control, cx);
        let focused = handle.is_focused(window);
        let state = state.clone();
        TransparentTracker::new(
            id_of(control).to_string(),
            "pairing_button",
            bounds.clone(),
            div()
                .id(id_of(control))
                .track_focus(&handle)
                .px_3()
                .py_1()
                .rounded(px(6.0))
                .border_1()
                .border_color(border)
                .when(focused, |d| d.border_2())
                .cursor_pointer()
                .child(label)
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    // gpui would focus the pressed control afterwards; a
                    // control that vanishes when it runs must not keep focus.
                    window.prevent_default();
                    state.update(cx, |s, cx| s.activate(control, window, cx));
                })
                .into_any_element(),
        )
        .with_displayed_text(label)
        .with_focused(focused)
        .into_any_element()
    };

    let mut offer_side = div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .child("Pair a new device"),
        )
        .child(button(Control::Offer, "Pair a new device", window, cx));
    if let Some(invite) = &s.invite {
        offer_side = offer_side
            .child(
                TransparentTracker::new(
                    PAIRING_INVITE.to_string(),
                    "pairing_invite",
                    bounds.clone(),
                    div()
                        .text_size(px(11.0))
                        .whitespace_normal()
                        .child(invite.clone())
                        .into_any_element(),
                )
                .with_displayed_text(invite.clone())
                .into_any_element(),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap_2()
                    .child(button(Control::CopyInvite, "Copy invite", window, cx))
                    .child(button(Control::Cancel, "Cancel", window, cx)),
            );
    }

    let field_value = s.field.read(cx).value().to_string();
    let field_focused = s.handle(Control::Field, cx).contains_focused(window, cx);
    let mut join_side = div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .child("Join another device's store"),
        )
        .child(
            TransparentTracker::new(
                PAIRING_INVITE_FIELD.to_string(),
                "pairing_invite_field",
                bounds.clone(),
                invite_field(&s.field).into_any_element(),
            )
            .with_displayed_text(field_value)
            .with_focused(field_focused)
            .into_any_element(),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap_2()
                .child(button(Control::Paste, "Paste", window, cx))
                .child(button(Control::Join, "Join", window, cx)),
        );
    if s.asked.is_some() {
        join_side = join_side.child(div().child(CONFIRM_TEXT)).child(
            div()
                .flex()
                .flex_row()
                .gap_2()
                .child(button(Control::ConfirmAdopt, "Confirm adopt", window, cx))
                .child(button(Control::Dismiss, "Dismiss", window, cx)),
        );
    }

    let mut section = div()
        .flex()
        .flex_col()
        .gap_3()
        .pt(px(12.0))
        .mt(px(12.0))
        .border_t_1()
        .border_color(border)
        .on_key_down({
            let state = state.clone();
            move |event: &KeyDownEvent, window, cx| {
                if !matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    return;
                }
                let focused = state
                    .read(cx)
                    .visible()
                    .into_iter()
                    .filter(|c| *c != Control::Field)
                    .find(|c| state.read(cx).handle(*c, cx).is_focused(window));
                if let Some(control) = focused {
                    state.update(cx, |s, cx| s.activate(control, window, cx));
                    cx.stop_propagation();
                }
            }
        })
        .child(offer_side)
        .child(join_side);
    let line = |id: &str, kind: &'static str, text: &'static str| {
        TransparentTracker::new(
            id.to_string(),
            kind,
            bounds.clone(),
            div()
                .text_size(px(12.0))
                .whitespace_normal()
                .child(text)
                .into_any_element(),
        )
        .with_displayed_text(text)
        .into_any_element()
    };
    if s.joins > 0 {
        section = section.child(line(PAIRING_COPYING, "pairing_copying", COPYING));
    }
    if s.ready {
        section = section.child(line(PAIRING_READY, "pairing_ready", READY));
    }
    if s.ready || s.joins > 0 {
        section = section.child(
            div()
                .flex()
                .flex_row()
                .gap_2()
                .when(s.ready, |d| {
                    d.child(button(Control::Restart, RESTART_LABEL, window, cx))
                })
                .child(button(Control::CancelJoin, "Cancel the join", window, cx)),
        );
    }
    if let Some(status) = &s.status {
        section = section.child(
            TransparentTracker::new(
                PAIRING_STATUS.to_string(),
                "pairing_status",
                bounds.clone(),
                div()
                    .text_size(px(12.0))
                    .text_color(danger)
                    .whitespace_normal()
                    .child(status.clone())
                    .into_any_element(),
            )
            .with_displayed_text(status.clone())
            .into_any_element(),
        );
    }
    TransparentTracker::new(
        DEVICES_SECTION.to_string(),
        "devices_section",
        bounds.clone(),
        section
            .focus_trap("devices-section-trap", &s.section_focus)
            .into_any_element(),
    )
    .with_focused(s.section_focus.is_focused(window))
    .into_any_element()
}
