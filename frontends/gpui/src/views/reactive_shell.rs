//! Thin GPUI shell for ReactiveView — replaces both LiveBlockView and
//! CollectionView.
//!
//! Subscribes to a ReactiveView's `items: MutableVec` for VecDiff events,
//! applies diffs to a local items vec + GPUI entity cache, and renders.

use std::collections::HashMap;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use gpui::*;
use holon_frontend::RenderContext;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive_view::ReactiveView;
use holon_frontend::reactive_view_model::ReactiveViewModel;
use holon_frontend::render_epoch::hand_off;

use crate::entity_view_registry::CacheKey;
use crate::entity_view_registry::EntityCache;
use crate::entity_view_registry::LiveBlockAncestors;
use crate::entity_view_registry::LocalEntityScope;
use crate::entity_view_registry::wipe_ephemeral;
use crate::geometry::BoundsRegistry;
use crate::navigation_state::NavigationState;
use crate::render::builders::GpuiRenderContext;
use crate::render::builders::live_query_key;
use crate::render::builders::named_source_key;
use crate::render::builders::style::window_width;
use crate::render::builders::{self};
use crate::views::RenderEntityView;

/// Pixels of content measured above/below the viewport before the list
/// needs to lay out new rows. Matches the value Zed's picker uses.
///
/// Load-bearing only for fast scroll: each structural rebuild / splice
/// measures every row inside this window, so the first prepaint after a
/// large batch insert pays `overdraw / row_height` layout passes. At the
/// current ~30px row height that's ~33 rows on top of the visible window,
/// which is a comfortable cushion for wheel / trackpad scrolling before
/// the user sees unmeasured rows.
///
/// Do not raise without profiling — the cost scales linearly with row
/// count in splices, and large-splice patterns already dominate
/// structural-rebuild frames. Do not lower without profiling either — a
/// shallow overdraw causes visible jank when scrolling past the measured
/// window hits an unmeasured row that needs a synchronous layout pass.
const LIST_OVERDRAW_PX: f32 = 1000.0;

/// Where a block-mode [`ReactiveShell`] sits in the layout tree — the single
/// fact that decides whether it may claim its parent's full height and own a
/// scroll viewport.
///
/// Parsed once, at the shell's construction site, from the render context that
/// placed it; the render path then reasons in the type instead of re-deriving
/// the answer from block-id spellings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellPlacement {
    /// Parented by a definite-height panel slot — the root layout's live_blocks
    /// and everything `columns::panel_wrap` wraps in its `absolute size_full`
    /// div. `size_full` + `overflow_y_scroll` is the proven shape here: it lets
    /// an overflowing outline scroll and gives relative-height descendants
    /// (live_query `relative(1.0)`, the accordion cap, virtualized
    /// `gpui::list`) something definite to resolve against.
    Panel,
    /// Embedded in CONTENT — a `live_block()` rendered as one row of a
    /// collection (the `query_block_titled` profile variant), or anything below
    /// such a row. The parent height is indefinite, so `size_full` resolves to
    /// a fixed empty band and no row is ever laid out; the shell must be
    /// content-sized and leave scrolling to the enclosing outline.
    Nested,
}

#[cfg(feature = "pbt")]
static BINDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Unified GPUI shell for reactive views (blocks and collections).
///
/// Subscribes to a `ReactiveView`'s `MutableVec` via `signal_vec_cloned()`.
/// Handles VecDiff application, entity caching, and GPUI rendering.
pub struct ReactiveShell {
    block_id: Option<String>,
    /// Block-mode only: the layout slot this shell was placed in. Collection
    /// mode never reaches the block-render arms that read it.
    placement: ShellPlacement,
    /// `Some` only in collection mode — the `ReactiveView` whose `MutableVec`
    /// drives `apply_diff`. Block-mode shells iterate `current_tree` instead.
    reactive_view: Option<Arc<ReactiveView>>,
    /// Applies the row diffs of `reactive_view`; collection mode only.
    rows_task: Option<Task<()>>,
    /// Current item snapshots, updated incrementally via VecDiff.
    items: Vec<Arc<ReactiveViewModel>>,
    /// For blocks: the full interpreted tree (structural changes rebuild this).
    current_tree: Option<ReactiveViewModel>,
    ctx: RenderContext,
    services: Arc<dyn BuilderServices>,
    nav: NavigationState,
    bounds_registry: BoundsRegistry,
    entity_cache: EntityCache,
    /// Measured-virtualization state for `gpui::list(...)`. Drives scroll
    /// position and per-row height cache. Unused in block mode (block render
    /// path returns before the list is built).
    list_state: ListState,
    /// Cached visible-item indices for tree/outline collapse filtering. The
    /// `gpui::list` per-item closure indexes through this slice so the visible
    /// count matches `list_state.item_count()`.
    visible_indices: Rc<Vec<usize>>,
    /// The lines the list state knows, in its row order. `render` alone
    /// brings the list state up to date from them, so the place follows a
    /// line's identity and not its index.
    list_keys: Vec<LineKey>,
    /// `items` changed since `render` last brought the list state up to date.
    lines_changed: bool,
    /// The line in which the person types, while a change of the lines may
    /// still push it out of the view: lines put in above it are measured only
    /// by the drawing after the change.
    keep_typed_in_view: Option<LineKey>,
    /// The place the person left, once a change of the lines came. It stays
    /// while the view has no room to show it, until the person scrolls.
    kept_place: Option<KeptPlace>,
    /// Per-item `[props, data]` watcher task pairs, index-aligned with
    /// `items` so removal diffs drop the matching pair (Task is RAII —
    /// dropping cancels). Each task listens to one item's Mutable signal
    /// and calls `cx.notify()` on changes.
    props_watchers: Vec<[Task<()>; 2]>,
    /// One subscriber per nested `Reactive { view }` in `current_tree` that
    /// fires `cx.notify()` on this shell whenever the nested
    /// `MutableVec` emits a diff. Required so that streaming collections
    /// (whose `MutableVec` is initially empty and gets populated
    /// asynchronously by the backend) cause the parent's element tree to
    /// be re-walked once data arrives — otherwise the inner collection's
    /// own `cx.notify()` doesn't reach this entity's element subtree, and
    /// nested live_blocks remain at their initial (zero-height) layout.
    /// Cancelled and rebuilt on every structural rebuild.
    collection_subs: Vec<Task<()>>,
    /// Last item count printed by the `HOLON_GPUI_RENDER_PROBE` diagnostic
    /// (usize::MAX = nothing printed yet). Lets the probe log only count
    /// *changes* instead of every 100ms-pumped render pass.
    render_probe_last: std::cell::Cell<usize>,
    /// Ancestor `live_block` ids leading down to this shell, captured at
    /// creation time. Re-emitted into the per-frame `GpuiRenderContext` so
    /// the `live_block` builder can refuse to construct a child whose id
    /// is already on the chain (cycle prevention across GPUI's async
    /// render boundary).
    live_block_ancestors: LiveBlockAncestors,
    /// How often this shell was drawn. A drawing that gpui shows again does
    /// not count.
    drawings: u64,
    /// See `GpuiRenderContext::rows_in_sight`.
    rows_in_sight: bool,
    /// RAII pin on the engine watcher this shell consumes (block mode /
    /// live-query mode; `None` in collection mode). Dropping the shell drops
    /// the guard, which releases the watcher when this was the last
    /// consumer — replaces the old manual `Drop → services.unwatch` path.
    _watch_guard: Option<holon_frontend::WatchGuard>,
    /// The query behind `current_tree` has delivered neither rows nor an
    /// error yet.
    awaits_first_delivery: bool,
}

