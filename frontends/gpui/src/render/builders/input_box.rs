use std::sync::Arc;

use futures::StreamExt;
use futures_signals::signal::Mutable;
use futures_signals::signal::SignalExt;
use gpui::ScrollHandle;
use gpui::Subscription;
use gpui::Task;
use gpui::Window;
use gpui_component::Sizable;
use gpui_component::button::Button;
use gpui_component::input::Enter;
use gpui_component::input::InputEvent;
use holon_api::Value;
use holon_api::effect_id::ComposeId;
use holon_api::render_types::OperationWiring;
use holon_core::Delivery;
use holon_frontend::ReactiveViewModel;
use holon_frontend::operations::OperationIntent;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive_view_model::Outbox;
use holon_frontend::reactive_view_model::Refusal;
use holon_frontend::reactive_view_model::SendAnswer;
use holon_frontend::reactive_view_model::SendStrip;
use holon_frontend::reactive_view_model::SendStripKind;
use holon_frontend::reactive_view_model::Unconfirmed;

use super::prelude::*;
use crate::text_field::TextField;
use crate::text_field::TextFieldKind;

/// The compose box. The `InputState` is the platform text surface; the node's
/// `draft` follows it, and seeds it whenever this view is (re)created. Submit
/// moves the text from the box into the node's `Outbox` and dispatches the
/// node's single `OperationWiring` with the text bound to `modified_param`. The
/// answer goes to the `Outbox`, which outlives this view.
pub struct InputBoxView {
    input: TextField,
    /// So many layouts of the input are still to be followed by a scroll to its
    /// caret, see `NEW_TEXT_LAYOUTS`.
    caret_unseen: u8,
    strips_scroll: ScrollHandle,
    bounds: crate::geometry::BoundsRegistry,
    draft: Mutable<String>,
    outbox: Mutable<Outbox>,
    wiring: OperationWiring,
    services: Arc<dyn BuilderServices>,
    submit_label: String,
    multiline: bool,
    _subscriptions: [Subscription; 2],
    _outbox_task: Task<()>,
}

/// The input scrolls to the line of its caret first, and only once that line is
/// laid out to the row of the caret in it.
const NEW_TEXT_LAYOUTS: u8 = 2;

impl InputBoxView {
    // Renders from many independently-owned pieces of view state; grouping them
    // is a view refactor, not a lint fix.
    #[allow(clippy::too_many_arguments)]
    fn new(
        bounds: crate::geometry::BoundsRegistry,
        placeholder: String,
        submit_label: String,
        multiline: bool,
        draft: Mutable<String>,
        outbox: Mutable<Outbox>,
        wiring: OperationWiring,
        services: Arc<dyn BuilderServices>,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        let seed = draft.get_cloned();
        let key = format!("compose-{}", cx.entity_id());
        let input = TextField::new(TextFieldKind::Compose, key, window, cx, |state, _, _| {
            state
                // Auto-grow (a multi-line mode) even for a single-line compose
                // box: the box grows with the message, and the single-line
                // shaper cannot represent a wrapped draft at all.
                .auto_grow(1, 8)
                .placeholder(placeholder)
                .default_value(&seed)
        });

        // Not `InputEvent::Change`: a composition (dead key, input method)
        // notifies without that event, and its text is in the box too.
        let follow = cx.observe(input.state(), |this, input, cx| {
            let text = input.read(cx).value().to_string();
            if *this.draft.lock_ref() != text {
                this.draft.set(text);
                this.caret_unseen = NEW_TEXT_LAYOUTS;
                cx.notify();
            }
        });
        // Reached only in `multiline` mode — the plain-Enter gesture is
        // captured before `InputState` sees it (see `render`). There, Enter has
        // already opened a new paragraph and only the secondary chord sends.
        let press_enter = cx.subscribe_in(input.state(), window, |this, _, event, window, cx| {
            if let InputEvent::PressEnter { secondary: true } = event {
                this.submit(window, cx);
            }
        });

        // The first item is the state the node already has, so a refusal that
        // came while there was no view is looked at here too.
        let mut changes = holon_frontend::render_epoch::hand_off(
            services.ui_watermark(),
            "compose outbox",
            outbox.signal_ref(|_| ()).to_stream(),
        );
        let outbox_task = cx.spawn_in(window, async move |this, cx| {
            while changes.next().await.is_some() {
                let shown = this.update_in(cx, |this, window, cx| {
                    // `lock_mut` is a change by itself and wakes this loop.
                    if this.outbox.lock_ref().has_new_refusal() {
                        let boxed = this.input.read(cx).value();
                        let returned = this.outbox.lock_mut().return_to_box(&boxed);
                        if let Some(text) = returned {
                            this.set_text(&text, window, cx);
                        }
                    }
                    cx.notify();
                });
                if shown.is_err() {
                    break;
                }
            }
        });

        Self {
            input,
            caret_unseen: NEW_TEXT_LAYOUTS,
            strips_scroll: ScrollHandle::new(),
            bounds,
            draft,
            outbox,
            wiring,
            services,
            submit_label,
            multiline,
            _subscriptions: [follow, press_enter],
            _outbox_task: outbox_task,
        }
    }

