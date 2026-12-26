//! Builds a `ReactiveViewModel` tree into blit widgets through the [`Gfx`]
//! adapter, so the terminal and the desktop window share one renderer.
//!
//! Counterpart of `frontends/gpui/src/render/builders/mod.rs`. The shadow
//! interpreter (in `holon-frontend`) has already turned the `RenderExpr` into
//! a `ReactiveViewModel`; this module walks that tree, reading the reactive
//! `expr`, `props`, `data` mutables and the `collection` `MutableVec` snapshot.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;

use blit::Constraints;
use blit::Scalar;
use blit::Size;
use blit::Ui;
use blit::state;
use blit_widget::layout::Align;
use blit_widget::layout::Sizing;
use blit_widget::layout::flex;
use blit_widget::scroll::ScrollList;
use blit_widget::scroll::ScrollListState;
use futures_signals::signal::Signal;
use futures_signals::signal::SignalExt;
use holon_api::EntityUri;
use holon_api::RenderExpr;
use holon_api::widget_spec::DataRow;
use holon_frontend::ReactiveViewModel;
pub use holon_frontend::keyboard_nav::EditableTarget;
pub use holon_frontend::keyboard_nav::SelectableKind;
pub use holon_frontend::keyboard_nav::dedup_registry;
use holon_frontend::keyboard_nav::find_editable_target;
use holon_frontend::reactive::ReactiveEngine;

use crate::gfx::ACCENT;
use crate::gfx::BADGE;
use crate::gfx::CellRect;
use crate::gfx::DONE;
use crate::gfx::ERROR;
use crate::gfx::FG;
use crate::gfx::Gfx;
use crate::gfx::MARKER;
use crate::gfx::MARKER_BG;
use crate::gfx::MUTED;
use crate::gfx::Style;
use crate::gfx::TextInputState;

mod frame_memo;

use frame_memo::FrameMemo;

pub type SelectableRegion = holon_frontend::keyboard_nav::SelectableRegion<CellRect>;
pub type RenderRegistry = holon_frontend::keyboard_nav::RenderRegistry<CellRect>;

/// Retained state of the renderer that outlives one frame: scroll positions,
/// the edit buffer widget's state and the painted area of every registered
/// region. Owned by whoever drives the frames (terminal shell, desktop
/// window, PBT harness).
pub struct Surface<C: Gfx> {
    scroll: HashMap<usize, ScrollState<C>>,
    pub text_input: TextInputState<C>,
    /// Painted area of each registry entry, indexed like
    /// `RenderRegistry::selectables` before `dedup_registry`.
    pub painted: Rc<RefCell<Vec<Option<CellRect>>>>,
    live_blocks: FrameMemo<EntityUri, LiveBlockKey, Arc<ReactiveViewModel>>,
    ui_epoch: Option<UiEpoch>,
}

/// What a live block's interpretation reads: the engine's UI state (as an
/// epoch), the render expression and the rows. The cached `ReactiveViewModel`
/// follows row edits and deletes through its own signals, but not rows that
/// arrive while the block loads.
struct LiveBlockKey {
    ui_epoch: u64,
    expr: RenderExpr,
    rows: Vec<Arc<DataRow>>,
}

impl PartialEq for LiveBlockKey {
    fn eq(&self, other: &Self) -> bool {
        self.ui_epoch == other.ui_epoch
            && self.expr == other.expr
            && self.rows.len() == other.rows.len()
            && self
                .rows
                .iter()
                .zip(&other.rows)
                .all(|(a, b)| Arc::ptr_eq(a, b))
    }
}

/// Counts changes of the UI state every interpretation reads: the viewport
/// generation and the focused block, the inputs `watch_snapshot_stream`
/// re-interprets on.
struct UiEpoch {
    viewport: Pin<Box<dyn Signal<Item = u64>>>,
    focus: Pin<Box<dyn Signal<Item = Option<EntityUri>>>>,
    epoch: u64,
}

impl UiEpoch {
    fn new(engine: &ReactiveEngine) -> Self {
        let ui = engine.ui_state();
        Self {
            viewport: Box::pin(ui.generation_signal()),
            focus: Box::pin(ui.focused_block_mutable().signal_cloned()),
            epoch: 0,
        }
    }