impl ReactiveShell {
    /// The shell's `ListState`, to read what the list shows. Scroll through
    /// the shell, so that it forgets the remembered place.
    pub fn list_state_handle(&self) -> ListState {
        self.list_state.clone()
    }

    /// Reset this shell's virtualized list back to the very top. Called on
    /// cross-page navigation so a new page opens with its title above the fold
    /// (LogSeq parity) instead of inheriting the previous page's scroll offset.
    /// A no-op in block mode (the block render path never builds the list).
    pub fn scroll_to_top(&mut self) {
        self.forget_place();
        self.list_state.scroll_to(ListOffset {
            item_ix: 0,
            offset_in_item: px(0.),
        });
    }

    pub fn scroll_by(&mut self, distance: Pixels) {
        self.forget_place();
        self.list_state.scroll_by(distance);
    }

    /// `ix` as [`Self::visible_index_of`] gives it.
    pub fn scroll_to_reveal_line(&mut self, ix: usize) {
        self.forget_place();
        self.list_state.scroll_to_reveal_item(ix);
    }

    /// Every scroll by a person or an agent calls this: from then on the
    /// place is what the list shows.
    fn forget_place(&mut self) {
        self.kept_place = None;
        self.keep_typed_in_view = None;
    }

    /// Clone the shell's local `EntityCache` so external callers can walk
    /// the cache hierarchy (e.g. PBT scroll-into-view needs to descend
    /// from a panel's block-mode shell into its nested list-mode shell
    /// keyed by `CacheKey::ReactiveShell(view.stable_cache_key())`).
    /// `EntityCache` is an `Arc<RwLock<_>>`, so this is cheap.
    pub fn entity_cache_clone(&self) -> EntityCache {
        self.entity_cache.clone()
    }

