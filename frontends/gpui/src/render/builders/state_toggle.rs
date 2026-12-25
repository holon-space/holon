use holon_api::render_eval::state_display;
use holon_api::render_eval::state_icon;
use holon_frontend::ReactiveViewModel;
use holon_frontend::operations::state_toggle_intent;
use holon_frontend::operations::state_toggle_intent_bool;
use holon_frontend::view_model::StateToggleAppearance;
use holon_frontend::view_model::StateToggleBinding;

use super::prelude::*;
use super::switch_track;

pub fn render(node: &ReactiveViewModel, ctx: &GpuiRenderContext) -> AnyElement {
    let field = node
        .prop_str("field")
        .unwrap_or_else(|| "task_state".to_string());
    let states = node.prop_str("states").unwrap_or_default();
    let appearance = node.state_toggle_appearance();
    let mt = if node.prop_bool("first_line").unwrap_or(false) {
        let rem_size = f32::from(ctx.with_gpui(|window, _| window.rem_size()));
        let style = ctx.style();
        let glyph_height = match appearance {
            StateToggleAppearance::Switch => super::switch_track::TRACK_HEIGHT,
            StateToggleAppearance::Task => style.icon_size,
        };
        style.first_line_offset(glyph_height, rem_size)
    } else {
        0.0
    };
    let binding = node.state_toggle_binding();

    let row_id = node.row_id().map(|uri| uri.to_string());
    let (on, current, intent) = match binding {
        StateToggleBinding::Bool => {
            let on = node.state_toggle_bool(&field);
            let intent = state_toggle_intent_bool(
                &field,
                on,
                &node.operations,
                node.entity_name().as_ref(),
                row_id.as_deref(),
            );
            (on, String::new(), intent)
        }
        StateToggleBinding::Words => {
            let current = node.prop_str("current").unwrap_or_default();
            // Non-task block: no task_state, so there is no checkbox to show.
            // Collapse the placeholder to zero width instead of reserving a
            // full icon box — otherwise every ordinary block carries a wide
            // empty gutter before its text (dogfood PHASE 3 bug 8). A bool
            // binding has no such empty: `false` is a state to paint.
            if current.is_empty() {
                return div().flex_shrink_0().into_any_element();
            }
            let intent = state_toggle_intent(
                &field,
                &current,
                &states,
                &node.operations,
                node.entity_name().as_ref(),
                row_id.as_deref(),
            );
            (current == "on", current, intent)
        }
    };

    let intent = match intent {
        Ok(intent) => intent,
        Err(e) => {
            return div()
                .child(error_banner(&format!("state_toggle: {e}"), ctx))
                .into_any_element();
        }
    };

    let (_label, semantic) = state_display(&current);
    let color = super::theme::theme_token_color(ctx, semantic);
    let icon = state_icon(&current);

    let Some(intent) = intent else {
        // Disclose the degraded (display-only) control, and name WHICH of the
        // two causes it is. A row the write tier refuses is offered no
        // tier-judged operation BY DESIGN (D46, applied in
        // `RenderContext::with_operations`) and the tier discloses the file
        // itself, so warning there reported a wiring defect that does not
        // exist. An unwired row is the defect, and still warns.
        match node.row_id() {
            Some(row)
                if !holon_frontend::reactive::BuilderServices::write_tier_admits(
                    &*ctx.services,
                    &row,
                ) =>
            {
                tracing::debug!(
                    block_id = %row,
                    "state_toggle: the write tier refuses this row, so no set_field is offered \
                     for field '{field}' — rendering display-only"
                )
            }
            row => tracing::warn!(
                block_id = row.as_ref().map(|r| r.as_str()).unwrap_or("<none>"),
                "state_toggle: no set_field op wiring or row id for field '{field}' — rendering \
                 display-only"
            ),
        }
        // A switch degrades to a switch — falling back to the task glyph here
        // would make an unwired integration row unreadable as well as inert.
        return match appearance {
            StateToggleAppearance::Switch => div()
                .flex_shrink_0()
                .mt(px(mt))
                .w(px(super::switch_track::TRACK_WIDTH))
                .h(px(super::switch_track::TRACK_HEIGHT))
                .opacity(0.4)
                .child(switch_track(ctx, on))
                .into_any_element(),
            StateToggleAppearance::Task => track_task_box(
                node,
                ctx,
                div()
                    .flex_shrink_0()
                    .mt(px(mt))
                    .w(px(ctx.style().icon_size + ctx.style().icon_box_padding))
                    .h(px(ctx.style().icon_size))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(ctx.style().icon_size))
                    .line_height(px(ctx.style().icon_size))
                    .text_color(color)
                    .child(icon),
            ),
        };
    };

    let el_id = format!("state-toggle-{}", row_id.as_deref().unwrap_or("unknown"));
    let services = ctx.services.clone();
    let click = move |_: &gpui::MouseDownEvent, _: &mut gpui::Window, _: &mut gpui::App| {
        services.dispatch_intent(intent.clone());
    };

    match appearance {
        StateToggleAppearance::Switch => div()
            .flex_shrink_0()
            .mt(px(mt))
            .w(px(super::switch_track::TRACK_WIDTH))
            .h(px(super::switch_track::TRACK_HEIGHT))
            .child(
                div()
                    .id(hashed_id(&el_id))
                    .cursor_pointer()
                    .child(switch_track(ctx, on))
                    .on_mouse_down(gpui::MouseButton::Left, click),
            )
            .into_any_element(),
        // The outer div is sized exactly like icon::render (20×16) so the task
        // checkbox lines up with the orgmode bullet's box.
        StateToggleAppearance::Task => track_task_box(
            node,
            ctx,
            div()
                .flex_shrink_0()
                .mt(px(mt))
                .w(px(ctx.style().icon_size + ctx.style().icon_box_padding))
                .h(px(ctx.style().icon_size))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .id(hashed_id(&el_id))
                        .cursor_pointer()
                        .text_size(px(ctx.style().icon_size))
                        .line_height(px(ctx.style().icon_size))
                        .text_color(color)
                        .child(icon)
                        .on_mouse_down(gpui::MouseButton::Left, click),
                ),
        ),
    }
}

