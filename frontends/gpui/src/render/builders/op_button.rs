use std::collections::HashMap;
use std::sync::Arc;

use gpui::Focusable;
use gpui_component::tooltip::Tooltip;
use holon_api::Value;
use holon_frontend::answer::Answering;
use holon_frontend::command_provider::OfferPresentation;
use holon_frontend::command_provider::present_offer;
use holon_frontend::param_collection::CollectStep;
use holon_frontend::param_collection::ParamChoice;
use holon_frontend::param_collection::ParamCollector;
use holon_frontend::reactive::BuilderServices;
use holon_transition_contract::Offer;

use super::prelude::*;
use crate::entity_view_registry::CacheKey;
use crate::geometry::TransparentTracker;
use crate::text_field::TextField;
use crate::text_field::TextFieldKind;

/// Transient, per-button param-collection state. `None` = closed; `Some` = the
/// popup is open on the collector's current step. Held in the ephemeral entity
/// cache, so it survives a `window.refresh()` re-render but is wiped on a
/// structural rebuild (the row going away).
struct OpParamPopup {
    collector: Option<ParamCollector>,
    /// Created and focused when the popup opens so the wrapper receives key
    /// events — Escape closes it. `None` while closed.
    focus: Option<gpui::FocusHandle>,
    /// The text box of a `CollectStep::Enter` step, and its last refusal.
    input: Option<TextField>,
    error: Option<String>,
}

impl OpParamPopup {
    fn close(&mut self, window: &mut gpui::Window, cx: &mut gpui::App) {
        self.collector = None;
        self.focus = None;
        self.drop_input(window, cx);
        self.error = None;
    }

    /// The window's `Root` keeps the field with the focus alive, so a field
    /// that goes must give the focus away: to the popup while it is open.
    fn drop_input(&mut self, window: &mut gpui::Window, cx: &mut gpui::App) {
        let Some(input) = self.input.take() else {
            return;
        };
        if !input.focus_handle(cx).is_focused(window) {
            return;
        }
        match &self.focus {
            Some(popup) => window.focus(popup, cx),
            None => window.blur(cx),
        }
    }
}

/// The widest a button's label may make the button. Wide enough that every
/// single-word op name ("Open", "Configure…") stays on one line, so the wrap it
/// forces on a multi-word name ("Switch integration") lands on the space and
/// never inside a word.
const OP_LABEL_MAX_W: f32 = 64.0;

/// Element-id prefix of the glyph an op button paints above its label —
/// `{OP_BUTTON_ICON}-{op}-{target}`. What a windowed rung reads to tell a real
/// icon from the emergency short label.
pub const OP_BUTTON_ICON: &str = "op-icon";