    /// Replace the whole text of the box, the caret at its end. Unlike
    /// `InputState::set_value` this is an entry in the undo history, so an undo
    /// never applies older edits to a text they were not made on.
    fn set_text(&self, text: &str, window: &mut Window, cx: &mut gpui::Context<Self>) {
        self.input.update(cx, |input, cx| {
            let all = 0..input.value().encode_utf16().count();
            input.replace_text_in_range_silent(Some(all), text, window, cx);
        });
    }

    /// Fire the wired operation with the text of the box as `modified_param`.
    /// Inert on an empty box (nothing to send) and while a message is on its
    /// way.
    fn submit(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        let boxed = self.input.read(cx).value();
        let Some(message) = self.outbox.lock_mut().send(&boxed) else {
            return;
        };
        self.strips_scroll.scroll_to_bottom();
        self.set_text("", window, cx);

        let mut params = self.wiring.descriptor.bound_params.clone();
        params.insert(
            self.wiring.modified_param.clone(),
            Value::String(message.text),
        );
        // Without the id the connector's intent key is a function of the text
        // alone, and a second "yes" is refused as a duplicate of the first.
        params.insert(
            ComposeId::PARAM.to_string(),
            Value::String(message.id.as_str().to_string()),
        );
        let intent = OperationIntent::new(
            self.wiring.descriptor.entity_name.clone(),
            self.wiring.descriptor.name.clone(),
            params,
        );

        // Await the op's result rather than fire-and-forget: what becomes of
        // the message IS the result. The tokio hop mirrors `EditorView`'s
        // awaitable dispatches — the op future needs the session's runtime, not
        // gpui's foreground executor.
        let services = self.services.clone();
        let outbox = self.outbox.clone();
        let rt = services.runtime_handle();
        let window_handle = window.window_handle();
        let run = services.dispatch_intent_awaitable(intent);
        let owed = services
            .ui_watermark()
            .map(|w| w.register_check("compose send result", || true));
        cx.spawn(async move |_, cx| {
            let _owed = owed;
            let (tx, rx) = tokio::sync::oneshot::channel::<Result<Delivery, String>>();
            rt.spawn(async move {
                let outcome = run.await.map_err(|e| format!("{e:#}"));
                let _ = tx.send(outcome);
            });
            let detail = match rx.await {
                Ok(Ok(Delivery::Proven)) => {
                    outbox.lock_mut().answer(SendAnswer::Proven);
                    return;
                }
                // Disclosed by the strip, not by a toast: a toast fades, and
                // an unproven send stays unproven until the message shows up in
                // the transcript.
                Ok(Ok(Delivery::Unproven { detail })) => {
                    outbox
                        .lock_mut()
                        .answer(SendAnswer::Unconfirmed(Unconfirmed {
                            at: local_clock_time(),
                            detail,
                        }));
                    return;
                }
                Ok(Err(e)) => e,
                Err(e) => format!("compose dispatch did not report a result: {e}"),
            };
            outbox.lock_mut().answer(SendAnswer::Refused(Refusal {
                reason: detail.clone(),
            }));
            let _ = cx.update_window(window_handle, |_, _window, cx| {
                crate::share_ui::DegradedToastSink::push(
                    crate::share_ui::DegradedToast {
                        kind: crate::share_ui::ToastKind::Local(
                            crate::share_ui::LocalToastKind::CommandFailed,
                        ),
                        subject: "input_box".into(),
                        detail: detail.into(),
                        condition: None,
                        refusals: None,
                        question: None,
                    },
                    cx,
                );
            });
        })
        .detach();
    }
}