    /// Create a shell for a block (watches structural changes).
    ///
    /// `live_block_ancestors` is the chain of `live_block` ids leading down
    /// to this shell at creation time — captured by the `live_block`
    /// builder from its parent's render context. The shell stores it
    /// verbatim and re-emits it (extended with `block_id`) into every
    /// render frame's `GpuiRenderContext`. Top-level callers pass
    /// [`LiveBlockAncestors::new`].
    /// `placement` is the layout slot the caller is putting this shell into —
    /// see [`ShellPlacement`]. Callers that render from a `GpuiRenderContext`
    /// pass `ctx.placement`; the root layout passes [`ShellPlacement::Panel`].
    // Renders from many independently-owned pieces of view state; grouping them
    // is a view refactor, not a lint fix.
    #[allow(clippy::too_many_arguments)]
    pub fn new_for_block(
        block_id: String,
        ctx: RenderContext,
        services: Arc<dyn BuilderServices>,
        live_block: holon_frontend::LiveBlock,
        nav: NavigationState,
        bounds_registry: BoundsRegistry,
        live_block_ancestors: LiveBlockAncestors,
        placement: ShellPlacement,
        cx: &mut Context<Self>,
    ) -> Self {
        let holon_frontend::LiveBlock {
            tree,
            structural_changes,
            watch_guard,
            first_delivery,
        } = live_block;
        let awaits_first_delivery = first_delivery.is_some();
        if let Some(first_delivery) = first_delivery {
            cx.spawn(async move |this, cx| {
                first_delivery.await;
                let _ = this.update(cx, |view, cx| {
                    view.awaits_first_delivery = false;
                    cx.notify();
                });
            })
            .detach();
        }

        // Subscribe to structural changes (render_expr or ui_state changed).
        // We consume the new tree directly from the stream — no need to call
        // watch_live() again, which would create a cascade of new streams.
        let bid = block_id.clone();
        let svc = services.clone();
        let rt = services.runtime_handle();
        let mut stream = hand_off(
            services.ui_watermark(),
            format!("structure of {block_id}"),
            structural_changes,
        );
        cx.spawn(async move |this, cx| {
            use futures::StreamExt;
            while let Some(mut new_tree) = stream.next().await {
                let _ = this.update(cx, |view, cx| {
                    tracing::info!(
                        "[ReactiveShell] Structural change for '{}', rebuilding tree",
                        bid
                    );
                    let moved = match &view.current_tree {
                        Some(old) => holon_frontend::reactive_view::take_over_lists(
                            old,
                            &mut new_tree,
                            &*svc,
                        ),
                        None => {
                            holon_frontend::reactive_view::number_lists(&new_tree);
                            Vec::new()
                        }
                    };
                    move_shells(&view.entity_cache, &moved);
                    holon_frontend::reactive_view::start_reactive_views(&new_tree, &svc, &rt);
                    // Cancel old nested-collection subscriptions before
                    // replacing the tree; re-subscribe below.
                    view.collection_subs.clear();
                    view.current_tree = Some(new_tree);
                    // Wipe ephemeral builder entities (toggles, collapsibles,
                    // positional ids) and any state-bearing entries whose
                    // keys are no longer referenced by the new tree. State
                    // bearing entries that survive — `CacheKey::ReactiveShell`
                    // keeps inner ListState (scroll + measured rows),
                    // `CacheKey::LiveBlock` keeps nested shells,
                    // `CacheKey::LiveQuery` keeps cached query results,
                    // `CacheKey::RenderEntity` keeps row entities. Without
                    // the unreferenced-prune step, long-lived shells would
                    // accumulate orphaned entities forever as the tree
                    // mutates over the session.
                    if let Some(ref tree) = view.current_tree {
                        wipe_for_new_tree(&view.entity_cache, tree);
                    } else {
                        wipe_ephemeral(&view.entity_cache);
                    }
                    view.subscribe_inner_collections(cx);
                    cx.notify();
                });
            }
        })
        .detach();

        holon_frontend::reactive_view::number_lists(&tree);
        let mut view = Self {
            block_id: Some(block_id),
            placement,
            reactive_view: None,
            rows_task: None,
            items: vec![],
            current_tree: Some(tree),
            ctx,
            services,
            nav: nav.clone(),
            bounds_registry: bounds_registry.clone(),
            entity_cache: Default::default(),
            // Block mode never reads list_state, but the field is non-Option
            // for simplicity. Initialize empty. `measure_all()` is required
            // so that on each subsequent `remeasure()` call (triggered by
            // upstream `VecDiff::Replace`), the next prepaint runs
            // `layout_all_items` instead of only measuring the visible
            // window — otherwise `scroll_max` would be capped to the first
            // viewport of measured content.
            list_state: ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW_PX)).measure_all(),
            visible_indices: Rc::new(Vec::new()),
            list_keys: Vec::new(),
            lines_changed: false,
            keep_typed_in_view: None,
            kept_place: None,
            props_watchers: Vec::new(),
            collection_subs: Vec::new(),
            render_probe_last: std::cell::Cell::new(usize::MAX),
            live_block_ancestors,
            drawings: 0,
            rows_in_sight: false,
            _watch_guard: watch_guard,
            awaits_first_delivery,
        };
        view.subscribe_inner_collections(cx);
        cx.notify();
        view
    }

    /// Create a shell for a collection (subscribes to ReactiveView's
    /// MutableVec).
    ///
    /// Collections don't add their own block id to `live_block_ancestors`
    /// — they're a render layer, not a referent — but they propagate the
    /// chain captured at creation time so descendant `live_block` builders
    /// see the correct ancestor set.
    pub fn new_for_collection(
        reactive_view: Arc<ReactiveView>,
        ctx: RenderContext,
        services: Arc<dyn BuilderServices>,
        nav: NavigationState,
        bounds_registry: BoundsRegistry,
        live_block_ancestors: LiveBlockAncestors,
        cx: &mut Context<Self>,
    ) -> Self {
        // Initial snapshot includes the optional trailing slot so the very
        // first render shows it. Subsequent VecDiffs from the chained signal
        // vec keep things in sync.
        let items: Vec<Arc<ReactiveViewModel>> = reactive_view.children_snapshot();
        let item_count = items.len();
        let list_keys = line_keys(&items, &(0..item_count).collect::<Vec<_>>());

        let rows_task = Some(Self::follow_rows(&reactive_view, &services, cx));

        let list_state =
            ListState::new(item_count, ListAlignment::Top, px(LIST_OVERDRAW_PX)).measure_all();
        // The list calls this for each wheel and touch scroll.
        let shell = cx.weak_entity();
        list_state.set_scroll_handler(move |_, _, cx| {
            // The last painted frame can outlive the shell.
            if let Some(shell) = shell.upgrade() {
                shell.update(cx, |shell, _| shell.forget_place());
            }
        });

        Self {
            block_id: None,
            // Collection mode returns before the block-render arms, so this is
            // never read; the conservative value is the content-sized one.
            placement: ShellPlacement::Nested,
            reactive_view: Some(reactive_view),
            rows_task,
            items,
            current_tree: None,
            ctx,
            services,
            nav,
            bounds_registry,
            entity_cache: Default::default(),
            list_state,
            visible_indices: Rc::new((0..item_count).collect()),
            list_keys,
            lines_changed: false,
            keep_typed_in_view: None,
            kept_place: None,
            props_watchers: Vec::new(),
            collection_subs: Vec::new(),
            render_probe_last: std::cell::Cell::new(usize::MAX),
            live_block_ancestors,
            drawings: 0,
            rows_in_sight: false,
            _watch_guard: None,
            awaits_first_delivery: false,
        }
    }

    /// Applies the diffs of the chained signal vec (real items + trailing
    /// slot); its first diff replaces all rows.
    fn follow_rows(
        reactive_view: &Arc<ReactiveView>,
        services: &Arc<dyn BuilderServices>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let mut stream = {
            use futures_signals::signal_vec::SignalVecExt;
            hand_off(
                services.ui_watermark(),
                "collection rows",
                reactive_view.children_signal_vec().to_stream(),
            )
        };
        #[cfg(feature = "pbt")]
        let list_key = reactive_view.stable_cache_key();
        cx.spawn(async move |this, cx| {
            use futures::StreamExt;
            while let Some(diff) = stream.next().await {
                #[cfg(feature = "pbt")]
                crate::bridge_hold::wait_while_diff_held(&diff).await;
                #[cfg(feature = "pbt")]
                let (diffs, mut held) =
                    crate::bridge_hold::gather_while_list_held(list_key, diff, &mut stream).await;
                #[cfg(not(feature = "pbt"))]
                let diffs = [diff];
                let _ = this.update(cx, |view, cx| {
                    for diff in diffs {
                        #[cfg(feature = "pbt")]
                        if let Some(held) = held.as_mut() {
                            held.before_change();
                        }
                        view.apply_diff(diff, cx);
                    }
                    #[cfg(feature = "pbt")]
                    if let Some(held) = held {
                        held.after_last_change(view);
                    }
                });
            }
        })
    }

    /// How often a shell was bound to another list in this process.
    #[cfg(feature = "pbt")]
    pub fn binds() -> usize {
        BINDS.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether this collection shell shows `view`.
    pub fn shows(&self, view: &Arc<ReactiveView>) -> bool {
        let bound = self
            .reactive_view
            .as_ref()
            .expect("only a collection shell shows a list");
        Arc::ptr_eq(bound, view)
    }

    /// Shows `reactive_view` under `ctx` and `live_block_ancestors` from now
    /// on; the list keeps its scroll place and the rows it shows until the
    /// new list's first diff replaces them.
    pub fn bind(
        &mut self,
        reactive_view: Arc<ReactiveView>,
        ctx: RenderContext,
        live_block_ancestors: LiveBlockAncestors,
        cx: &mut Context<Self>,
    ) {
        assert!(
            !self.shows(&reactive_view),
            "a shell is bound only to another list"
        );
        #[cfg(feature = "pbt")]
        BINDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.rows_task = Some(Self::follow_rows(&reactive_view, &self.services, cx));
        self.reactive_view = Some(reactive_view);
        self.ctx = ctx;
        self.live_block_ancestors = live_block_ancestors;
    }

    pub(crate) fn drawings(&self) -> u64 {
        self.drawings
    }

    pub(crate) fn build_rows_in_sight(&mut self) {
        self.rows_in_sight = true;
    }

    pub fn block_id(&self) -> Option<&str> {
        self.block_id.as_deref()
    }

    /// Block mode: the watched tree this shell renders, whose collections are
    /// the live `ReactiveView`s the streaming driver fills. `None` in
    /// collection mode.
    pub fn current_tree(&self) -> Option<&ReactiveViewModel> {
        self.current_tree.as_ref()
    }

    /// Rows this shell currently holds — its own items in collection mode, and
    /// the item counts of every collection inside the watched tree in block
    /// mode. The streaming driver updates those `MutableVec`s in place, so a
    /// caller reading this during a render pass sees the current row set.
    pub fn row_count(&self) -> usize {
        if self.reactive_view.is_some() {
            return self.items.len();
        }
        let mut views = Vec::new();
        if let Some(ref tree) = self.current_tree {
            walk_for_collections(tree, &mut views);
        }
        views.iter().map(|v| v.children_snapshot().len()).sum()
    }

    /// Row index of the first line bound to `uri` in the list state's row
    /// space — what `ListState::scroll_to_reveal_item` expects. `None` for
    /// block-mode shells and for lines the list state does not know yet (it
    /// learns them at the next drawing).
    pub fn visible_index_of(&self, uri: &holon_api::EntityUri) -> Option<usize> {
        self.list_keys
            .iter()
            .position(|(id, nth)| *nth == 0 && id.as_ref() == Some(uri))
    }

    /// Resolve this shell's reactive tree into a static ViewModel.
    ///
    /// Nested `live_block` ids resolve through `entity_cache` (the same
    /// `CacheKey::LiveBlock(id)` entries the render builder creates
    /// lazily), falling back to a fresh `interpret_pure` evaluation when
    /// the child entity hasn't been rendered yet.
    pub fn resolve_snapshot(&self, cx: &App) -> holon_frontend::view_model::ViewModel {
        if let Some(ref tree) = self.current_tree {
            let services: &dyn BuilderServices = &*self.services;
            return tree.snapshot_resolved(&|nested_id| {
                let nested_entity: Option<Entity<ReactiveShell>> = {
                    let cache = self.entity_cache.read().unwrap();
                    cache
                        .get(&CacheKey::LiveBlock(nested_id.to_string()))
                        // ALLOW(ok): downcast Option<Entity<T>> miss is "not the type we asked
                        // for", treated as cache miss
                        .and_then(|any| any.clone().downcast::<ReactiveShell>().ok())
                };
                if let Some(entity) = nested_entity {
                    return entity.read(cx).resolve_snapshot(cx);
                }
                let (render_expr, data_rows) = services.get_block_data(nested_id);
                holon_frontend::interpret_pure(&render_expr, &data_rows, services).snapshot()
            });
        }
        // Collection mode — snapshot items
        let items: Vec<holon_frontend::view_model::ViewModel> =
            self.items.iter().map(|rvm| rvm.snapshot()).collect();
        holon_frontend::view_model::ViewModel::from_kind(
            holon_frontend::view_model::ViewKind::Column {
                gap: 0.0,
                children: holon_frontend::view_model::LazyChildren::fully_materialized(items),
            },
        )
    }

    // ── VecDiff application ─────────────────────────────────────────────

    #[tracing::instrument(level = "debug", skip_all, name = "frontend.apply_diff", fields(block_id = ?self.block_id))]
    fn apply_diff(
        &mut self,
        diff: futures_signals::signal_vec::VecDiff<Arc<ReactiveViewModel>>,
        cx: &mut Context<Self>,
    ) {
        use futures_signals::signal_vec::VecDiff;
        match diff {
            VecDiff::UpdateAt { index, value } => {
                self.lines_changed |= self.items[index].entity_id() != value.entity_id();
                self.items[index] = value.clone();
                // If the row already has a cached `RenderEntityView`, push
                // the new RVM into it via `set_content` so the row's
                // internal state (focus, edit cursor, expand toggles)
                // survives the update — same fast-path the typed
                // `child_render_entitys` HashMap used to drive, now keyed
                // through `entity_cache`.
                if let Some(row_id) = render_entity_row_id(&value) {
                    let cached: Option<Entity<RenderEntityView>> = {
                        let cache = self.entity_cache.read().unwrap();
                        cache
                            .get(&CacheKey::RenderEntity(row_id))
                            // ALLOW(ok): downcast Option<Entity<T>> miss is "not the type we asked
                            // for", treated as cache miss
                            .and_then(|any| any.clone().downcast::<RenderEntityView>().ok())
                    };
                    if let Some(entity) = cached {
                        entity.update(cx, |view, cx| {
                            view.set_content(value, cx);
                        });
                        return;
                    }
                }
                cx.notify();
            }
            VecDiff::Replace { values } => {
                self.items = values;
                self.lines_changed = true;
                self.subscribe_props_signals(cx);
                self.prune_render_entity_cache();
                cx.notify();
            }
            VecDiff::InsertAt { index, value } => {
                self.lines_changed = true;
                self.items.insert(index, value.clone());
                let pair = self.watch_item_signals(&value, cx);
                self.props_watchers.insert(index, pair);
                cx.notify();
            }
            VecDiff::RemoveAt { index } => {
                self.lines_changed = true;
                self.items.remove(index);
                // Drop the row's watcher pair with it — a dead watcher
                // task pins the removed row's signal (and its data Arc)
                // until the next Replace otherwise.
                drop(self.props_watchers.remove(index));
                self.prune_render_entity_cache();
                cx.notify();
            }
            VecDiff::Move {
                old_index,
                new_index,
            } => {
                self.lines_changed = true;
                let item = self.items.remove(old_index);
                self.items.insert(new_index, item);
                let pair = self.props_watchers.remove(old_index);
                self.props_watchers.insert(new_index, pair);
                cx.notify();
            }
            VecDiff::Push { value } => {
                self.lines_changed = true;
                self.items.push(value.clone());
                let pair = self.watch_item_signals(&value, cx);
                self.props_watchers.push(pair);
                cx.notify();
            }
            VecDiff::Pop {} => {
                self.lines_changed = true;
                if !self.items.is_empty() {
                    self.items.pop();
                    self.props_watchers.pop();
                }
                self.prune_render_entity_cache();
                cx.notify();
            }
            VecDiff::Clear {} => {
                self.lines_changed = true;
                self.items.clear();
                self.props_watchers.clear();
                self.prune_render_entity_cache();
                cx.notify();
            }
        }
    }

    /// Drop `CacheKey::RenderEntity` entries whose row id is no longer in
    /// `self.items`. Called from the apply_diff arms that can drop or
    /// replace rows. State-bearing keys for rows that survive (and any
    /// other state-bearing keys, like nested live_blocks) stay in the
    /// cache untouched.
    fn prune_render_entity_cache(&mut self) {
        let live_keys: HashSet<CacheKey> = self
            .items
            .iter()
            .filter_map(|item| render_entity_row_id(item).map(CacheKey::RenderEntity))
            .collect();
        let mut cache = self.entity_cache.write().unwrap();
        cache.retain(|k, _| match k {
            CacheKey::RenderEntity(_) => live_keys.contains(k),
            _ => true,
        });
    }

    /// Subscribe to every nested `Reactive { view }` in `current_tree` and
    /// fire `cx.notify()` whenever its `MutableVec` emits a diff.
    ///
    /// Streaming collections (list/tree/table/columns/outline with a live
    /// data source) start with an empty `MutableVec` and get populated
    /// asynchronously when the driver's first `VecDiff::Replace` arrives.
    /// The nested collection's own `ReactiveShell::new_for_collection` does
    /// have its own subscription that calls `cx.notify()` on itself, but
    /// in practice GPUI's frame walker doesn't pick up the inner entity's
    /// dirty flag if the parent's element subtree hasn't been re-evaluated
    /// — measured layout (and notably the inner collection's intrinsic
    /// height) sticks at the empty value forever. Notifying the parent
    /// here forces a re-walk; lazy builders pick up the new ids.
    ///
    /// Called from `new_for_block` after construction, and re-run on every
    /// structural rebuild (after `self.collection_subs.clear()`).
    fn subscribe_inner_collections(&mut self, cx: &mut Context<Self>) {
        let Some(ref tree) = self.current_tree else {
            return;
        };
        let mut views: Vec<Arc<ReactiveView>> = Vec::new();
        walk_for_collections(tree, &mut views);
        #[cfg(feature = "pbt")]
        if let Some(block) = &self.block_id {
            crate::bridge_hold::note_nested_views(block, &views);
        }
        for view in views {
            let mut stream = {
                use futures_signals::signal_vec::SignalVecExt;
                hand_off(
                    self.services.ui_watermark(),
                    "nested collection rows",
                    view.items.signal_vec_cloned().to_stream(),
                )
            };
            let task = cx.spawn(async move |this, cx| {
                use futures::StreamExt;
                while let Some(_diff) = stream.next().await {
                    #[cfg(feature = "pbt")]
                    crate::bridge_hold::wait_while_diff_held(&_diff).await;
                    if this.update(cx, |_view, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            });
            self.collection_subs.push(task);

            // This shell draws the notice of the view, above the inner shell.
            let mut notices = {
                use futures_signals::signal::SignalExt;
                hand_off(
                    self.services.ui_watermark(),
                    "nested collection notice",
                    view.notice.signal_cloned().to_stream(),
                )
            };
            self.collection_subs.push(cx.spawn(async move |this, cx| {
                use futures::StreamExt;
                while notices.next().await.is_some() {
                    if this.update(cx, |_view, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }));
        }
    }

    /// Spawn one watcher per top-level item's `props` *and* `data` signal.
    /// Each `cx.notify()` triggers a re-render of the shell, which walks the
    /// subtree fresh so nested leaf widgets pick up the new values from
    /// `node.entity()` / their own props (which their shadow-builder
    /// subscription has already updated by the time the data signal fires
    /// here, because both observers see the same Mutable emission).
    ///
    /// `props` covers structural prop updates (template changes). `data` covers
    /// per-row CDC writes that go through the `ReactiveRowSet`'s shared
    /// Mutable — without watching `data` at the shell level, leaf prop
    /// mutations from CDC never trigger a GPUI re-render and
    /// `inv-displayed-text` flags stale text widgets.
    ///
    /// One subscription per row, not per nested widget — a recursive walk
    /// over every node was tried and caused hangs from runtime contention.
    fn watch_item_signals(
        &mut self,
        item: &Arc<ReactiveViewModel>,
        cx: &mut Context<Self>,
    ) -> [Task<()>; 2] {
        use futures_signals::signal::SignalExt;
        let row = item.row_id();
        let mut props = hand_off(
            self.services.ui_watermark(),
            format!("props of {row:?}"),
            item.props.signal_cloned().to_stream(),
        );
        let props_task = cx.spawn(async move |this, cx| {
            use futures::StreamExt;
            props.next().await; // skip initial value
            while props.next().await.is_some() {
                match this.update(cx, |_, cx| cx.notify()) {
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });

        let mut data = hand_off(
            self.services.ui_watermark(),
            format!("data of {row:?}"),
            item.data.signal_cloned().to_stream(),
        );
        let data_task = cx.spawn(async move |this, cx| {
            use futures::StreamExt;
            data.next().await; // skip initial value (same as the props path)
            while data.next().await.is_some() {
                #[cfg(feature = "pbt")]
                if let Some(row) = &row {
                    crate::bridge_hold::wait_while_held(row).await;
                }
                match this.update(cx, |_, cx| cx.notify()) {
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });
        [props_task, data_task]
    }

    /// Subscribe to every collection item's `props` + `data` signals.
    /// `props_watchers` stays index-aligned with `self.items` (one
    /// `[props, data]` task pair per row) so removal diffs can drop the
    /// matching pair — `Task` is RAII, dropping cancels the watcher.
    fn subscribe_props_signals(&mut self, cx: &mut Context<Self>) {
        self.props_watchers.clear();
        let items = self.items.clone();
        for item in &items {
            let pair = self.watch_item_signals(item, cx);
            self.props_watchers.push(pair);
        }
    }

    // ── Rendering ───────────────────────────────────────────────────────

    fn layout_is_tree(&self) -> bool {
        self.reactive_view
            .as_ref()
            .expect("layout_is_tree is collection-mode only")
            .layout()
            .is_some_and(|v| v.is_hierarchical())
    }

    /// Splice only the changed middle part of the lines, so the measured
    /// heights of the lines before and after it stay, then set the top: the
    /// start stays the start, else the top line keeps its place.
    /// The top is read here and not at the change, so a scroll between the
    /// change and this drawing decides the place.
    fn bring_list_state_up_to_date(&mut self, visible: &[usize]) {
        let wish = self
            .keep_typed_in_view
            .take()
            .or_else(|| self.typed_line_wholly_in_view());
        let new_keys = line_keys(&self.items, visible);
        let place = self
            .kept_place
            .take()
            .map(|kept| ListOffset {
                item_ix: self
                    .list_keys
                    .iter()
                    .position(|k| *k == kept.line)
                    .expect("the kept line is one of the lines the list knows"),
                offset_in_item: kept.offset,
            })
            .unwrap_or_else(|| self.first_line_in_view());
        let plan = plan_lines(&self.list_keys, &new_keys, place);
        #[cfg(feature = "pbt")]
        crate::bridge_hold::note_line_comparisons(
            self.reactive_view
                .as_ref()
                .expect("collection mode")
                .stable_cache_key(),
            plan.comparisons,
        );
        let old_end = self.list_keys.len() - plan.same_back;
        self.list_state.splice(
            plan.same_front..old_end,
            new_keys.len() - plan.same_front - plan.same_back,
        );
        self.list_state.scroll_to(plan.top);
        self.kept_place = new_keys.get(plan.top.item_ix).map(|line| KeptPlace {
            line: line.clone(),
            offset: plan.top.offset_in_item,
        });
        self.list_keys = new_keys;
        self.keep_typed_in_view = wish;
    }

    /// The first line of the focused block, when it is wholly in view at the
    /// place the list has now. A typed line scrolled out of view stays out.
    fn typed_line_wholly_in_view(&self) -> Option<LineKey> {
        let key = (Some(self.services.focused_block()?), 0);
        let ix = self.list_keys.iter().position(|k| *k == key)?;
        self.wholly_in_view(ix).then_some(key)
    }

    /// The first line that reaches into the view and how much of it is above.
    /// The list itself can count from a line that ends above the view.
    fn first_line_in_view(&self) -> ListOffset {
        let view_top = self.list_state.viewport_bounds().top();
        let mut top = self.list_state.logical_scroll_top();
        while let Some(line) = self
            .list_state
            .bounds_for_item(top.item_ix)
            .filter(|line| line.bottom() <= view_top)
        {
            top = ListOffset {
                item_ix: top.item_ix + 1,
                offset_in_item: view_top - line.bottom(),
            };
        }
        top
    }

    fn wholly_in_view(&self, ix: usize) -> bool {
        let view = self.list_state.viewport_bounds();
        self.list_state
            .bounds_for_item(ix)
            .is_some_and(|line| line.top() >= view.top() && line.bottom() <= view.bottom())
    }

    /// A list whose layout ends at its start stands at its start and stays
    /// there.
    fn forget_place_at_the_start(&mut self) {
        if top_of(&self.list_state) == (0, px(0.)) {
            self.kept_place = None;
        }
    }

    /// Moves the view only as far as the typed line needs to be wholly in it,
    /// at each drawing after the change, which knows the heights of the lines
    /// the change put in.
    ///
    /// It ends: with fixed lines, a move forward needs a line that the last
    /// drawing measured for the first time. A move back, by a typed line
    /// taller than the view or by the layout filling the view up to the end
    /// of the list, leaves nothing for the next reveal to do.
    fn keep_typed_line_in_view(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(wish) = self.keep_typed_in_view.take() else {
            return;
        };
        let Some(ix) = self.list_keys.iter().position(|k| *k == wish) else {
            return;
        };
        // `scroll_to_reveal_item` can move back a view that shows the line.
        if self.wholly_in_view(ix) {
            return;
        }
        let before = top_of(&self.list_state);
        self.kept_place = None;
        self.list_state.scroll_to_reveal_item(ix);
        if top_of(&self.list_state) > before {
            cx.defer_in(window, |_, _, cx| cx.notify());
            self.keep_typed_in_view = Some(wish);
        }
    }

    /// Compute the indices of items that should be visible after applying
    /// tree/outline collapse filtering. For non-tree variants this is the
    /// identity mapping `0..items.len()`.
    fn compute_visible_indices(&self, gpui_ctx: &GpuiRenderContext) -> Vec<usize> {
        if !self.layout_is_tree() {
            return (0..self.items.len()).collect();
        }

        let mut visible = Vec::with_capacity(self.items.len());
        let mut skip_below: Option<usize> = None;

        for (i, item) in self.items.iter().enumerate() {
            if let Some((depth, collapsed)) = builders::tree_item_collapse_state(item, gpui_ctx) {
                if let Some(threshold) = skip_below {
                    if depth > threshold {
                        continue;
                    }
                    skip_below = None;
                }
                if collapsed {
                    skip_below = Some(depth);
                }
            }
            visible.push(i);
        }
        visible
    }
}

impl Render for ReactiveShell {
    #[tracing::instrument(
        level = "debug",
        skip_all,
        name = "frontend.render",
        fields(component = "shell", block_id = ?self.block_id)
    )]
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.drawings += 1;
        // The chain visible to anything rendered by this shell extends the
        // chain captured at our creation time with our own block_id (when
        // we have one — collection shells don't add an id).
        let frame_ancestors = match self.block_id.as_deref() {
            Some(bid) => self.live_block_ancestors.pushed(bid),
            None => self.live_block_ancestors.clone(),
        };

        // For block mode, render the tree directly. The `live_block` and
        // `live_query` builders create their nested entities lazily via
        // `entity_cache`; survivors of a structural rebuild remain in the
        // cache because `wipe_ephemeral` preserves `CacheKey::LiveBlock` /
        // `CacheKey::LiveQuery` entries.
        if let Some(ref tree) = self.current_tree {
            let local = LocalEntityScope::new().with_cache(self.entity_cache.clone());
            let mut gpui_ctx = GpuiRenderContext::new(
                self.ctx.clone(),
                self.services.clone(),
                self.bounds_registry.clone(),
                local,
                self.nav.clone(),
                window,
                cx,
            )
            .with_live_block_ancestors(frame_ancestors.clone())
            .with_shell_placement(self.placement);
            gpui_ctx.rows_in_sight = self.rows_in_sight;
            if self.awaits_first_delivery {
                let text = "Loading…";
                let loading = ReactiveViewModel::from_widget("loading", Default::default());
                return crate::geometry::tracked(
                    format!("loading-{}", self.block_id.as_deref().unwrap_or_default()),
                    builders::render(&loading, &gpui_ctx),
                    &self.bounds_registry,
                    "loading",
                    None,
                    true,
                    Some(text.into()),
                )
                .into_any_element();
            }
            // Eager (non-virtualized) collection rendering: every row is
            // built every frame regardless of viewport. Kept behind
            // `HOLON_EAGER_PANEL_RENDER=1` as a one-release rollback for the
            // virtualized fallthrough below (`builders::render`'s collection
            // arm → `ReactiveShell` + `gpui::list`), which only materializes
            // viewport-visible rows.
            if let Some(view) = tree.collection.as_ref().filter(|_| eager_panel_render()) {
                let items: Vec<Arc<ReactiveViewModel>> = view.children_snapshot();
                if std::env::var_os("HOLON_GPUI_RENDER_PROBE").is_some()
                    && self.render_probe_last.get() != items.len()
                {
                    self.render_probe_last.set(items.len());
                    let ids: Vec<String> = items
                        .iter()
                        .filter_map(|i| i.entity_id().as_ref().map(|u| u.to_string()))
                        .collect();
                    eprintln!(
                        "[render-probe] {:?} inline-collection items={} view_ptr={:p} ids={ids:?}",
                        self.block_id,
                        items.len(),
                        std::sync::Arc::as_ptr(view),
                    );
                }
                let layout = view.layout();
                if layout.as_ref().is_some_and(|l| l.flow.is_horizontal()) {
                    return builders::eager_collection_div(view, &gpui_ctx).into_any_element();
                }
                let gap_px =
                    px(layout.map_or(2.0, |l| l.gap_at(window_width(gpui_ctx.services()))));
                let mut container = div().flex().flex_col().w_full().children(
                    view.notice
                        .get_cloned()
                        .map(|notice| builders::render(&notice, &gpui_ctx)),
                );
                for item in &items {
                    container = container
                        .child(div().w_full().pb(gap_px).child(render_row(item, &gpui_ctx)));
                }
                let scroll_id = self.block_id.as_deref().unwrap_or("block-tree-collection");
                let wrapper = div().id(SharedString::from(scroll_id.to_string()));
                return match self.placement {
                    ShellPlacement::Panel => wrapper.size_full().overflow_y_scroll(),
                    ShellPlacement::Nested => wrapper.w_full(),
                }
                .child(container)
                .into_any_element();
            }
            let scroll_id = self.block_id.as_deref().unwrap_or("block-content-scroll");
            // Accordion-bearing column: fire the flow-panel split HERE — the
            // real production seam. Production wraps the main panel in a
            // `live_block`, so `columns::render`'s flow child is a live_block
            // and its split never fires; the split must fire wherever the
            // column-with-accordion is actually rendered — this block-mode
            // shell arm. The split's `flex_1 min_h_0` main region only resolves
            // inside a DEFINITE-height wrapper, which is what a `Panel`
            // placement guarantees (same role as `columns::panel_wrap`'s
            // absolute size_full); a `Nested` shell has no such height, so it
            // falls through to the content-height arm below. Shell-less
            // compositions still split at `columns::render` — ONE
            // implementation (`render_accordion_split`), two call sites.
            if self.placement == ShellPlacement::Panel {
                let sid = gpui::ElementId::from(SharedString::from(format!("{scroll_id}-main")));
                if builders::has_pinned_child(tree) {
                    return builders::render_accordion_split(
                        div().size_full(),
                        tree,
                        sid,
                        None,
                        &gpui_ctx,
                    );
                }
                // …and the same split when a slot wrapper sits in front of that
                // column — production's query-source `view_mode_switcher` for
                // every panel whose block has both a query and a render source
                // (the seeded main panel and both sidebars). A slot renders one
                // content node, so it moves nothing: split the slot's container
                // and overlay the mode bar.
                if let Some(column) = builders::slot_pinned_container(tree) {
                    return builders::render_accordion_split_slot(tree, &column, sid, &gpui_ctx);
                }
            }
            // Plain block tree. A PANEL-placed shell mirrors the eager arm
            // above (id + overflow_y_scroll on the size_full div): without the
            // scroll viewport a content-height column that overflows is clipped
            // to the panel with no way to reach below-fold rows (the plain-path
            // main panel stopped scrolling, Martin dogfood — the outer
            // columns.rs wrapper cannot scroll because this size_full shell
            // exactly fills it), and `size_full` is also the DEFINITE-height
            // context that relative-height descendants (live_query
            // `relative(1.0)`, virtualized `gpui::list` sidebars) resolve
            // against.
            //
            // A NESTED shell must NOT take that shape: its parent is one row of
            // an outline and has no definite height, so `height: 100%`
            // collapses to a fixed empty band and no row is laid out (the
            // ClaudeCode blank-page bug). It is content-sized, and the
            // enclosing outline owns the scroll.
            let wrapper = div()
                .id(SharedString::from(scroll_id.to_string()))
                .flex()
                .flex_col();
            return match self.placement {
                ShellPlacement::Panel => wrapper.size_full().overflow_y_scroll(),
                ShellPlacement::Nested => wrapper.w_full(),
            }
            .child(builders::render(tree, &gpui_ctx))
            .into_any_element();
        }

        // The list state learns the visible lines only here, because only here
        // are the folded lines known. Unchanged lines in a flat list cost
        // nothing.
        let mut changed_now = false;
        if self.lines_changed || self.layout_is_tree() {
            let local = LocalEntityScope::new().with_cache(self.entity_cache.clone());
            let probe_ctx = GpuiRenderContext::new(
                self.ctx.clone(),
                self.services.clone(),
                self.bounds_registry.clone(),
                local,
                self.nav.clone(),
                window,
                cx,
            )
            .with_live_block_ancestors(frame_ancestors.clone());
            let visible = self.compute_visible_indices(&probe_ctx);
            if self.lines_changed || visible != *self.visible_indices {
                self.bring_list_state_up_to_date(&visible);
                self.visible_indices = Rc::new(visible);
                changed_now = true;
            }
            self.lines_changed = false;
        }
        if changed_now {
            cx.defer_in(window, |this, _, cx| {
                this.forget_place_at_the_start();
                if this.keep_typed_in_view.is_some() {
                    cx.notify();
                }
            });
            #[cfg(feature = "pbt")]
            if let Some(after) = crate::bridge_hold::take_after_change_drawing(
                self.reactive_view
                    .as_ref()
                    .expect("collection mode")
                    .stable_cache_key(),
            ) {
                cx.defer_in(window, move |this, _, cx| {
                    after(this);
                    cx.notify();
                });
            }
        } else {
            self.keep_typed_line_in_view(window, cx);
        }
        {
            // Invariant: the GPUI `list` widget below will call its row
            // callback with `ix` in `0..list_state.item_count()`. The
            // callback indexes `visible_indices[ix]`, so the two must
            // stay in lockstep — otherwise the next paint pass panics
            // with `index out of bounds` (see May 2026 outline-collapse
            // crash). Cheaper to catch the mismatch here at render time
            // than in the paint callback. Debug-only: production paths
            // shouldn't pay the comparison cost.
            debug_assert_eq!(
                self.visible_indices.len(),
                self.list_state.item_count(),
                "ReactiveShell: visible_indices.len() ({}) != list_state.item_count() ({}). Some \
                 code path mutated visible_indices without splicing list_state. The next `list` \
                 paint will panic indexing visible_indices.",
                self.visible_indices.len(),
                self.list_state.item_count()
            );
        }

        let reactive_view = self
            .reactive_view
            .as_ref()
            .expect("collection-mode render path requires reactive_view");
        #[cfg(feature = "pbt")]
        crate::bridge_hold::note_list_drawing(reactive_view.stable_cache_key());
        let variant = reactive_view.layout();
        let row_gap_px: Pixels =
            px(variant.map_or(2.0, |l| l.gap_at(window_width(&*self.services))));

        if std::env::var_os("HOLON_GPUI_RENDER_PROBE").is_some()
            && self.render_probe_last.get() != self.items.len()
        {
            self.render_probe_last.set(self.items.len());
            let ids: Vec<String> = self
                .items
                .iter()
                .filter_map(|i| i.entity_id().as_ref().map(|u| u.to_string()))
                .collect();
            eprintln!(
                "[render-probe] {:?} list-mode items={} visible={} ids={ids:?}",
                self.block_id,
                self.items.len(),
                self.visible_indices.len(),
            );
        }

        let items = self.items.clone();
        let visible_indices = self.visible_indices.clone();
        let ctx = self.ctx.clone();
        let services = self.services.clone();
        let bounds_registry = self.bounds_registry.clone();
        let entity_cache = self.entity_cache.clone();
        let nav = self.nav.clone();
        let row_ancestors = frame_ancestors.clone();

        let list_element = list(self.list_state.clone(), move |ix, window, cx| {
            let local = LocalEntityScope::new().with_cache(entity_cache.clone());
            let gpui_ctx = GpuiRenderContext::new(
                ctx.clone(),
                services.clone(),
                bounds_registry.clone(),
                local,
                nav.clone(),
                window,
                cx,
            )
            .with_live_block_ancestors(row_ancestors.clone())
            // One ROW of the virtualized list: the row's height is what the
            // list measures, so nothing built here may claim a parent height.
            .with_shell_placement(ShellPlacement::Nested);

            let i = visible_indices[ix];
            let item = &items[i];
            let row_el = render_row(item, &gpui_ctx);

            div()
                .w_full()
                .pb(row_gap_px)
                .child(row_el)
                .into_any_element()
        });

        // Sizing: `Auto` + `h_full` gives the list a definite viewport
        // equal to the parent's height, with content scrolled inside it.
        //
        // DO NOT use `ListSizingBehavior::Infer` here. `Infer` makes the
        // list report its *content* height as its own measured size to
        // Taffy, which the flex parent then hands back as `bounds.height`.
        // Result: `scroll_max = summary.height - bounds.height ≈ 0`, and
        // wheel events no-op because every new scroll offset gets clamped
        // to zero. Programmatic `scroll_by()` still works (it seeks the
        // SumTree directly without consulting `scroll_max`), which is why
        // this bug looked like "wheel events are broken but scroll_by
        // works" — the real cause is the viewport inflating to content
        // size, not the wheel pipeline.
        //
        // `h_full` is load-bearing: without it, `Auto` returns no intrinsic
        // size to Taffy and the list collapses to zero height, losing its
        // hitbox. `flex_grow` alone is insufficient because the list's
        // parent (`scrollable_list_wrapper`'s `flex_1 min_h_0 w_full`
        // div) is not itself a flex container — only its parent is.
        //
        // `w_full` keeps measured width pinned to the parent's width so
        // prepaint's width-change detection (`list.rs:1148`) doesn't wipe
        // item measurements on every render.
        list_element
            .with_sizing_behavior(ListSizingBehavior::Auto)
            .w_full()
            .h_full()
            .into_any_element()
    }
}

// ── Helpers ─────────────────────────────────────────────────────────────

/// A line of a list: its row id and its number among the lines with the same
/// id, since one block can be drawn more than once in one list.
type LineKey = (Option<holon_api::EntityUri>, usize);

/// The line the person left at the top.
#[derive(Debug)]
struct KeptPlace {
    line: LineKey,
    offset: Pixels,
}

fn top_of(list: &ListState) -> (usize, Pixels) {
    let top = list.logical_scroll_top();
    (top.item_ix, top.offset_in_item)
}

fn line_keys(items: &[Arc<ReactiveViewModel>], visible: &[usize]) -> Vec<LineKey> {
    let mut seen: HashMap<Option<holon_api::EntityUri>, usize> = HashMap::new();
    visible
        .iter()
        .map(|&i| {
            let id = items[i].entity_id();
            let nth = seen.entry(id.clone()).or_default();
            *nth += 1;
            (id, *nth - 1)
        })
        .collect()
}

#[derive(Debug)]
struct LinesPlan {
    /// Lines equal at the front of both orders.
    same_front: usize,
    /// Lines equal at the back of both orders, not overlapping `same_front`.
    same_back: usize,
    top: ListOffset,
    /// Line keys compared or looked up to make this plan.
    #[cfg_attr(not(feature = "pbt"), allow(dead_code))]
    comparisons: usize,
}

fn plan_lines(old: &[LineKey], new: &[LineKey], top: ListOffset) -> LinesPlan {
    let mut comparisons = 0;
    let same_front = old
        .iter()
        .zip(new)
        .take_while(|(a, b)| {
            comparisons += 1;
            a == b
        })
        .count();
    let same_back = old[same_front..]
        .iter()
        .rev()
        .zip(new[same_front..].iter().rev())
        .take_while(|(a, b)| {
            comparisons += 1;
            a == b
        })
        .count();
    let start = ListOffset {
        item_ix: 0,
        offset_in_item: px(0.),
    };
    let at = |item_ix| ListOffset {
        item_ix,
        offset_in_item: px(0.),
    };
    let top = if top.item_ix == 0 && top.offset_in_item == px(0.) {
        start
    } else if top.item_ix < same_front {
        top
    } else if top.item_ix >= old.len() - same_back && top.item_ix < old.len() {
        ListOffset {
            item_ix: top.item_ix + new.len() - old.len(),
            ..top
        }
    } else {
        let index: HashMap<&LineKey, usize> = new.iter().enumerate().map(|(i, k)| (k, i)).collect();
        let mut find = |k: &LineKey| {
            comparisons += 1;
            index.get(k).copied()
        };
        let kept = old.get(top.item_ix).and_then(&mut find);
        match kept {
            Some(ix) => ListOffset { item_ix: ix, ..top },
            None => old
                .iter()
                .skip(top.item_ix + 1)
                .find_map(&mut find)
                .or_else(|| {
                    old[..top.item_ix.min(old.len())]
                        .iter()
                        .rev()
                        .find_map(&mut find)
                })
                .map_or(start, at),
        }
    };
    LinesPlan {
        same_front,
        same_back,
        top,
        comparisons,
    }
}

/// `HOLON_EAGER_PANEL_RENDER=1` restores the pre-virtualization eager
/// collection branch in block-mode `render` (every row built every frame).
/// One-release rollback flag for main-panel virtualization; remove after a
/// soak.
fn eager_panel_render() -> bool {
    static FLAG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FLAG.get_or_init(|| std::env::var("HOLON_EAGER_PANEL_RENDER").as_deref() == Ok("1"))
}

fn render_entity_row_id(node: &ReactiveViewModel) -> Option<String> {
    if node.widget_name().as_deref() != Some("render_entity") {
        return None;
    }
    node.row_id().map(|uri| uri.to_string())
}

/// Render a collection row.
///
/// For rows that are `render_entity` nodes (which is every flat-list row in
/// practice), lazily create a persistent `RenderEntityView` keyed by row id
/// in `gpui_ctx.local`'s `entity_cache`, then wrap it in a `cached` view so
/// only the row entity re-renders on `VecDiff::UpdateAt`. For other nodes,
/// dispatch through the regular builder pipeline.
///
/// Lives here, not in the `render_entity` builder, because only the
/// row-iteration sites have access to the `Arc<ReactiveViewModel>` —
/// `ReactiveViewModel` is not `Clone` (its `subscriptions` field owns
/// abort handles), so the entity needs the parent's Arc rather than a
/// fresh allocation.
fn render_row(item: &Arc<ReactiveViewModel>, gpui_ctx: &GpuiRenderContext) -> AnyElement {
    if let Some(row_id) = render_entity_row_id(item) {
        let cache_key = CacheKey::RenderEntity(row_id);
        let arc = item.clone();
        let render_ctx = gpui_ctx.ctx.clone();
        let services = gpui_ctx.services.clone();
        let nav = gpui_ctx.nav.clone();
        let bounds = gpui_ctx.bounds_registry.clone();
        let ancestors = gpui_ctx.live_block_ancestors.clone();
        let parent_cache = gpui_ctx.local.entity_cache.clone();
        let entity = gpui_ctx.local.get_or_create_typed(cache_key, || {
            gpui_ctx.with_gpui(|_window, cx| {
                cx.new(|cx| {
                    RenderEntityView::new(
                        arc,
                        render_ctx,
                        services,
                        nav,
                        bounds,
                        parent_cache,
                        ancestors,
                        cx,
                    )
                })
            })
        });
        let mut s = gpui::StyleRefinement::default();
        s.size.width = Some(relative(1.0).into());
        AnyView::from(entity).cached(s).into_any_element()
    } else {
        builders::render(item, gpui_ctx)
    }
}

/// Wipe ephemeral entries plus any state-bearing entries whose key isn't
/// referenced by `new_tree`. Called on every structural rebuild so the
/// cache size stays bounded by the live tree rather than growing with the
/// union of every tree the shell has ever rendered.
///
/// State-bearing keys collected:
/// - `CacheKey::ReactiveShell(stable_cache_key)` — every nested `Reactive {
///   view }` collection.
/// - `CacheKey::LiveBlock(canonical_block_id)` — every `live_block` widget. The
///   id is canonicalized via [`EntityUri`] to match the canonical form the lazy
///   builder uses.
/// - `CacheKey::LiveQuery(live_query_key(sql, ctx))` — every `live_query`
///   widget that has the props the builder needs to subscribe.
/// - `CacheKey::RenderEntity(row_id)` — every `render_entity` widget.
fn wipe_for_new_tree(cache: &EntityCache, new_tree: &ReactiveViewModel) {
    let mut referenced: HashSet<CacheKey> = HashSet::new();
    collect_referenced_cache_keys(new_tree, &mut referenced);
    let mut g = cache.write().unwrap();
    g.retain(|k, _| match k {
        CacheKey::Ephemeral(_) => false,
        _ => referenced.contains(k),
    });
}

/// The shell of an old list shows the list that took its place, so it keeps
/// its scroll place; a shell already under the new key stays. Moves all
/// `(old, new)` keys at once: two lists may swap keys.
fn move_shells(cache: &EntityCache, moved: &[(u64, u64)]) {
    let mut g = cache.write().unwrap();
    let shells: Vec<_> = moved
        .iter()
        .filter_map(|(old, new)| g.remove(&CacheKey::ReactiveShell(*old)).map(|s| (*new, s)))
        .collect();
    for (new, shell) in shells {
        g.entry(CacheKey::ReactiveShell(new)).or_insert(shell);
    }
}

/// Walk the tree and collect every `CacheKey` the lazy builders would look
/// up while rendering it. Counterpart to [`wipe_for_new_tree`].
fn collect_referenced_cache_keys(node: &ReactiveViewModel, out: &mut HashSet<CacheKey>) {
    if let Some(ref view) = node.collection {
        out.insert(CacheKey::ReactiveShell(view.shell_key()));
    }

    match node.widget_name().as_deref() {
        Some("live_block") => {
            // A block_id that names no entity never reaches a cache entry:
            // the builder paints an error banner for it and creates no
            // shell. The two sides must agree, so this side skips it too.
            if let Some(uri) = node
                .prop_str("block_id")
                .and_then(|bid| holon_api::row_id_of_str(&bid).entity())
            {
                out.insert(CacheKey::LiveBlock(uri.to_string()));
            }
        }
        Some("live_query") => {
            if let Some(source) = node.prop_str("source") {
                out.insert(CacheKey::LiveQuery(named_source_key(
                    &source,
                    node.prop_str("where_equals").as_deref(),
                )));
            } else if let Some(query) = node.prop_str("query") {
                let ctx_id = node.prop_str("query_context_id");
                out.insert(CacheKey::LiveQuery(live_query_key(
                    &query,
                    ctx_id.as_deref(),
                )));
            }
        }
        Some("render_entity") => {
            if let Some(row_id) = node.row_id() {
                out.insert(CacheKey::RenderEntity(row_id.to_string()));
            }
        }
        _ => {}
    }

    for_each_child(node, |child| collect_referenced_cache_keys(child, out));
}

/// Walk the reactive tree and collect every `Reactive { view }` it
/// contains. Used by `subscribe_inner_collections` to wire `MutableVec`
/// notifiers onto every streaming collection nested inside this shell's
/// tree, so that `cx.notify()` fires on the parent when the inner
/// collection's items change. (Each inner shell also has its own
/// `signal_vec` subscription via `new_for_collection`, but that alone
/// doesn't propagate up to the parent's element walk — see the doc on
/// `ReactiveShell::subscribe_inner_collections`.)
fn walk_for_collections(node: &ReactiveViewModel, out: &mut Vec<Arc<ReactiveView>>) {
    if let Some(ref view) = node.collection {
        out.push(Arc::clone(view));
    }
    for_each_child(node, |child| walk_for_collections(child, out));
}

/// Walk immediate children of a ReactiveViewModel node.
///
/// Used by `lib.rs::collect_root_live_blocks` for the static walk that
/// seeds the root `LocalEntityScope`'s `live-block-` cache entries.
pub(crate) fn for_each_child(node: &ReactiveViewModel, mut f: impl FnMut(&ReactiveViewModel)) {
    // Static children
    for child in &node.children {
        f(child);
    }

    // Collection items (including the trailing slot if present).
    if let Some(ref view) = node.collection {
        let items: Vec<std::sync::Arc<ReactiveViewModel>> = view.children_snapshot();
        for item in &items {
            f(item);
        }
    }

    // Slot content
    if let Some(ref slot) = node.slot {
        let guard = slot.content.lock_ref();
        f(&guard);
    }
}