/// Render a tappable op affordance: icon above an accessible label.
///
/// Tap resolves the operation and either dispatches it (all params satisfied by
/// the row context) or opens a param-collection popup anchored at the button
/// (params still missing — e.g. `integration.set_field` needs `field` and
/// `value`). The popup collects choice params (`Bool`, `Enum`) by pointer; a
/// param kind with no pointer affordance surfaces a visible error rather than
/// a silent no-op. A text kind gets a text box parsed at the boundary.
///
/// An optional `offer` prop (an [`Offer`] as JSON) gates the button: refused,
/// it is greyed, names the reason in its text and tooltip, and never
/// dispatches. Without the prop the button is live.
// ALLOW(fallback): names the default-branch label, not error swallowing
/// The short label under the icon is what a sighted user reads when the op has
/// no glyph; GPUI has no accessibility surface yet (see V2 in the mobile-bar
/// plan — `Android TalkBack` / `iOS VoiceOver` need upstream GPUI work).
pub fn render(node: &holon_frontend::ReactiveViewModel, ctx: &GpuiRenderContext) -> AnyElement {
    let op_name = node.prop_str("op_name").unwrap_or_default();
    let target_id = node.prop_str("target_id").unwrap_or_default();
    let display_name = node.prop_str("display_name").unwrap_or_default();
    let icon_char = op_icon_char(&op_name);
    let icon_label = if icon_char.is_empty() {
        fallback_short_label(&display_name)
    } else {
        icon_char.to_string()
    };

    let services = ctx.services.clone();
    let op_name_owned = op_name.clone();
    let target_id_owned = target_id.clone();
    let element_id = format!("op-button-{op_name}-{target_id}");

    let icon_size = ctx.style().icon_size;
    let box_padding = ctx.style().icon_box_padding;

    // Transient popup state for this button, keyed on the op + target so two
    // rows (or two ops on one row) never share a collection in progress.
    let popup = ctx.local.get_or_create_typed(
        CacheKey::Ephemeral(format!("op-param-popup:{op_name}:{target_id}")),
        || {
            ctx.with_gpui(|_window, cx| {
                cx.new(|_cx| OpParamPopup {
                    collector: None,
                    focus: None,
                    input: None,
                    error: None,
                })
            })
        },
    );
    let open_step: Option<CollectStep> =
        ctx.with_gpui(|_window, cx| popup.read(cx).collector.as_ref().map(|c| c.current()));

    let tracked_id = element_id.clone();
    let tracked_label = display_name.clone();
    let popup_click = popup.clone();
    // ALLOW(fallback): names the emergency short label, not error swallowing
    // The glyph is tracked separately from the button. The button's tracked
    // text is its LABEL, which is the same string whether the icon above it is
    // a glyph or the two-letter fallback — so nothing a window could read
    // distinguished the two, and a whole column rendering `CO` over
    // `Configure…` passed every rung there was.
    let icon_tracked = crate::geometry::TransparentTracker::new(
        format!("{OP_BUTTON_ICON}-{op_name}-{target_id}"),
        "op_button_icon",
        ctx.bounds_registry.clone(),
        div()
            .text_size(px(icon_size))
            .line_height(px(icon_size))
            .text_color(tc(ctx, |t| t.foreground))
            .child(icon_label.clone())
            .into_any_element(),
    )
    .with_displayed_text(icon_label);
    let presentation = node.prop_str("offer").map(|json| {
        let offer: Offer = serde_json::from_str(&json)
            .unwrap_or_else(|e| panic!("op_button `offer` prop is not an Offer ({e}): {json}"));
        present_offer(Some(&offer))
    });
    let base = div()
        .id(hashed_id(&element_id))
        .flex_shrink_0()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(2.0))
        .px(px(box_padding))
        .py(px(4.0))
        .cursor_pointer()
        .child(icon_tracked)
        .child(
            // Capped, not truncated: a button sits in a fixed-width column
            // beside its siblings (the Settings integrations table's Setup
            // cell), and an uncapped label makes the button as wide as the
            // words are long — three ops with one long name then out-measure
            // any share of a 640px modal. The label wraps inside the cap
            // instead, which costs height the row already has.
            div()
                .max_w(px(OP_LABEL_MAX_W))
                .text_size(px(10.0))
                .line_height(px(12.0))
                .text_center()
                .text_color(tc(ctx, |t| t.muted_foreground))
                .child(display_name.clone()),
        );
    if let Some(OfferPresentation::Disabled { reason }) = presentation {
        let tip = reason.clone();
        let greyed = base
            .opacity(0.4)
            .cursor_default()
            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx));
        return TransparentTracker::new(
            tracked_id,
            "op_button",
            ctx.bounds_registry.clone(),
            greyed.into_any_element(),
        )
        .with_displayed_text(format!("{tracked_label} — {reason}"))
        .into_any_element();
    }
    let inner = base
        .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
            open_or_dispatch(
                &services,
                &popup_click,
                &op_name_owned,
                &target_id_owned,
                window,
                cx,
            );
        })
        .into_any_element();

    // Registered under `op-button-{op}-{target}` as well as the registry's
    // positional tag: a caller asking "does THIS row offer THAT op" has no
    // other way to name it.
    let trigger =
        TransparentTracker::new(tracked_id, "op_button", ctx.bounds_registry.clone(), inner)
            .with_displayed_text(tracked_label);

    let Some(step) = open_step else {
        return trigger.into_any_element();
    };

    // The menu renders INLINE beneath the button, not as a floating overlay: a
    // row list is tightly packed, and an absolutely-positioned menu lands on the
    // next row, where a deferred layer failed to capture the click and it fell
    // through to that row's button. An in-flow menu is laid out where it paints,
    // so its choices hit-test exactly where they are drawn.
    let menu = build_param_popup(&popup, &op_name, &target_id, step, ctx);

    // Dismissal lives on the WRAPPER (trigger + menu), not the menu alone: an
    // own-trigger click would otherwise close in the capture phase and reopen in
    // the bubble phase. `on_mouse_down_out` closes the popup on any click outside
    // the wrapper — the Settings modal's own dismissal idiom (a capture-phase
    // window-wide listener; no backdrop, no z-order). Opening another row's
    // button is itself such an outside click, so this is the single-open
    // mechanism the code relies on. Escape needs the focus handle (created on
    // open) tracked here so key dispatch, which walks root→focused, reaches it.
    // Neither path dispatches an operation — closing is not a mutation.
    let focus_handle = ctx.with_gpui(|_window, cx| popup.read(cx).focus.clone());
    let escape_popup = popup.clone();
    let outside_popup = popup.clone();
    let mut wrapper = div()
        .id(hashed_id(&format!(
            "op-param-wrapper-{op_name}-{target_id}"
        )))
        .flex()
        .flex_col();
    if let Some(handle) = &focus_handle {
        wrapper = wrapper.track_focus(handle);
    }
    wrapper
        .on_key_down(move |ev, window, cx| {
            if ev.keystroke.key.as_str() == "escape" {
                escape_popup.update(cx, |p, cx| p.close(window, cx));
                window.refresh();
                cx.stop_propagation();
            }
        })
        .on_mouse_down_out(move |_, window, cx| {
            outside_popup.update(cx, |p, cx| p.close(window, cx));
            window.refresh();
        })
        .child(trigger)
        .child(menu)
        .into_any_element()
}