impl InputBoxView {
    fn put_back(&self, id: &ComposeId, window: &mut Window, cx: &mut gpui::Context<Self>) {
        let boxed = self.input.read(cx).value();
        let text = self.outbox.lock_mut().put_back(id, &boxed);
        if let Some(text) = text {
            self.set_text(&text, window, cx);
        }
        self.keep_typing(window, cx);
    }

    fn dismiss(&self, id: &ComposeId, window: &mut Window, cx: &mut gpui::Context<Self>) {
        self.outbox.lock_mut().dismiss(id);
        self.keep_typing(window, cx);
    }

    /// The click on a strip took the focus; without this the next letters go
    /// nowhere.
    fn keep_typing(&self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    /// `child`, its place recorded under `tag` for the tests that look at it.
    fn tracked(&self, tag: &'static str, id: &str, child: impl IntoElement) -> AnyElement {
        crate::geometry::TransparentTracker::new(
            format!("{tag}#{id}"),
            tag,
            self.bounds.clone(),
            child.into_any_element(),
        )
        .into_any_element()
    }

    /// One button of a strip, recorded under `tag` for the tests that click it.
    fn strip_button(
        &self,
        tag: &'static str,
        label: &'static str,
        id: &ComposeId,
        act: fn(&Self, &ComposeId, &mut Window, &mut gpui::Context<Self>),
        cx: &mut gpui::Context<Self>,
    ) -> AnyElement {
        let el_id = format!("{tag}#{}", id.as_str());
        let id = id.clone();
        let button = Button::new(gpui::SharedString::from(el_id.clone()))
            .xsmall()
            .label(label)
            .on_click(cx.listener(move |this, _, window, cx| act(this, &id, window, cx)))
            .into_any_element();
        crate::geometry::TransparentTracker::new(el_id, tag, self.bounds.clone(), button)
            .with_displayed_text(label)
            .into_any_element()
    }

    /// One strip, styled so it cannot be mistaken for a chat bubble: it is the
    /// compose box's own status line, not a message in the transcript. It never
    /// sends by itself — the transport is `retry_safe:false`, so a second
    /// dispatch is a second message in a live session.
    fn status_strip(
        &self,
        strip: SendStrip,
        window: &Window,
        cx: &mut gpui::Context<Self>,
    ) -> AnyElement {
        let mut small = window.text_style();
        small.font_size = gpui::rems(0.75).into();
        // As the text element does it; `line_height_in_pixels` rounds.
        let line = small
            .line_height
            .to_pixels(small.font_size, window.rem_size());
        let six_lines = window.pixel_snap(line) * 6.0;
        let (hue, saturation, alpha) = match strip.kind {
            SendStripKind::Sending => (0.0, 0.0, 0.5),
            SendStripKind::Unconfirmed => (0.11, 0.9, 0.9),
            SendStripKind::Refused | SendStripKind::Returned => (0.0, 0.75, 0.9),
        };
        let tint_alpha = if strip.kind == SendStripKind::Sending {
            0.08
        } else {
            0.12
        };
        let put_back = (strip.kind == SendStripKind::Refused)
            .then(|| self.strip_button("send_put_back", "Put back", &strip.id, Self::put_back, cx));
        let dismiss = matches!(
            strip.kind,
            SendStripKind::Refused | SendStripKind::Unconfirmed
        )
        .then(|| self.strip_button("send_dismiss", "Dismiss", &strip.id, Self::dismiss, cx));
        let painted = format!("{}\n{}", strip.headline, strip.detail);
        let el = div()
            .w_full()
            .flex_none()
            .max_h(strips_height(window))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .px(px(8.0))
            .py(px(4.0))
            .border_l(px(3.0))
            .border_color(gpui::hsla(hue, saturation, 0.5, alpha))
            .bg(gpui::hsla(hue, saturation, 0.5, tint_alpha))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(div().flex_1().text_xs().child(strip.headline))
                    .children(put_back)
                    .children(dismiss),
            )
            .child(
                div()
                    .id(gpui::SharedString::from(format!(
                        "send_text#{}",
                        strip.id.as_str()
                    )))
                    .min_h_0()
                    .max_h(six_lines)
                    .overflow_y_scroll()
                    .child(self.tracked(
                        "send_text",
                        strip.id.as_str(),
                        div().text_xs().child(strip.detail),
                    )),
            )
            .into_any_element();
        let tag = strip.kind.widget_type();
        crate::geometry::TransparentTracker::new(
            format!("{tag}#{}", strip.id.as_str()),
            tag,
            self.bounds.clone(),
            el,
        )
        .with_displayed_text(painted)
        .into_any_element()
    }
}