    fn advance(&mut self) -> u64 {
        let mut cx = Context::from_waker(Waker::noop());
        while let Poll::Ready(Some(_)) = self.viewport.poll_change_unpin(&mut cx) {
            self.epoch += 1;
        }
        while let Poll::Ready(Some(_)) = self.focus.poll_change_unpin(&mut cx) {
            self.epoch += 1;
        }
        self.epoch
    }
}

struct ScrollState<C: Gfx> {
    list: ScrollListState<C::Scalar>,
    built: Range<usize>,
    focused: Option<usize>,
}

impl<C: Gfx> Default for Surface<C> {
    fn default() -> Self {
        Self {
            scroll: HashMap::new(),
            text_input: TextInputState::<C>::new(),
            painted: Rc::default(),
            live_blocks: FrameMemo::default(),
            ui_epoch: None,
        }
    }
}

impl<C: Gfx> Surface<C> {
    /// Copies the painted areas into the registry entries the last build
    /// registered.
    pub fn apply_geometry(&self, registry: &mut RenderRegistry) {
        let painted = self.painted.borrow();
        for (region, area) in registry.selectables.iter_mut().zip(painted.iter()) {
            region.bounds = area.unwrap_or_default();
        }
    }

    /// How many live block interpretations the frames on this surface ran.
    pub fn live_block_interprets(&self) -> u64 {
        self.live_blocks.computed()
    }

    /// Makes the next frame interpret every live block again.
    pub fn forget_live_blocks(&mut self) {
        self.live_blocks.forget();
    }

    /// The view model of the live block `uri`, interpreted again only when
    /// its expression, its rows or the UI state changed since the last frame.
    fn live_block(&mut self, engine: &ReactiveEngine, uri: &EntityUri) -> Arc<ReactiveViewModel> {
        let ui_epoch = self
            .ui_epoch
            .as_ref()
            .expect("RenderCtx::new advances the UI epoch before any live block")
            .epoch;
        // `ensure_watching` starts the watcher on first sight; the key is read
        // before `snapshot_reactive`, so a change in between costs one more
        // interpretation, never a stale one.
        let (expr, rows) = engine.ensure_watching(uri).snapshot();
        let key = LiveBlockKey {
            ui_epoch,
            expr,
            rows,
        };
        self.live_blocks
            .get(uri, key, || Arc::new(engine.snapshot_reactive(uri)))
    }
}

/// Per-build context bundling the engine handle, the registry the walk
/// populates, the keyboard focus and the retained [`Surface`].
pub struct RenderCtx<'a, C: Gfx> {
    pub engine: &'a Arc<ReactiveEngine>,
    pub registry: &'a mut RenderRegistry,
    /// The keyboard-focused row as `(entity_id, kind)`; the `►` marker is
    /// matched against it, not against registry indices, so it survives
    /// `dedup_registry`.
    pub focus_pin: Option<(String, SelectableKind)>,
    /// Region index assigned by the outermost `columns`; nested columns keep
    /// their parent's region.
    pub region: Option<usize>,
    pub edit: Option<EditView>,
    /// Depth through `live_block`; capped by [`MAX_LIVE_BLOCK_DEPTH`] so a
    /// block that resolves to itself paints a placeholder instead of
    /// recursing forever.
    pub live_block_depth: usize,
    surface: &'a mut Surface<C>,
    scroll_lists: usize,
    /// A collection inside a scroll list row lays out as a plain column: a
    /// virtual list needs a bounded extent, which a row does not give.
    in_scroll: bool,
}

/// Max recursion through `render_live_block`. Real layouts go 3-4 levels
/// deep; 8 leaves room for unusual nesting without permitting loops.
pub const MAX_LIVE_BLOCK_DEPTH: usize = 8;

/// The in-progress edit buffer as the renderer draws it. Input handling lives
/// in `app_main`.
#[derive(Debug, Clone)]
pub struct EditView {
    pub block_id: String,
    pub field: String,
    pub buffer: String,
    /// Byte offset into `buffer`.
    pub cursor: usize,
}