/// The task circle's own box, registered under the row's id so its middle can
/// be compared with the first text line; the row cannot report a child margin.
fn track_task_box(node: &ReactiveViewModel, ctx: &GpuiRenderContext, el: Div) -> AnyElement {
    match node.row_id() {
        Some(row) => crate::geometry::tracked(
            holon_frontend::block_task_toggle_id_for(row.as_str()),
            el.into_any_element(),
            &ctx.bounds_registry,
            "block_task_toggle",
            // No entity id: entity lookups (clicks) must keep finding the row.
            None,
            true,
            None,
        )
        .into_any_element(),
        None => el.into_any_element(),
    }
}

#[cfg(test)]
mod tests {
    use holon_api::theme_token::ThemeToken;

    use super::*;

    /// The colour the vocabulary names for a state is the colour this builder
    /// paints. It holds by construction now that the vocabulary yields a
    /// [`ThemeToken`]; what this pins is that the declared mapping is the one a
    /// reader expects, including for the two states that were drawn as plain
    /// body text: `CANCELLED` and any keyword outside the built-in list.
    ///
    /// Regression: bugfunnel
    /// `2026-09-17-task-state-toggle-paints-body-foreground-for-unknown-keyword`.
    #[test]
    fn the_declared_colour_is_the_painted_colour() {
        for (state, expected) in [
            ("", ThemeToken::Muted),
            ("TODO", ThemeToken::Muted),
            ("DOING", ThemeToken::Warning),
            ("DONE", ThemeToken::Success),
            ("CANCELLED", ThemeToken::Error),
            ("LATER", ThemeToken::Muted),
            ("NOW", ThemeToken::Warning),
            // A foreign vault's own keyword. No arm names it, and it must still
            // be a colour rather than a fall-through.
            ("WAITING", ThemeToken::Primary),
            ("BLOCKED", ThemeToken::Primary),
        ] {
            let (_, token) = state_display(state);
            assert_eq!(
                token, expected,
                "state {state:?} must be drawn in {expected:?}"
            );
        }
    }
}
