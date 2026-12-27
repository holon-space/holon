use super::prelude::*;
use crate::render_context::AvailableSpace;
use crate::render_context::LayoutHint;
use crate::view_model::DrawerMode;

pub const DEFAULT_DRAWER_WIDTH: f32 = 260.0;

/// Flow width a CLOSED shrink drawer still reserves — the toggle strip GPUI
/// keeps rendered so a collapsed sidebar stays reachable. Shared so the
/// layout_hint every frontend allocates from and GPUI's own collapsed column
/// state the same number.
pub const DRAWER_TOGGLE_WIDTH: f32 = 12.0;

// A collapsible drawer wrapping a single child.
//
// ```text
// drawer(col("id"), live_block())
// drawer("sidebar-id", live_block("sidebar-id"), #{mode: "overlay"})
// ```
//
// Positional args:
// - `0`: block id (usually `col("id")` resolved against the current row, or a
//   literal string for hard-coded layout) — identifies which block's
//   collapse/expand state this drawer controls.
// - `1`: the child render expression.
//
// Named args:
// - `mode`: `"shrink"` (default) or `"overlay"`. Shrink drawers push siblings
//   aside when open; overlay drawers float above siblings without affecting
//   their size.
// - `width`: drawer width in logical pixels (default `DEFAULT_DRAWER_WIDTH`).
//   Overlay drawers use this as their panel width but claim 0px in flow layout.
holon_macros::widget_builder! {
    raw fn drawer(ba: BA<'_>) -> ViewModel {
        // The id names a block whose collapse state is stored, so it is
        // classified here rather than at the view-store read: a `drawer()` with
        // no positional argument takes the surrounding row's `id` column, which
        // the vault's own SQL chose.
        let block_id = match ba.args.get_positional_string(0) {
            Some(raw) => holon_api::row_id_of_str(&raw),
            None => holon_api::row_id_of(ba.ctx.row()),
        };
        let block_id = match block_id {
            holon_api::RowId::Unusable(refusal) => return ViewModel::refused_row(&refusal),
            holon_api::RowId::Entity(uri) => Some(uri),
            holon_api::RowId::Absent => None,
        };

        let mode = ba
            .args
            .get_string("mode")
            .map(DrawerMode::from_str)
            .unwrap_or_default();

        let width = ba
            .args
            .get_f64("width")
            .map(|v| v as f32)
            .unwrap_or(DEFAULT_DRAWER_WIDTH);

        // Give the child its own space budget equal to the drawer width so
        // that if_space() / pick_active_variant() inside the drawer evaluate
        // against the drawer's actual allocation, not the parent's width.
        let child_ctx = match ba.ctx.available_space() {
            Some(parent) => ba.ctx.with_available_space(AvailableSpace {
                width_px: width,
                width_physical_px: width * parent.scale_factor,
                ..parent
            }),
            None => ba.ctx.clone(),
        };

        let child = match ba.args.positional_exprs.get(1) {
            Some(expr) => (ba.interpret)(expr, &child_ctx),
            None => ViewModel::empty(),
        };

        // The SAME view-store read GPUI performs at render time. Stamping it
        // here is what lets a snapshot-driven frontend (dioxus-web) collapse a
        // closed drawer at all — GPUI keeps reading live and ignores the stamp.
        let open_key = block_id
            .as_ref()
            .map(holon_api::EntityUri::as_str)
            .unwrap_or_default();
        let open = ba.services.drawer_open(open_key, mode);

        let layout_hint = match mode {
            // Overlay drawers float above siblings — zero flow footprint.
            DrawerMode::Overlay => LayoutHint::Fixed { px: 0.0 },
            // A closed shrink drawer reserves only its toggle strip — the same
            // collapsed geometry GPUI's `columns` computes for itself.
            DrawerMode::Shrink if !open => LayoutHint::Fixed {
                px: DRAWER_TOGGLE_WIDTH,
            },
            DrawerMode::Shrink => LayoutHint::Fixed { px: width },
        };

        ViewModel::drawer(block_id, mode, open, width, child).with_layout_hint(layout_hint)
    }
}