/// Resolve the operation for this click and route it: dispatch directly when
/// the row context already satisfies every param, else open the collection
/// popup. `window.refresh()` re-renders so the just-opened popup paints (the
/// same idiom `expand_toggle` uses for ephemeral state).
fn open_or_dispatch(
    services: &Arc<dyn BuilderServices>,
    popup: &gpui::Entity<OpParamPopup>,
    op_name: &str,
    target_id: &str,
    window: &mut gpui::Window,
    cx: &mut gpui::App,
) {
    let mut probe: HashMap<String, Value> = HashMap::new();
    probe.insert("id".into(), Value::String(target_id.to_string()));
    let Some(profile) = services.resolve_profile(&probe) else {
        tracing::warn!("op_button tap: resolve_profile returned None for target_id={target_id}");
        return;
    };
    let Some(op) = profile.operations.into_iter().find(|o| o.name == op_name) else {
        tracing::warn!(
            "op_button tap: op '{op_name}' not found on profile for target_id={target_id}"
        );
        return;
    };
    // The descriptor's own `bound_params` come first — they are params the op
    // declared already decided (a navigation op's `region`), and every other
    // dispatch path honours them. The row's `id` is layered on top so a bound
    // value can never shadow the target the button was drawn for.
    let mut ctx_params: HashMap<String, Value> = op.bound_params.clone();
    ctx_params.insert("id".into(), Value::String(target_id.to_string()));

    let collector = ParamCollector::for_op(&op, &ctx_params);
    if collector.needs_collection() {
        // Focus the popup on open so Escape reaches it (key dispatch walks
        // root→focused). The wrapper tracks this same handle next render.
        let handle = cx.focus_handle();
        handle.focus(window, cx);
        popup.update(cx, |p, _cx| {
            p.collector = Some(collector);
            p.focus = Some(handle);
        });
        window.refresh();
    } else {
        services.present_op(op, ctx_params);
    }
}