impl<'a, C: Gfx> RenderCtx<'a, C> {
    pub fn new(
        engine: &'a Arc<ReactiveEngine>,
        registry: &'a mut RenderRegistry,
        focus_pin: Option<(String, SelectableKind)>,
        surface: &'a mut Surface<C>,
    ) -> Self {
        surface.painted.borrow_mut().clear();
        surface.live_blocks.begin_frame();
        surface
            .ui_epoch
            .get_or_insert_with(|| UiEpoch::new(engine))
            .advance();
        Self {
            engine,
            registry,
            focus_pin,
            region: None,
            edit: None,
            live_block_depth: 0,
            surface,
            scroll_lists: 0,
            in_scroll: false,
        }
    }

    pub fn with_edit(mut self, edit: Option<EditView>) -> Self {
        self.edit = edit;
        self
    }

    fn current_region(&self) -> usize {
        self.region.unwrap_or(0)
    }

    fn is_focused(&self, entity_id: &str, kind: SelectableKind) -> bool {
        self.focus_pin
            .as_ref()
            .is_some_and(|(id, k)| *k == kind && id == entity_id)
    }

    fn push_region(&mut self, region: SelectableRegion) -> usize {
        let idx = self.registry.selectables.len();
        self.registry.selectables.push(region);
        self.surface.painted.borrow_mut().push(None);
        idx
    }

    /// Records the painted area of `ui`'s node as the geometry of registry
    /// entry `idx`.
    fn track<S: state::Local>(&self, ui: &mut Ui<'_, C, S>, idx: usize) {
        let painted = self.surface.painted.clone();
        ui.paint(move |_, area| painted.borrow_mut()[idx] = Some(C::cells(area)));
    }
}

/// Pixel-to-cell ratio for `LayoutHint::Fixed { px }` widths authored for
/// GPUI: roughly one monospace glyph at 14px.
const PX_PER_CELL: f32 = 10.0;

/// Any non-zero gap rounds up to at least one cell so a `gap: 4` in the DSL
/// still separates columns.
fn gap_px_to_cells(gap_px: f32) -> usize {
    if gap_px <= 0.0 {
        0
    } else {
        ((gap_px / PX_PER_CELL).ceil() as usize).max(1)
    }
}

/// Names of widgets the TUI knows how to render; advertised through
/// `render_supported_widgets()` for profile-variant filtering. Any other name
/// draws a visible `[<name> missing]` placeholder above its children.
pub const TUI_SUPPORTED_WIDGETS: &[&str] = &[
    "text",
    "row",
    "column",
    "columns",
    "list",
    "section",
    "tree",
    "table",
    "outline",
    "query_result",
    "table_row",
    "board",
    "board_lane",
    "checkbox",
    "badge",
    "row_notice",
    "icon",
    "spacer",
    "block_ref",
    "block",
    "live_block",
    "live_query",
    "render_block",
    "render_entity",
    "focusable",
    "selectable",
    "editable_text",
    "pref_field",
    "error",
    "loading",
    "state_toggle",
    "bullet",
    "drop_zone",
    "empty",
    "draggable",
    "pie_menu",
];

const TEXT: Style = Style::new(FG);
const HEADER: Style = Style::new(ACCENT).bold();
const FOCUS_MARKER: Style = Style::new(MARKER).bold().on(MARKER_BG);
const PLACEHOLDER: Style = Style::new(MUTED);

fn items_of(node: &ReactiveViewModel) -> Vec<Arc<ReactiveViewModel>> {
    node.collection
        .as_ref()
        .map(|view| view.items.lock_ref().iter().cloned().collect())
        .unwrap_or_default()
}

fn slot_of(node: &ReactiveViewModel) -> Option<Arc<ReactiveViewModel>> {
    node.slot
        .as_ref()
        .map(|slot| slot.content.lock_ref().clone())
}

fn text<C: Gfx>(mut ui: Ui<'_, C>, content: &str, style: Style) {
    C::text(&mut ui, content, style);
}

pub(crate) fn render_badge<C: Gfx>(ui: Ui<'_, C>, node: &ReactiveViewModel) {
    let Some(words) = node.badge_words() else {
        return;
    };
    let mut col = ui.layout(flex::column());
    for line in words.split('\n') {
        text(
            col.child().item(flex::item()),
            &format!(" [{line}] "),
            Style::new(BADGE).bold(),
        );
    }
}