impl gpui::Render for InputBoxView {
    fn render(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        if let Some(left) = self.caret_unseen.checked_sub(1) {
            self.caret_unseen = left;
            let input = self.input.clone();
            window.defer(cx, move |_, cx| {
                input.update(cx, |input, cx| {
                    // Setting the caret would end a selection, also the one of
                    // an input method inside its composition.
                    if input.selected_value().is_empty() {
                        input.set_cursor_offset(input.cursor(), cx);
                    }
                });
            });
        }
        let strips = self.outbox.lock_ref().strips();
        let strips: Vec<_> = strips
            .into_iter()
            .map(|strip| self.status_strip(strip, window, cx))
            .collect();
        let view = cx.entity_id().to_string();
        let text = self.tracked("input_box_text", &view, self.input.element());
        let submit = Button::new("input-box-submit")
            .label(self.submit_label.clone())
            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx)));
        let submit = self.tracked("input_box_submit", &view, submit);
        let mut root = div().w_full().flex().flex_row().items_end().gap(px(6.0));
        // Capture phase: an ancestor of the `InputState` element, so a
        // single-line compose box consumes Enter as SEND before the input can
        // insert a newline into the draft.
        if !self.multiline {
            root = root.capture_action(cx.listener(|this, _: &Enter, window, cx| {
                this.submit(window, cx);
                cx.stop_propagation();
            }));
        }
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .children((!strips.is_empty()).then(|| {
                div()
                    .id("input-box-strips")
                    .w_full()
                    .max_h(strips_height(window))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .overflow_y_scroll()
                    .track_scroll(&self.strips_scroll)
                    .children(strips)
            }))
            .child(root.child(div().flex_1().child(text)).child(submit))
    }
}

/// The strips take at most this much, so that the box below them stays in the
/// window.
fn strips_height(window: &Window) -> gpui::Pixels {
    window.viewport_size().height / 3.0
}

/// Wall-clock time of day, for the "sent, not acknowledged" strip. A strip
/// that outlives the send must say HOW stale it is.
fn local_clock_time() -> String {
    chrono::Local::now().format("%H:%M").to_string()
}

/// A node's view-cache identity: the address of the draft buffer it owns.
///
/// The draft is minted once per `input_box` node and carried across structural
/// rebuilds by `ReactiveViewModel::with_update`, so it is stable exactly when
/// the node is. The cached view holds a clone of the same `Mutable`, so while
/// an entry lives its address cannot be reused by another node — two boxes can
/// never collide.
fn draft_identity(draft: &Mutable<String>) -> usize {
    &*draft.lock_ref() as *const String as usize
}

pub fn render(node: &ReactiveViewModel, ctx: &GpuiRenderContext) -> AnyElement {
    let draft = node
        .draft
        .clone()
        .expect("input_box node carries a draft buffer");
    let outbox = node
        .outbox
        .clone()
        .expect("input_box node carries its outbox");
    let wiring = node
        .operations
        .first()
        .cloned()
        .expect("input_box node carries its submit wiring");
    let placeholder = node.prop_str("placeholder").unwrap_or_default();
    let submit_label = node
        .prop_str("submit_label")
        .unwrap_or_else(|| "Send".to_string());
    let multiline = node.prop_bool("multiline").unwrap_or(false);

    // Ephemeral, keyed on the node's OWN draft buffer. A compose box carries no
    // row id, so a (row, operation) key collapses every sibling wired to the
    // same op onto one view — and one view is one buffer, so box A would show
    // box B's text.
    let key = crate::entity_view_registry::CacheKey::Ephemeral(format!(
        "input-box-{:x}",
        draft_identity(&draft)
    ));
    let services = ctx.services.clone();
    let ctx_bounds = ctx.bounds_registry.clone();
    let any = ctx.local.get_or_create(key, || {
        ctx.with_gpui(|window, cx| {
            cx.new(|cx| {
                InputBoxView::new(
                    ctx_bounds,
                    placeholder,
                    submit_label,
                    multiline,
                    draft,
                    outbox,
                    wiring,
                    services,
                    window,
                    cx,
                )
            })
            .into_any()
        })
    });
    let entity: gpui::Entity<InputBoxView> = any.downcast().expect("input_box cache type mismatch");
    div().w_full().child(entity).into_any_element()
}