/// The overlay: the current step's choices (or a visible error for a param kind
/// with no pointer affordance), wrapped so the windowed driver and PBTs can
/// find it (`op_param_popup`) and click its items
/// (`op-param-item-{param}-{slug}`).
///
/// This overlay is the only driver of the `ParamCollector` state machine; the
/// editor slash menu (`command_provider` via `EditorView`) still runs its own
/// async EntityId param collection. When those unify, another driver appears,
/// or a flow needs a non-anchored / app-level popup, promote to one
/// frontend-session-level popup surface observed from `present_op` (Option B in
/// ~/.claude/plans/holon-opbtn-param-popup-2026-08-20.md).
fn build_param_popup(
    popup: &gpui::Entity<OpParamPopup>,
    op_name: &str,
    target_id: &str,
    step: CollectStep,
    ctx: &GpuiRenderContext,
) -> TransparentTracker {
    let bg = tc(ctx, |t| t.popover);
    let border = tc(ctx, |t| t.border);
    let fg = tc(ctx, |t| t.foreground);
    let muted = tc(ctx, |t| t.muted_foreground);
    let accent = tc(ctx, |t| t.accent);

    let mut menu = div()
        .mt(px(2.0))
        .min_w(px(120.0))
        .flex()
        .flex_col()
        .gap(px(2.0))
        .p(px(4.0))
        .bg(bg)
        .border_1()
        .border_color(border)
        .rounded(px(6.0))
        .shadow_md();

    match step {
        CollectStep::Collect {
            param_name,
            choices,
        } => {
            menu = menu.child(
                div()
                    .px(px(8.0))
                    .py(px(2.0))
                    .text_size(px(10.0))
                    .text_color(muted)
                    .child(param_name.clone()),
            );
            for choice in choices {
                menu = menu.child(choice_row(popup, &param_name, choice, fg, accent, ctx));
            }
        }
        CollectStep::Enter { param_name, .. } => {
            menu = menu.children(text_entry(popup, &param_name, ctx));
        }
        CollectStep::Unsupported { reason, .. } => {
            // Fail loud, visible: no pointer affordance for this param kind, so
            // say so rather than silently doing nothing.
            menu = menu.child(
                div()
                    .px(px(8.0))
                    .py(px(4.0))
                    .max_w(px(280.0))
                    .text_size(px(12.0))
                    .text_color(tc(ctx, |t| t.danger))
                    .child(reason),
            );
        }
        CollectStep::Ready(_) => {
            // A ready collector dispatches and closes on the final pick, so the
            // popup is never rendered in this state. Reaching here means the
            // open/close bookkeeping drifted.
            menu = menu.child(
                div()
                    .px(px(8.0))
                    .py(px(4.0))
                    .text_size(px(12.0))
                    .text_color(tc(ctx, |t| t.danger))
                    .child("internal error: popup open with all params resolved"),
            );
        }
    }

    TransparentTracker::new(
        format!("op-param-popup-{op_name}-{target_id}"),
        "op_param_popup",
        ctx.bounds_registry.clone(),
        menu.into_any_element(),
    )
    .with_vm_node(None)
}

/// One pickable choice. Clicking resolves the current param and either advances
/// to the next step or, once every param is resolved, dispatches the operation
/// through the SAME path a satisfied click uses (`dispatch_intent` — journal,
/// latency, failure toast) and closes the popup.
fn choice_row(
    popup: &gpui::Entity<OpParamPopup>,
    param_name: &str,
    choice: ParamChoice,
    fg: gpui::Hsla,
    accent: gpui::Hsla,
    ctx: &GpuiRenderContext,
) -> TransparentTracker {
    let item_id = format!("op-param-item-{param_name}-{}", choice.slug);
    let services = ctx.services.clone();
    let popup_click = popup.clone();
    let param_owned = param_name.to_string();
    let value = choice.value.clone();

    let row = div()
        .id(hashed_id(&item_id))
        .px(px(8.0))
        .py(px(4.0))
        .rounded(px(4.0))
        .cursor_pointer()
        .text_size(px(13.0))
        .text_color(fg)
        .hover(|s| s.bg(accent).text_color(super::theme::text_on(accent)))
        .child(choice.label)
        .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
            let intent = popup_click.update(cx, |p, cx| {
                let step = {
                    let collector = p
                        .collector
                        .as_mut()
                        .expect("a choice was clicked while the popup was closed");
                    collector.pick(&param_owned, value.clone());
                    collector.current()
                };
                ready_or_advance(p, step, window, cx)
            });
            if let Some(intent) = intent {
                services.dispatch_intent(intent);
            }
            window.refresh();
        });

    TransparentTracker::new(
        item_id,
        "op_param_item",
        ctx.bounds_registry.clone(),
        row.into_any_element(),
    )
}