/// Builds `node` into `ui`. `engine` resolves `live_block` / `render_entity`
/// slots through `snapshot_reactive`, which also starts their watchers.
pub fn render_view_model<C: Gfx>(
    ui: Ui<'_, C>,
    node: &ReactiveViewModel,
    ctx: &mut RenderCtx<'_, C>,
) {
    let notice = node
        .collection
        .as_ref()
        .and_then(|view| view.notice.get_cloned());
    let Some(notice) = notice else {
        return render_widget(ui, node, ctx);
    };
    let mut col = ui.layout(flex::column().align(Align::Stretch));
    col.child()
        .item(flex::item())
        .build(|ui: Ui<'_, C>| render_widget(ui, &notice, ctx));
    col.child()
        // A share of the width, so that lines wider than the screen do not widen
        // the notice too.
        .item(flex::item().grow().width(Sizing::percent(1.0)))
        .build(|ui: Ui<'_, C>| render_widget(ui, node, ctx));
}

fn render_widget<C: Gfx>(ui: Ui<'_, C>, node: &ReactiveViewModel, ctx: &mut RenderCtx<'_, C>) {
    let name = node.widget_name().unwrap_or_default();
    match name.as_str() {
        "text" | "rendered_text" => render_text(ui, node),
        "editable_text" => render_editable_text(ui, node, ctx),
        "checkbox" => {
            let checked = node.prop_bool("checked").unwrap_or(false);
            let (glyph, color) = if checked {
                ("[✓] ", DONE)
            } else {
                ("[ ] ", MUTED)
            };
            text(ui, glyph, Style::new(color));
        }
        "badge" => render_badge(ui, node),
        "icon" => {
            let symbol = node.prop_str("symbol").unwrap_or_else(|| "●".to_string());
            text(ui, &format!("{symbol} "), TEXT);
        }
        "spacer" => text(ui, " ", TEXT),
        "row" => render_row(ui, node, ctx),
        "column" => render_column(ui, node, ctx),
        "columns" => render_columns(ui, node, ctx),
        "list" | "section" | "tree" | "table" | "outline" | "query_result" | "board" => {
            render_collection_vertical(ui, node, ctx, name.as_str())
        }
        "table_row" => render_table_row(ui, node),
        "board_lane" => {
            let title = node.prop_str("title").unwrap_or_default();
            let mut col = ui.layout(flex::column());
            text(
                col.child().item(flex::item()),
                &format!("▌ {title}"),
                HEADER,
            );
            for child in &node.children {
                col.child()
                    .item(flex::item())
                    .build(|ui: Ui<'_, C>| indented(ui, 1, |ui| render_view_model(ui, child, ctx)));
            }
        }
        "error" => {
            let message = node.prop_str("message").unwrap_or_default();
            text(
                ui,
                &format!("⚠ {message}"),
                Style::new(ERROR).bold().wrapped(),
            );
        }
        "pref_field" => {
            let label = node.prop_str("label").unwrap_or_default();
            let current = node.prop_str("current").unwrap_or_default();
            text(ui, &format!("{label}: {current}"), TEXT);
        }
        "loading" => text(ui, "Loading…", PLACEHOLDER),
        "state_toggle" => {
            let label = node.prop_str("label").unwrap_or_default();
            if !label.is_empty() {
                text(ui, &label, Style::new(MARKER).bold());
            }
        }
        "bullet" => text(ui, "•", PLACEHOLDER),
        "drop_zone" | "empty" => {}
        "live_block" | "render_entity" | "block_ref" | "block" | "render_block" => {
            render_live_block(ui, node, ctx)
        }
        "selectable" => render_selectable(ui, node, ctx),
        "" | "live_query" | "focusable" | "draggable" | "pie_menu" => {
            render_passthrough(ui, node, ctx)
        }
        missing => {
            let mut col = ui.layout(flex::column());
            text(
                col.child().item(flex::item()),
                &format!("[{missing} missing]"),
                Style::new(ERROR),
            );
            col.child()
                .item(flex::item())
                .build(|ui: Ui<'_, C>| render_passthrough(ui, node, ctx));
        }
    }
}

/// Shifts the content `levels` × 2 cells right.
fn indented<C: Gfx>(ui: Ui<'_, C>, levels: usize, content: impl FnOnce(Ui<'_, C>)) {
    let mut row = ui.layout(flex::row());
    if levels > 0 {
        row.child()
            .item(flex::item().width(C::cols(levels * 2)))
            .build(|_: Ui<'_, C>| {});
    }
    row.child().item(flex::item().grow()).build(content);
}

fn render_text<C: Gfx>(ui: Ui<'_, C>, node: &ReactiveViewModel) {
    let content = node.prop_str("content").unwrap_or_default();
    let style = if node.prop_bool("bold").unwrap_or(false) {
        TEXT.bold()
    } else {
        TEXT
    };
    // An empty text still takes its row, as authored.
    text(ui, if content.is_empty() { " " } else { &content }, style);
}

fn render_table_row<C: Gfx>(ui: Ui<'_, C>, node: &ReactiveViewModel) {
    let data = node.entity();
    let mut keys: Vec<&String> = data.keys().collect();
    keys.sort();
    let line = keys
        .iter()
        .map(|k| {
            data.get(*k)
                .map(|v| v.to_display_string())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join("  ");
    text(ui, if line.is_empty() { " " } else { &line }, TEXT);
}

fn render_live_block<C: Gfx>(ui: Ui<'_, C>, node: &ReactiveViewModel, ctx: &mut RenderCtx<'_, C>) {
    let Some(block_id) = node.prop_str("block_id") else {
        return render_passthrough(ui, node, ctx);
    };
    match resolve_live_block(&block_id, ctx) {
        LiveBlock::Placeholder(message) => text(ui, &message, PLACEHOLDER),
        LiveBlock::Inner(inner) => {
            ctx.live_block_depth += 1;
            render_view_model(ui, &inner, ctx);
            ctx.live_block_depth -= 1;
        }
    }
}

enum LiveBlock {
    Placeholder(String),
    Inner(Arc<ReactiveViewModel>),
}

fn resolve_live_block<C: Gfx>(block_id: &str, ctx: &mut RenderCtx<'_, C>) -> LiveBlock {
    if ctx.live_block_depth >= MAX_LIVE_BLOCK_DEPTH {
        tracing::warn!(
            "live_block recursion exceeded depth {MAX_LIVE_BLOCK_DEPTH} at {block_id} — likely cycle"
        );
        return LiveBlock::Placeholder("Recursive block".to_string());
    }
    // Same disposition as the gpui builder: a prop that names no entity is
    // painted where the block would have been, never a panic.
    let Some(uri) = holon_api::row_id_of_str(block_id).entity() else {
        return LiveBlock::Placeholder(format!(
            "live_block: block_id {block_id:?} names no entity"
        ));
    };
    let inner = ctx.surface.live_block(ctx.engine, &uri);
    let inner_name = inner.widget_name().unwrap_or_default();
    if inner_name == "empty" || inner_name == "loading" {
        return LiveBlock::Placeholder("Loading…".to_string());
    }
    LiveBlock::Inner(inner)
}

/// Registers a `selectable` that carries a click intent; `None` without one
/// (a `selectable(...)` without `action:` is a plain wrapper).
fn register_selectable<C: Gfx>(
    node: &ReactiveViewModel,
    ctx: &mut RenderCtx<'_, C>,
) -> Option<usize> {
    let intent = node.click_intent()?;
    let entity_id = node
        .row_id()
        .map(|uri| uri.to_string())
        .or_else(|| node.entity_id().map(|u| u.to_string()))
        .unwrap_or_default();
    let region = ctx.current_region();
    Some(ctx.push_region(SelectableRegion {
        entity_id,
        intent: Some(intent),
        kind: SelectableKind::Selectable,
        region,
        editable: None,
        bounds: CellRect::default(),
        widget_type: "selectable".into(),
        displayed_text: node.prop_str("content"),
    }))
}

/// Registers a tree/table/outline row as a `Block` region; `None` when the
/// row names no entity.
fn register_block<C: Gfx>(item: &ReactiveViewModel, ctx: &mut RenderCtx<'_, C>) -> Option<usize> {
    let row_id = holon_frontend::focus_path::resolve_entity_id(item)
        .or_else(|| descendant_entity_id(item))?;
    let editable = find_editable_target(item, Some(row_id.as_str()));
    let displayed_text = editable
        .as_ref()
        .map(|e| e.current_content.clone())
        .or_else(|| item.prop_str("content"));
    let region = ctx.current_region();
    Some(ctx.push_region(SelectableRegion {
        entity_id: row_id.to_string(),
        intent: None,
        kind: SelectableKind::Block,
        region,
        editable,
        bounds: CellRect::default(),
        widget_type: "render_entity".into(),
        displayed_text,
    }))
}

/// `content` behind a `►` marker when `focused`.
fn marked<C: Gfx>(ui: Ui<'_, C>, focused: bool, content: impl FnOnce(Ui<'_, C>)) {
    if !focused {
        return ui.build(content);
    }
    let mut row = ui.layout(flex::row());
    text(
        row.child().item(flex::item().width(C::cols(2))),
        "►",
        FOCUS_MARKER,
    );
    row.child().item(flex::item().grow()).build(content);
}

fn render_selectable<C: Gfx>(
    mut ui: Ui<'_, C>,
    node: &ReactiveViewModel,
    ctx: &mut RenderCtx<'_, C>,
) {
    let Some(idx) = register_selectable(node, ctx) else {
        return render_passthrough(ui, node, ctx);
    };
    ctx.track(&mut ui, idx);
    let id = ctx.registry.selectables[idx].entity_id.clone();
    let focused = ctx.is_focused(&id, SelectableKind::Selectable);
    marked(ui, focused, |ui| render_passthrough(ui, node, ctx));
}

/// Draws the edit buffer in place of the prop content while this row is
/// being edited.
fn render_editable_text<C: Gfx>(
    ui: Ui<'_, C>,
    node: &ReactiveViewModel,
    ctx: &mut RenderCtx<'_, C>,
) {
    let row_id = node
        .row_id()
        .map(|uri| uri.to_string())
        .or_else(|| node.entity_id().map(|u| u.to_string()));
    let Some(edit) = ctx
        .edit
        .as_ref()
        .filter(|e| row_id.as_deref() == Some(e.block_id.as_str()))
    else {
        return render_text(ui, node);
    };
    let state = &mut ctx.surface.text_input;
    if state.value() != edit.buffer {
        state.set_value(edit.buffer.clone());
    }
    state.move_to(edit.cursor, false);
    C::text_input(ui, state);
}

fn render_row<C: Gfx>(ui: Ui<'_, C>, node: &ReactiveViewModel, ctx: &mut RenderCtx<'_, C>) {
    let gap = node
        .prop_f64("gap")
        .map(|g| gap_px_to_cells(g as f32))
        .unwrap_or(0);
    let mut row = ui.layout(flex::row().gap(C::cols(gap)));
    for child in items_of(node).iter().chain(node.children.iter()) {
        row.child()
            .item(flex::item())
            .build(|ui: Ui<'_, C>| render_view_model(ui, child, ctx));
    }
}

fn render_column<C: Gfx>(ui: Ui<'_, C>, node: &ReactiveViewModel, ctx: &mut RenderCtx<'_, C>) {
    // Rows are about twice as tall as columns are wide.
    let gap = node
        .prop_f64("gap")
        .map(|g| gap_px_to_cells(g as f32 / 2.0))
        .unwrap_or(0);
    let mut col = ui.layout(flex::column().gap(C::rows(gap)).align(Align::Stretch));
    for child in items_of(node).iter().chain(node.children.iter()) {
        col.child()
            .item(flex::item())
            .build(|ui: Ui<'_, C>| render_view_model(ui, child, ctx));
    }
}

/// Width of a `columns` slot: fixed cells, a grow weight, or `None` for a
/// slot without either (not drawn).
fn column_width<C: Gfx>(item: &ReactiveViewModel) -> Option<flex::Item<C::Scalar>> {
    if let Some(px) = item.layout_hint.fixed_px() {
        let cells = (px / PX_PER_CELL).round().max(0.0) as usize;
        return (cells > 0).then(|| flex::item().width(C::cols(cells)).height(Sizing::grow()));
    }
    let weight = item.layout_hint.flex_weight()?.max(0.0);
    Some(
        flex::item()
            .width(Sizing::grow())
            .height(Sizing::grow())
            .weight(weight),
    )
}

fn render_columns<C: Gfx>(ui: Ui<'_, C>, node: &ReactiveViewModel, ctx: &mut RenderCtx<'_, C>) {
    let items: Vec<Arc<ReactiveViewModel>> = items_of(node)
        .into_iter()
        .chain(node.children.iter().cloned())
        .collect();
    let gap = node
        .collection
        .as_ref()
        .and_then(|v| {
            let layout = v.layout()?;
            (layout.name() == "columns").then(|| layout.gap_at(None))
        })
        .map(gap_px_to_cells)
        .unwrap_or(0);
    let assigns_regions = ctx.region.is_none();
    let mut row = ui.layout(flex::row().gap(C::cols(gap)).align(Align::Stretch));
    for (i, item) in items.iter().enumerate() {
        let Some(width) = column_width::<C>(item) else {
            continue;
        };
        row.child().item(width).build(|ui: Ui<'_, C>| {
            let prev = ctx.region;
            if assigns_regions {
                ctx.region = Some(i);
            }
            render_view_model(ui, item, ctx);
            ctx.region = prev;
        });
    }
}

fn render_collection_vertical<C: Gfx>(
    ui: Ui<'_, C>,
    node: &ReactiveViewModel,
    ctx: &mut RenderCtx<'_, C>,
    kind: &str,
) {
    let title = node.prop_str("title").unwrap_or_default();
    let items = items_of(node);
    let mut col = ui.layout(flex::column().align(Align::Stretch));
    if (kind == "section" || kind == "list") && !title.is_empty() {
        text(
            col.child().item(flex::item()),
            &format!("── {title} ──"),
            HEADER,
        );
    }
    let indent = usize::from(kind == "tree");
    let as_blocks = matches!(kind, "tree" | "table" | "outline");
    if ctx.in_scroll {
        for item in &items {
            col.child()
                .item(flex::item())
                .build(|ui: Ui<'_, C>| render_item(ui, item, ctx, indent, as_blocks));
        }
    } else {
        col.child()
            .item(flex::item().grow())
            .build(|ui: Ui<'_, C>| scroll_list(ui, &items, ctx, indent, as_blocks));
    }
    for child in &node.children {
        col.child()
            .item(flex::item())
            .build(|ui: Ui<'_, C>| render_view_model(ui, child, ctx));
    }
}

/// The items in a virtual list. Rows the list does not build this frame
/// still register, so keyboard focus can move past the viewport; when focus
/// moves onto such a row, the list scrolls to it.
fn scroll_list<C: Gfx>(
    ui: Ui<'_, C>,
    items: &[Arc<ReactiveViewModel>],
    ctx: &mut RenderCtx<'_, C>,
    indent: usize,
    as_blocks: bool,
) {
    let key = ctx.scroll_lists;
    ctx.scroll_lists += 1;
    let mut state = ctx
        .surface
        .scroll
        .remove(&key)
        .unwrap_or_else(|| ScrollState {
            list: ScrollListState::default(),
            built: 0..0,
            focused: None,
        });
    let focused = ctx.focus_pin.as_ref().and_then(|(id, _)| {
        items
            .iter()
            .position(|item| descendant_entity_id(item).is_some_and(|uri| uri.to_string() == *id))
    });
    if let Some(index) = focused {
        if focused != state.focused && !state.built.contains(&index) {
            state.list.scroll_to(index, C::rows(0));
        }
    }
    state.focused = focused;

    ctx.in_scroll = true;
    let mut registered = 0;
    let mut built: Option<Range<usize>> = None;
    {
        let mut rows = ScrollList::new(&mut state.list)
            .count(items.len())
            .begin(ui);
        while let Some((i, row)) = rows.next() {
            for skipped in &items[Ord::min(registered, i)..i] {
                register_walk(skipped, ctx, as_blocks);
            }
            let row = row.constrain(Constraints {
                min: Size::new(C::cols(0), C::rows(1)),
                max: Size::new(C::Scalar::UNBOUNDED, C::Scalar::UNBOUNDED),
            });
            render_item(row, &items[i], ctx, indent, as_blocks);
            registered = i + 1;
            built = Some(built.map_or(i..i + 1, |b| b.start..i + 1));
        }
    }
    for skipped in &items[registered.min(items.len())..] {
        register_walk(skipped, ctx, as_blocks);
    }
    ctx.in_scroll = false;
    state.built = built.unwrap_or(0..0);
    ctx.surface.scroll.insert(key, state);
}

fn render_item<C: Gfx>(
    mut ui: Ui<'_, C>,
    item: &ReactiveViewModel,
    ctx: &mut RenderCtx<'_, C>,
    indent: usize,
    as_blocks: bool,
) {
    let depth = item.prop_f64("depth").unwrap_or(0.0) as usize;
    let block = if as_blocks {
        register_block(item, ctx)
    } else {
        None
    };
    let focused = block.is_some_and(|idx| {
        let id = ctx.registry.selectables[idx].entity_id.clone();
        ctx.is_focused(&id, SelectableKind::Block)
    });
    if let Some(idx) = block {
        ctx.track(&mut ui, idx);
    }
    indented(ui, indent + depth, |ui| {
        marked(ui, focused, |ui| render_view_model(ui, item, ctx))
    });
}

/// Registers what building `node` would register, without building it.
fn register_walk<C: Gfx>(node: &ReactiveViewModel, ctx: &mut RenderCtx<'_, C>, as_block: bool) {
    if as_block {
        register_block(node, ctx);
    }
    let name = node.widget_name().unwrap_or_default();
    match name.as_str() {
        "selectable" => {
            register_selectable(node, ctx);
        }
        "live_block" | "render_entity" | "block_ref" | "block" | "render_block" => {
            if let Some(block_id) = node.prop_str("block_id") {
                if let LiveBlock::Inner(inner) = resolve_live_block(&block_id, ctx) {
                    ctx.live_block_depth += 1;
                    register_walk(&inner, ctx, false);
                    ctx.live_block_depth -= 1;
                }
                return;
            }
        }
        "tree" | "table" | "outline" => {
            for item in items_of(node) {
                register_walk(&item, ctx, true);
            }
            for child in &node.children {
                register_walk(child, ctx, false);
            }
            return;
        }
        _ => {}
    }
    for child in items_of(node).iter().chain(node.children.iter()) {
        register_walk(child, ctx, false);
    }
    if let Some(inner) = slot_of(node) {
        register_walk(&inner, ctx, false);
    }
}

fn render_passthrough<C: Gfx>(ui: Ui<'_, C>, node: &ReactiveViewModel, ctx: &mut RenderCtx<'_, C>) {
    let mut col = ui.layout(flex::column().align(Align::Stretch));
    for child in items_of(node)
        .iter()
        .chain(node.children.iter())
        .cloned()
        .chain(slot_of(node))
    {
        col.child()
            .item(flex::item())
            .build(|ui: Ui<'_, C>| render_view_model(ui, &child, ctx));
    }
}

/// Recursively scan for an entity id inside a node's children/collection/slot.
/// Used by `render_collection_vertical` to extract a stable id for tree/table
/// rows whose top-level wrapper (a `column`) has no `data` of its own — the
/// id lives on a descendant `selectable` / `editable_text` / `live_block`.
fn descendant_entity_id(node: &ReactiveViewModel) -> Option<holon_api::EntityUri> {
    if let Some(id) = holon_frontend::focus_path::resolve_entity_id(node) {
        return Some(id);
    }
    if let Some(view) = node.collection.as_ref() {
        for item in view.items.lock_ref().iter() {
            if let Some(id) = descendant_entity_id(item.as_ref()) {
                return Some(id);
            }
        }
    }
    for child in &node.children {
        if let Some(id) = descendant_entity_id(child.as_ref()) {
            return Some(id);
        }
    }
    if let Some(slot) = node.slot.as_ref() {
        let inner = slot.content.lock_ref().clone();
        if let Some(id) = descendant_entity_id(inner.as_ref()) {
            return Some(id);
        }
    }
    None
}

/// Public for `lib.rs` so `render_supported_widgets` can build a HashSet.
pub fn supported_widget_names() -> Vec<&'static str> {
    TUI_SUPPORTED_WIDGETS.to_vec()
}
