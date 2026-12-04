//! Keyboard navigation over the regions a text frontend paints: the
//! per-frame registry of selectable rows, independent of how a backend
//! measures them. Each backend picks its own `bounds` type (terminal cells,
//! window pixels).

use crate::ReactiveViewModel;
use crate::operations::OperationIntent;

/// A single keyboard-navigable region discovered while walking the reactive
/// view model: an explicit `selectable(action: ...)` widget, or any
/// block-resolving slot (main-panel blocks, sidebar items resolved through
/// `live_block`). The keyboard handler reads it to move the focus marker
/// (↑ / ↓) and to dispatch the bound action on Enter when `intent` is `Some`.
///
/// `kind` lets the focus logic distinguish "first sidebar entry" from
/// "first main-panel block" so focus can jump to a new doc's first block
/// after the user activates a sidebar selectable.
///
/// `region` identifies which top-level `columns(...)` slot the entry lives
/// under (sidebar = 0, main panel = 1, drawer = 2 in the default layout) so
/// ↑/↓ stay in the active region and Tab hops between regions.
#[derive(Debug, Clone)]
pub struct SelectableRegion<B> {
    /// Entity ID this region targets. Used as a stable key to keep focus
    /// pinned on the same row across re-renders, even when the registry's
    /// index order shifts.
    pub entity_id: String,
    /// Click intent baked at shadow-build time — same value GPUI dispatches
    /// on mouse-down. `None` for block regions that have no bound action.
    pub intent: Option<OperationIntent>,
    pub kind: SelectableKind,
    /// Top-level columns slot index — set by the OUTERMOST `columns` only.
    /// Defaults to 0 if the tree never goes through a columns layout.
    pub region: usize,
    /// Editable text target inside this region's subtree (the first
    /// `editable_text` found while walking the row). `None` means there's
    /// nothing to edit (e.g. a sidebar `selectable` whose action is a
    /// navigation_focus, not a text field).
    pub editable: Option<EditableTarget>,
    /// Where the backend painted this region, in the backend's own unit.
    pub bounds: B,
    /// Widget kind at the registration site — `"selectable"` for explicit
    /// `selectable(action: ...)` widgets, `"live_block"` for tree/outline rows
    /// auto-registered by the collection walk. Mirrors GPUI's
    /// `ElementInfo::widget_type` so PBT histograms read the same way for all
    /// frontends.
    pub widget_type: String,
    /// Live text the region puts on screen, when it has any. Pulled from the
    /// in-edit `EditableTarget` when present, else from the node's `content`
    /// prop.
    pub displayed_text: Option<String>,
}

/// Captures the `editable_text` props needed to enter edit mode for a Block:
/// which block to write back to, which field, and the current value to seed
/// the buffer with. Resolved at register time so the input handler doesn't
/// have to walk the tree on every Enter.
#[derive(Debug, Clone)]
pub struct EditableTarget {
    pub block_id: String,
    pub field: String,
    pub current_content: String,
}

/// Walk a row's view-model subtree looking for the first `editable_text`
/// widget. `row_block_id` is the block ID from the parent row — used as
/// the source-of-id when the leaf `editable_text`'s own data doesn't
/// carry an `id` (column-bound widgets only see the column value, not
/// the full row).
pub fn find_editable_target(
    node: &ReactiveViewModel,
    row_block_id: Option<&str>,
) -> Option<EditableTarget> {
    if node.widget_name().as_deref() == Some("editable_text") {
        let from_row = node.row_id().map(|uri| uri.to_string());
        let from_entity = node.entity_id();
        let block_id = from_row
            .clone()
            .or_else(|| from_entity.as_ref().map(|u| u.to_string()))
            .or_else(|| row_block_id.map(|s| s.to_string()))?;
        tracing::trace!(
            "[find_editable_target] row_id={from_row:?} entity_id={from_entity:?} \
             row_id_arg={row_block_id:?} → {block_id}"
        );
        let field = node
            .prop_str("field")
            .unwrap_or_else(|| "content".to_string());
        let current_content = node.prop_str("content").unwrap_or_default();
        return Some(EditableTarget {
            block_id,
            field,
            current_content,
        });
    }
    if let Some(view) = node.collection.as_ref() {
        for item in view.items.lock_ref().iter() {
            if let Some(t) = find_editable_target(item.as_ref(), row_block_id) {
                return Some(t);
            }
        }
    }
    for child in &node.children {
        if let Some(t) = find_editable_target(child.as_ref(), row_block_id) {
            return Some(t);
        }
    }
    if let Some(slot) = node.slot.as_ref() {
        let inner = slot.content.lock_ref().clone();
        if let Some(t) = find_editable_target(inner.as_ref(), row_block_id) {
            return Some(t);
        }
    }
    tracing::trace!(
        "[find_editable_target] not found under '{}' (children={} collection={} slot={})",
        node.widget_name().unwrap_or_default(),
        node.children.len(),
        node.collection
            .as_ref()
            .map_or(0, |c| c.items.lock_ref().len()),
        node.slot.is_some(),
    );
    None
}

/// Differentiates explicit user-clickable selectables from block-row
/// regions auto-registered by the collection walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectableKind {
    /// `selectable(action: ...)` widget — has a click intent.
    Selectable,
    /// `live_block` slot — a navigable doc-block row; no click intent today.
    Block,
}

/// Registry of selectable regions discovered during a render pass.
#[derive(Debug, Default, Clone)]
pub struct RenderRegistry<B> {
    pub selectables: Vec<SelectableRegion<B>>,
}

/// Collapse duplicate registry entries that point at the same entity within
/// the same region. The default left sidebar is a `tree` whose `item_template`
/// is a `selectable(...)`: the collection walk registers each row as a
/// `Block` AND the selectable registers it again as a `Selectable`. That
/// double entry (a) makes cursor navigation take two key presses to move one
/// row, and (b) leaves a sidebar `Block` with the same id as a main-panel
/// `Block`, so a region switch's pin matches the sidebar copy first and focus
/// snaps back. We keep the actionable `Selectable` (it carries the click
/// intent) and drop the redundant `Block`, then collapse any remaining exact
/// `(entity_id, region)` repeats.
pub fn dedup_registry<B>(registry: &mut RenderRegistry<B>) {
    use std::collections::HashSet;

    let has_selectable: HashSet<(String, usize)> = registry
        .selectables
        .iter()
        .filter(|s| s.kind == SelectableKind::Selectable)
        .map(|s| (s.entity_id.clone(), s.region))
        .collect();

    let mut kept: HashSet<(String, usize)> = HashSet::new();
    registry.selectables.retain(|s| {
        let key = (s.entity_id.clone(), s.region);
        // A `Block` superseded by a `Selectable` for the same id+region is the
        // redundant collection registration — drop it.
        if s.kind == SelectableKind::Block && has_selectable.contains(&key) {
            return false;
        }
        // Keep the first entry for each id+region; drop later exact repeats.
        kept.insert(key)
    });
}