/// Closes the popup on a `Ready` step and hands back its intent.
fn ready_or_advance(
    p: &mut OpParamPopup,
    step: CollectStep,
    window: &mut gpui::Window,
    cx: &mut gpui::App,
) -> Option<holon_frontend::operations::OperationIntent> {
    match step {
        CollectStep::Ready(intent) => {
            p.close(window, cx);
            Some(intent)
        }
        CollectStep::Collect { .. }
        | CollectStep::Enter { .. }
        | CollectStep::Unsupported { .. } => {
            p.drop_input(window, cx);
            None
        }
    }
}

/// A text box for a text-kind param plus its OK button
/// (`op-param-submit-{param}`). OK parses the text at the boundary; a refusal
/// stays in the popup as `op-param-error-{param}`.
fn text_entry(
    popup: &gpui::Entity<OpParamPopup>,
    param_name: &str,
    ctx: &GpuiRenderContext,
) -> Vec<AnyElement> {
    let (field, submit_input, error) = ctx.with_gpui(|window, cx| {
        if popup.read(cx).input.is_none() {
            let key = format!("op-param-{param_name}-{}", popup.entity_id());
            let input =
                TextField::new(TextFieldKind::OpParam, key, window, cx, |state, _, _| state);
            popup.update(cx, |p, _cx| p.input = Some(input));
        }
        let p = popup.read(cx);
        let input = p.input.as_ref().expect("the popup holds its text field");
        (input.element(), input.state().clone(), p.error.clone())
    });
    let services = ctx.services.clone();
    let popup_click = popup.clone();
    let param_owned = param_name.to_string();
    let submit_id = format!("op-param-submit-{param_name}");
    let submit = div()
        .id(hashed_id(&submit_id))
        .px(px(8.0))
        .py(px(4.0))
        .cursor_pointer()
        .child("OK")
        .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
            let raw = Value::String(submit_input.read(cx).value().to_string());
            let input_cx = cx
                .try_global::<super::answer_form::AnswerPort>()
                .map(|port| port.0.input.clone())
                .unwrap_or_else(|| Answering::unwired().input);
            let intent = popup_click.update(cx, |p, cx| {
                let collector = p
                    .collector
                    .as_mut()
                    .expect("OK was clicked while the popup was closed");
                match collector.enter(&param_owned, &raw, &*input_cx) {
                    Ok(()) => {
                        let step = collector.current();
                        p.error = None;
                        ready_or_advance(p, step, window, cx)
                    }
                    Err(e) => {
                        p.error = Some(e.to_string());
                        None
                    }
                }
            });
            if let Some(intent) = intent {
                services.dispatch_intent(intent);
            }
            window.refresh();
        });
    let mut out = vec![
        field.px(px(4.0)).into_any_element(),
        TransparentTracker::new(
            submit_id,
            "op_param_submit",
            ctx.bounds_registry.clone(),
            submit.into_any_element(),
        )
        .into_any_element(),
    ];
    if let Some(error) = error {
        out.push(
            TransparentTracker::new(
                format!("op-param-error-{param_name}"),
                "op_param_error",
                ctx.bounds_registry.clone(),
                div()
                    .px(px(8.0))
                    .text_size(px(12.0))
                    .text_color(tc(ctx, |t| t.danger))
                    .child(error.clone())
                    .into_any_element(),
            )
            .with_displayed_text(error)
            .into_any_element(),
        );
    }
    out
}

/// Hardcoded op-name → single-char icon glyph map. The single source of truth
/// for op glyphs — [`op_icon_char`] looks up here and the icon-font coverage
/// test sweeps it, so every op glyph is asserted Android-renderable. Glyphs the
/// embedded DejaVu font can't render (🗑 delete, ⧉ embed) are substituted on
/// Android by `crate::icon` via `crate::ICON_SUBSTITUTES`.
pub(crate) const OP_ICONS: &[(&str, &str)] = &[
    ("cycle_task_state", "\u{27F3}"), // ⟳
    ("delete", "\u{1F5D1}"),          // 🗑
    ("delete_subtree", "\u{1F5D1}"),  // 🗑
    ("dismiss_advice", "\u{2715}"),   // ✕ (dismiss a woven advice suggestion, ADR 0022)
    ("create", "+"),
    ("update", "\u{270E}"),       // ✎
    ("set_field", "\u{270E}"),    // ✎
    ("embed_entity", "\u{29C9}"), // ⧉
    ("embed", "\u{29C9}"),        // ⧉
    ("indent", "\u{21E5}"),       // ⇥
    ("outdent", "\u{21E4}"),      // ⇤
    ("move_up", "\u{2191}"),      // ↑
    ("move_down", "\u{2193}"),    // ↓
    ("go_back", "\u{2190}"),      // ←
    ("go_forward", "\u{2192}"),   // →
    ("go_home", "\u{2302}"),      // ⌂
    // The integration row's two ops. Without them the Setup column was a
    // column of two-letter fragments: the short label is drawn at the icon's
    // size directly above the same words in small grey type.
    ("open_default_view", "\u{2197}"), // ↗ (open the integration's own view)
    ("begin_oauth", "\u{2699}"),       // ⚙ (run the provider's consent flow)
];

/// Op-name → icon glyph, already routed through `crate::icon` so glyphs the
/// embedded coverage font can't render are substituted on Android. Unknowns
/// return empty and the caller falls back to the first two letters of
/// `display_name`.
fn op_icon_char(op_name: &str) -> &'static str {
    OP_ICONS
        .iter()
        .find(|(name, _)| *name == op_name)
        .map(|(_, glyph)| crate::icon(glyph))
        .unwrap_or("")
}

fn fallback_short_label(display_name: &str) -> String {
    display_name
        .chars()
        .filter(|c| c.is_alphanumeric())
        .take(2)
        .collect::<String>()
        .to_uppercase()
}

#[cfg(test)]
mod op_icon_coverage {
    use super::OP_ICONS;

    /// Every op glyph must render on Android — DejaVu-covered directly, or
    /// routed through `crate::ICON_SUBSTITUTES` (🗑, ⧉). Sweeps the table so a
    /// newly-added op glyph cannot silently tofu the way `delete`/`embed` did.
    #[test]
    fn every_op_glyph_renders_on_android() {
        for (op_name, glyph) in OP_ICONS {
            crate::assert_icon_renderable_on_android(glyph, &format!("op_button::{op_name}"));
        }
    }

    /// The other direction: every op a shipped surface OFFERS has a glyph.
    ///
    /// The sweep above only ever visited ops that were already in the table, so
    /// adding an operation opted it into the emergency short label with nothing
    /// going red — which is how a whole Settings column came to paint `CO` and
    /// `OP` at icon size above the same words in small grey type.
    ///
    /// The integration entity is the surface this is asserted for because its
    /// row paints its ops with their labels directly underneath, which is the
    /// arrangement the short label was never designed for.
    #[test]
    fn every_integration_op_the_settings_row_offers_has_a_glyph() {
        let offered: Vec<String> =
            holon_app::integrations_operations::integration_operation_descriptors()
                .into_iter()
                .map(|d| d.name)
                .collect();
        assert!(
            !offered.is_empty(),
            "the integration entity must advertise operations, else this sweep judges nothing"
        );
        for op in &offered {
            assert!(
                OP_ICONS.iter().any(|(name, _)| name == op),
                "the integration row offers {op:?} and `OP_ICONS` has no glyph for it, so the \
                 button paints the first two letters of its label at the glyph's size, directly \
                 above the same label in small grey type. Give it a glyph. Offered: {offered:?}"
            );
        }
    }
}
