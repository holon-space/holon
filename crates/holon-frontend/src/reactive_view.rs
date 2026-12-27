//! Self-managing reactive view — unified replacement for ReactiveCollection +
//! external wiring.
//!
//! `ReactiveView` owns its streaming pipeline and lifecycle. Collection drivers
//! are spawned internally via `start()` and cleaned up on `Drop`.
//!
//! ```text
//! ReactiveRenderedRows → ReactiveView (owns driver) → MutableVec<Arc<ReactiveViewModel>>
//!                                                       ↓
//!                                               Frontend shell subscribes
//! ```

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use futures::future::AbortHandle;
use futures_signals::signal::Mutable;
use futures_signals::signal::SignalExt;
use futures_signals::signal_vec::MutableVec;
use futures_signals::signal_vec::SignalVecExt;
use futures_signals::signal_vec::VecDiff;
use holon_api::EntityUri;
use holon_api::ReactiveRowProvider;
use holon_api::render_eval::AFTER_ALL_ROWS;
use holon_api::render_eval::SortKey;
use holon_api::render_eval::SortRank;
use holon_api::render_eval::sorted_rows;
use holon_api::render_types::RenderExpr;

use crate::reactive_view_model::CollectionVariant;
use crate::reactive_view_model::InterpretFn;
use crate::reactive_view_model::ReactiveViewModel;
use crate::render_context::AvailableSpace;
use crate::render_context::LayoutHint;
use crate::view_model::ViewModel;

/// Per-driver test seam + ledger. Scoped to ONE `ReactiveView` so a test can
/// suppress diffs or count divergences without touching another test's driver —
/// the global `tree_desync` ledger stays a prod diagnostic and is never reset
/// by tests.
#[cfg(any(test, feature = "pbt"))]
#[derive(Default)]
pub(crate) struct DriverProbe {
    /// Diffs to drop before applying, making `row_map` fall permanently behind
    /// the provider.
    pub(crate) suppress_next_diffs: std::sync::atomic::AtomicUsize,
    /// Settle-boundary provider/row_map divergences THIS driver recorded.
    pub(crate) desync_records: std::sync::atomic::AtomicUsize,
    /// Runs in the partitioned driver between taking a space emission and
    /// reading the space, where a concurrent write can land.
    pub(crate) on_partitioned_emission: Mutex<Option<Box<dyn FnMut() + Send>>>,
}

/// Build a per-row `RenderContext` for interpreting a collection's item
/// template.
///
/// Resolves the row's entity profile and attaches its operations so builders
/// like `state_toggle` and `editable_text` get wired up even when the item
/// template is a custom expression (e.g.
/// `row(state_toggle(col("task_state")))`) rather than the default
/// `live_block()`.
///
/// `parent_space` is the container-query allocation this subtree was allotted
/// by its parent. It flows into `pick_active_variant` via `ctx.available_space`
/// so profile variants can key on `available_width_px` etc. Passing `None`
/// means "no refined allocation; fall back to global viewport." **Threading
/// this explicitly is the landmine fix** — an earlier draft used
/// `RenderContext::default().with_row(row)` which silently dropped any
/// `available_space` set by the containing builder.
pub(crate) fn row_render_context(
    row: Arc<holon_api::widget_spec::DataRow>,
    handle: Option<futures_signals::signal::ReadOnlyMutable<Arc<holon_api::widget_spec::DataRow>>>,
    services: &dyn crate::reactive::BuilderServices,
    parent_space: Option<AvailableSpace>,
) -> crate::RenderContext {
    let mut base = match handle {
        Some(h) => crate::RenderContext::for_row_mutable(h),
        None => crate::RenderContext::for_row(row),
    };
    if let Some(space) = parent_space {
        base = base.with_available_space(space);
    }
    let ops: Vec<holon_api::render_types::OperationWiring> = services
        .resolve_profile_shared(base.row())
        .map(|p| {
            p.operations
                .iter()
                .cloned()
                .map(|d| d.to_default_wiring())
                .collect()
        })
        .unwrap_or_default();
    if ops.is_empty() {
        base
    } else {
        base.with_operations(ops, services)
    }
}

// ── ReactiveView ────────────────────────────────────────────────────────

/// A self-managing reactive view that owns its data pipeline.
///
/// Replaces the old pattern of `ReactiveCollection` + external
/// `wire_collection_drivers`. The driver is spawned internally and stopped on
/// Drop (or explicit `stop()`).
pub struct ReactiveView {
    inner: ReactiveViewInner,
    pub items: MutableVec<Arc<ReactiveViewModel>>,
    /// Drawn above `items`: the query left out a column this view sorts by.
    /// Not one of the items, so it moves neither their indices nor the scroll
    /// position.
    pub notice: Mutable<Option<Arc<ReactiveViewModel>>>,
    driver_handle: Mutex<Option<AbortHandle>>,
    /// The view inputs the rows read; the list answers their changes itself,
    /// so the view around it is not made again for them.
    row_reads: crate::reactive::ReadSink,
    /// The making a partitioned view is part of: its children are made in it,
    /// so their reads are noted into it.
    partition_frame: crate::reactive::ReadFrame,
    /// Counts the changes of an input in `row_reads`; the drivers make their
    /// rows again on each new count.
    row_wakes: Mutable<u64>,
    /// The clock of the view inputs when the driver last made its rows for
    /// them.
    rows_since: Arc<std::sync::atomic::AtomicU64>,
    /// A size change came that only the list's next space pays: its holder
    /// gives that space when it is made again.
    size_owed: Arc<std::sync::atomic::AtomicBool>,
    /// The place of this list among the lists of its view with the same
    /// `stable_cache_key`, in view order.
    shell_slot: std::sync::atomic::AtomicUsize,
    #[cfg(any(test, feature = "pbt"))]
    pub(crate) probe: Arc<DriverProbe>,
}

/// Virtual child slot: the parent context. The rows give the entity type.
#[derive(Clone, Debug, PartialEq)]
pub struct VirtualChildSlot {
    /// The block that the collection renders; `None` in a view that names none.
    pub parent_id: Option<holon_api::EntityUri>,
    /// Opt-in (`creation_slot: true`) that permits the top-level "create a new
    /// root entity" slot for a flat forest parented to the `no_parent`
    /// sentinel. Read-only navigation lists (the Pages sidebar) leave this
    /// `false` so they render no phantom `sentinel:__virtual:no_parent` row
    /// (BugFunnel #61). The single-root main-panel slot is unaffected by
    /// this flag.
    pub allow_root_creation: bool,
    /// The DSL author EXPLICITLY named `parent_id` via `virtual_parent`
    /// (`virtual_parent: true`/`col("id")`), rather than it being derived from
    /// the surrounding context row. Only an explicit container may afford a
    /// creation slot on an EMPTY collection (`resolve_creation_parent`): the
    /// author has asserted where a first child belongs, so an empty LogSeq
    /// journal day can still be written into.
    pub parent_is_explicit: bool,
}

/// Where an [`AppendedRowsProvider`]'s suffix row comes from — the only thing
/// that varies between the empty-collection creation slot and a display-placed
/// occurrence.
enum SuffixSource {
    /// The empty-collection creation slot, parented to the query's focus root
    /// (bug 2A). The parent is NOT static — it is resolved at render time from
    /// `inner`'s rows via `row_origin::resolve_creation_parent`, so a new block
    /// created at the bottom of a panel is parented to the focused block
    /// (`fr.root_id`), not the panel container. Re-emits whenever the rowset
    /// changes (focus navigation arrives as a Data event, not a Structure
    /// rebuild, so the slot's parent MUST track it). Emits nothing while the
    /// rowset is not yet resolvable (transient-empty on first load).
    CreationSlot {
        slot: Arc<CreationSlotSuffix>,
        inner: Arc<dyn ReactiveRowProvider>,
    },
    /// A LIVE row derived from a canonical block's row cell (ADR 0015 P2
    /// display placement). The `id` stays the canonical id → edits route to
    /// canonical; `anchor` is the display-local `parent_id`. Re-emits
    /// whenever `source` changes, so the placed occurrence stays converged
    /// with the canonical block by construction (ADR 0015 §1a shared cell).
    /// `occurrence` is the display coordinate that rides the row-identity
    /// key (never the `id` string — ADR 0015 rule 4), so a same-collection
    /// second occurrence keys distinctly.
    LiveCell {
        key: holon_api::EntityUri,
        occurrence: holon_api::OccurrenceId,
        anchor: EntityUri,
        source: futures_signals::signal::ReadOnlyMutable<Arc<holon_api::widget_spec::DataRow>>,
    },
}

struct CreationSlotSuffix {
    container: Option<holon_api::EntityUri>,
    allow_root_creation: bool,
    /// Author explicitly named `container` via `virtual_parent` — the
    /// gate that lets an EMPTY collection still afford a creation slot
    /// (see [`crate::row_origin::resolve_creation_parent`]).
    parent_is_explicit: bool,
    services: Arc<dyn crate::reactive::BuilderServices>,
}

impl CreationSlotSuffix {
    /// The slot row appended after `rows`, if a slot is offered there.
    fn slot_row(
        &self,
        rows: &[Arc<holon_api::widget_spec::DataRow>],
    ) -> Option<(holon_api::RowKey, Arc<holon_api::widget_spec::DataRow>)> {
        crate::row_origin::offered_creation_slot(
            rows,
            self.container.as_ref(),
            self.allow_root_creation,
            self.parent_is_explicit,
            self.services.as_ref(),
        )
        .map(|(parent, config)| creation_slot_keyed_row(&parent, &config.defaults))
    }
}

/// Build the keyed synthetic creation-slot row for a resolved parent. The
/// `:__virtual:` id makes `RowOrigin::from_id` yield `CreationPlaceholder` so
/// the editor's submit handler materializes a real entity under `parent`.
fn creation_slot_keyed_row(
    parent: &holon_api::EntityUri,
    defaults: &std::collections::HashMap<String, holon_api::Value>,
) -> (holon_api::RowKey, Arc<holon_api::widget_spec::DataRow>) {
    use holon_api::Value;
    let virtual_id = crate::row_origin::RowOrigin::creation_placeholder_id(parent);
    // Defaults FIRST: they carry the entity's declared schema (Null-seeded for
    // columns the profile does not set), so the structural columns below must
    // overwrite them, never the other way round.
    let mut row: std::collections::HashMap<String, holon_api::Value> = defaults.clone();
    row.insert("id".to_string(), Value::String(virtual_id));
    row.insert(
        "parent_id".to_string(),
        Value::String(parent.as_str().to_string()),
    );
    row.insert(
        "sort_key".to_string(),
        Value::String(AFTER_ALL_ROWS.to_string()),
    );
    let key =
        holon_api::data_row_entity_uri(&row).expect("creation-slot row carries an 'id' column");
    ((key, holon_api::Occurrence::Canonical), Arc::new(row))
}

impl SuffixSource {
    /// The current suffix row(s), keyed — for a synchronous snapshot.
    fn current_keyed(&self) -> Vec<(holon_api::RowKey, Arc<holon_api::widget_spec::DataRow>)> {
        match self {
            SuffixSource::CreationSlot { slot, inner } => {
                slot.slot_row(&inner.rows_snapshot()).into_iter().collect()
            }
            SuffixSource::LiveCell {
                key,
                occurrence,
                anchor,
                source,
            } => vec![(
                (
                    key.clone(),
                    holon_api::Occurrence::Placed(occurrence.clone()),
                ),
                placed_occurrence_row(&source.get_cloned(), anchor),
            )],
        }
    }

    /// The live keyed suffix signal — `always` for `Static`, cell-derived for
    /// `LiveCell`.
    fn keyed_signal_vec(
        &self,
    ) -> std::pin::Pin<
        Box<
            dyn futures_signals::signal_vec::SignalVec<
                    Item = (holon_api::RowKey, Arc<holon_api::widget_spec::DataRow>),
                > + Send,
        >,
    > {
        use futures_signals::signal::SignalExt;
        use futures_signals::signal_vec::SignalVecExt;
        match self {
            SuffixSource::CreationSlot { slot, inner } => {
                let slot = slot.clone();
                Box::pin(
                    inner
                        .rows_signal_vec()
                        .to_signal_cloned()
                        .map(move |rows| slot.slot_row(&rows).into_iter().collect::<Vec<_>>())
                        .to_signal_vec(),
                )
            }
            SuffixSource::LiveCell {
                key,
                occurrence,
                anchor,
                source,
            } => {
                let row_key = (
                    key.clone(),
                    holon_api::Occurrence::Placed(occurrence.clone()),
                );
                let anchor = anchor.clone();
                Box::pin(
                    source
                        .signal_cloned()
                        .map(move |src| {
                            vec![(row_key.clone(), placed_occurrence_row(&src, &anchor))]
                        })
                        .to_signal_vec(),
                )
            }
        }
    }
}

/// ONE injector for every "append row(s) after a collection's real rows" case:
/// the empty-collection creation slot (`SuffixSource::Static`, formerly
/// `VirtualChildRowProvider`) AND a display-placed second occurrence
/// (`SuffixSource::LiveCell`, formerly `PlacedRowProvider`). A provider-wrapper
/// that `.chain()`s a keyed suffix onto `inner`; only the suffix's shape
/// varies.
///
/// The behavior that forks — submit-to-create vs edit-canonical — is dispatched
/// by `RowOrigin` off the row's `id` column (`view_event_handler`), NOT here,
/// so this single type honors ADR 0015 §5 ("shared render path, separate type":
/// the verbs stay in `RowOrigin`, the render path is shared).
struct AppendedRowsProvider {
    inner: Arc<dyn ReactiveRowProvider>,
    suffix: SuffixSource,
}

impl AppendedRowsProvider {
    /// The empty-collection creation slot. Its `:__virtual:` id makes the
    /// editor's submit handler (`RowOrigin::from_id`) materialize a real entity
    /// on first edit. The parent is resolved reactively from `inner`'s rows
    /// (`SuffixSource::CreationSlot`) — the query's focus root, NOT the static
    /// container id `slot.parent_id` (bug 2A). `slot.parent_id` is threaded on
    /// only to recognise the block's own row and its lines; the max-scalar
    /// `sort_key` that keeps the slot last is applied in
    /// `creation_slot_keyed_row`.
    fn creation_slot(
        inner: Arc<dyn ReactiveRowProvider>,
        slot: &VirtualChildSlot,
        services: Arc<dyn crate::reactive::BuilderServices>,
    ) -> Self {
        Self {
            inner: inner.clone(),
            suffix: SuffixSource::CreationSlot {
                slot: Arc::new(CreationSlotSuffix {
                    container: slot.parent_id.clone(),
                    allow_root_creation: slot.allow_root_creation,
                    parent_is_explicit: slot.parent_is_explicit,
                    services,
                }),
                inner,
            },
        }
    }

    /// A display-placed second occurrence of `placed_id` under `anchor`,
    /// tracking the canonical block's live row cell. Formerly
    /// `PlacedRowProvider::new`.
    ///
    /// The suffix keys `(placed_id, Occurrence::Placed(occ))` where `occ` is
    /// minted deterministically from `(placed_id, anchor)` — so the occurrence
    /// coordinate lives in the row-identity key (ADR 0015 rule 4: never an
    /// id-infix) and a same-collection second occurrence of `placed_id` no
    /// longer collides with the canonical row under the widened driver
    /// keyspace.
    // Wired into collection assembly in Increment B step-6; proven by
    // `tests::appended_rows_provider_injects_live_second_occurrence`.
    #[allow(dead_code)]
    pub(crate) fn placement(
        inner: Arc<dyn ReactiveRowProvider>,
        placed_id: EntityUri,
        anchor: EntityUri,
        source: futures_signals::signal::ReadOnlyMutable<Arc<holon_api::widget_spec::DataRow>>,
    ) -> Self {
        let occurrence = holon_api::OccurrenceId::for_placement(&placed_id, &anchor);
        Self {
            inner,
            suffix: SuffixSource::LiveCell {
                key: placed_id,
                occurrence,
                anchor,
                source,
            },
        }
    }
}

impl ReactiveRowProvider for AppendedRowsProvider {
    fn rows_snapshot(&self) -> Vec<Arc<holon_api::widget_spec::DataRow>> {
        let mut rows = self.inner.rows_snapshot();
        rows.extend(self.suffix.current_keyed().into_iter().map(|(_, r)| r));
        rows
    }

    fn rows_signal_vec(
        &self,
    ) -> std::pin::Pin<
        Box<
            dyn futures_signals::signal_vec::SignalVec<Item = Arc<holon_api::widget_spec::DataRow>>
                + Send,
        >,
    > {
        use futures_signals::signal::SignalExt;
        use futures_signals::signal_vec::SignalVecExt;
        match &self.suffix {
            SuffixSource::CreationSlot { slot, .. } if slot.parent_is_explicit => {
                let slot = slot.clone();
                Box::pin(
                    self.inner
                        .rows_signal_vec()
                        .to_signal_cloned()
                        .map(move |mut rows| {
                            if let Some((_, row)) = slot.slot_row(&rows) {
                                rows.push(row);
                            }
                            rows
                        })
                        .to_signal_vec(),
                )
            }
            // Derived creation slot (main panel etc.) and LiveCell keep the
            // INCREMENTAL chain — see `keyed_rows_signal_vec` for why the
            // atomic recompose is scoped to the explicit path only.
            _ => {
                let suffix = self.suffix.keyed_signal_vec().map(|(_, r)| r);
                Box::pin(self.inner.rows_signal_vec().chain(suffix))
            }
        }
    }

    fn keyed_rows_signal_vec(
        &self,
    ) -> std::pin::Pin<
        Box<
            dyn futures_signals::signal_vec::SignalVec<
                    Item = (holon_api::RowKey, Arc<holon_api::widget_spec::DataRow>),
                > + Send,
        >,
    > {
        use futures_signals::signal::SignalExt;
        use futures_signals::signal_vec::SignalVecExt;
        match &self.suffix {
            SuffixSource::CreationSlot { slot, .. } if slot.parent_is_explicit => {
                let slot = slot.clone();
                // ATOMIC recompose (derived-data-contracts, Law 3), scoped to
                // the EXPLICIT-`virtual_parent` path (the journals feed). The
                // appended creation slot is a function of the CURRENT inner
                // rows, recomputed and re-appended on every inner change in ONE
                // emission. `SignalVec::chain` cannot deliver this reliably — a
                // live inner's `Replace` (content reload) DROPS the chained
                // trailing slot, and restoring it from a separate suffix stream
                // races the painted frame, so an empty day's bullet flakes
                // absent at settled frames. Folding the slot into the inner's
                // own signal makes it present at every settled frame BY
                // CONSTRUCTION.
                //
                // SCOPE: explicit only. A whole-vec `Replace` makes the tree
                // driver `rebuild` (re-interpret every row → re-run its per-row
                // queries), so applying it to a DERIVED collection (the main
                // panel, many rows) grows the `inv-sql-budget` re-execution
                // ratchet on edits. The derived path keeps the incremental
                // chain below. The journals feed is empty-only (JRN-2): a
                // non-empty day resolves to no slot and its handful of
                // descendant rows carry negligible recompose cost; an empty day
                // is the case that needs the guarantee.
                Box::pin(
                    self.inner
                        .keyed_rows_signal_vec()
                        .to_signal_cloned()
                        .map(move |mut keyed| {
                            let rows: Vec<_> = keyed.iter().map(|(_, r)| r.clone()).collect();
                            keyed.extend(slot.slot_row(&rows));
                            keyed
                        })
                        .to_signal_vec(),
                )
            }
            // Derived creation slot (main panel etc.) and LiveCell keep the
            // INCREMENTAL chain — no whole-vec Replace, so no re-interpret
            // storm.
            _ => Box::pin(
                self.inner
                    .keyed_rows_signal_vec()
                    .chain(self.suffix.keyed_signal_vec()),
            ),
        }
    }

    fn cache_identity(&self) -> u64 {
        self.inner.cache_identity()
    }

    fn delivery(&self) -> Option<Arc<holon_api::live_data::RowDelivery>> {
        self.inner.delivery()
    }
}

/// Derive a display-placed occurrence's `DataRow` from the canonical block's
/// live row. Keeps the `id` column = the canonical id (so `view_event_handler`
/// routes edits to canonical — ADR 0015 rule 3), overrides `parent_id` to the
/// display-local anchor (display-only placement — rule 1), and stamps a
/// sentinel `sort_key` so the occurrence sorts last (mirrors the creation-slot
/// convention). Content and every other field are copied from the live source,
/// so the placed row tracks the canonical block by construction. Used by
/// `SuffixSource::LiveCell`.
fn placed_occurrence_row(
    source: &Arc<holon_api::widget_spec::DataRow>,
    anchor: &EntityUri,
) -> Arc<holon_api::widget_spec::DataRow> {
    use holon_api::Value;
    let mut row = (**source).clone();
    row.insert(
        "parent_id".to_string(),
        Value::String(anchor.as_str().to_string()),
    );
    row.insert(
        "sort_key".to_string(),
        Value::String(AFTER_ALL_ROWS.to_string()),
    );
    Arc::new(row)
}

/// The READ-ONLY template a woven advice row (`Occurrence::Placed`) renders as
/// (ADR 0021 v1 read-only children). Deliberately NOT the collection's
/// `item_template`: an advice row is a display-only relevance suggestion, never
/// an editable block. Built as a plain `RenderExpr` tree (no Rhai) — note the
/// `navigation.focus` / `dismiss_advice` names must be the resolved dot/verb
/// forms the interpreter expects, since we bypass parse-time aliasing.
///
/// Shape: `selectable(row(text(col("content")), op_button("dismiss_advice")),
/// action: navigation.focus(block_id: col("id")))`.
/// - `text(col("content"))` — read-only lesson content (NO `editable_text`).
/// - `op_button("dismiss_advice")` — the dismiss affordance; GPUI maps the op
///   name to an icon. The synthesized row carries `target_id`/`anchor_id`
///   columns so dispatch can bind `dismiss_advice`'s `anchor_id` + `lesson_id`.
/// - `selectable(action: navigation.focus)` — click-through to the canonical
///   lesson (`col("id")` is the canonical lesson id).
pub(crate) fn advice_readonly_template() -> holon_api::render_types::RenderExpr {
    use holon_api::Value;
    use holon_api::render_types::Arg;
    use holon_api::render_types::RenderExpr;
    fn call(name: &str, args: Vec<Arg>) -> RenderExpr {
        RenderExpr::FunctionCall {
            name: name.to_string(),
            args,
        }
    }
    fn col(name: &str) -> RenderExpr {
        RenderExpr::ColumnRef {
            name: name.to_string(),
        }
    }
    fn pos(value: RenderExpr) -> Arg {
        Arg { name: None, value }
    }
    fn named(name: &str, value: RenderExpr) -> Arg {
        Arg {
            name: Some(name.to_string()),
            value,
        }
    }
    fn lit(s: &str) -> RenderExpr {
        RenderExpr::Literal {
            value: Value::String(s.to_string()),
        }
    }

    let content = call("text", vec![pos(col("content"))]);
    let dismiss = call("op_button", vec![pos(lit("dismiss_advice"))]);
    let inner = call("row", vec![pos(content), pos(dismiss)]);
    let action = call("navigation.focus", vec![named("block_id", col("id"))]);
    call("selectable", vec![pos(inner), named("action", action)])
}

/// The creation affordance's template: a selectable row that leads with the
/// block bullet (block_profile.yaml `default`) in the theme's `primaryMuted`,
/// so it reads as an invitation rather than a block, and deliberately has
/// NO `editable_text`.
///
/// It paints no text (ruling D5B-8.a): the trailing row IS the affordance, and
/// a sentence inside it only narrated the click it already invites. The empty
/// `text` node is what gives the row a body to click.
///
/// The affordance is a rendered row, not a block — it carries no content and
/// has no SQL row. It MAY hold the caret: its action is `navigation.focus`,
/// and focus alone creates nothing; the first edit births a real empty block
/// (`caret_block_for_edit` → `ReactiveEngine::birth_creation_affordance`). A
/// reader that needs a block (the breadcrumb trail) asks `Caret::block()`.
pub(crate) fn creation_affordance_template() -> holon_api::render_types::RenderExpr {
    static TEMPLATE: std::sync::LazyLock<holon_api::render_types::RenderExpr> =
        std::sync::LazyLock::new(|| {
            holon_api::render_dsl::parse_render_dsl(
                r#"selectable(row(#{gap: 2, align: "start"}, icon("circle", #{size: 12, color: "primaryMuted", first_line: true}), text("")), #{action: navigation_focus(#{block_id: col("id")})})"#,
            )
            .expect("the creation affordance template parses")
        });
    TEMPLATE.clone()
}

/// The `tree_item` chrome of a creation-slot row: no tree bullet, because the
/// slot draws the block bullet itself (S1 template, S2 item template). The
/// slot skips the tree rules, so it would otherwise keep the default bullet.
pub(crate) fn creation_slot_chrome() -> HashMap<String, holon_api::Value> {
    HashMap::from([("show_bullet".to_string(), holon_api::Value::Boolean(false))])
}

/// Whether the caret is seated on this creation-slot row.
///
/// A slot the caret holds renders through the collection's item template —
/// the same path a real block row takes — so `block_profile`'s `is_focused`
/// `editing` variant wins and mounts an `editable_text`; the first keystroke
/// then births the block through the existing creation chokepoint. Without
/// the caret the slot stays the read-only affordance above.
pub(crate) fn caret_is_on_row(
    row: &holon_api::widget_spec::DataRow,
    services: &dyn crate::reactive::BuilderServices,
) -> bool {
    match services.focused_block() {
        Some(caret) => holon_api::data_row_entity_uri(row).is_some_and(|uri| uri == caret),
        None => false,
    }
}

/// The place of a row among its siblings in a live tree: a root by the order
/// that a level-0 rule declares, then every row by the order of the tree.
type TreeRank = (Option<SortRank>, SortRank);
type GetTreeRank = dyn Fn(&holon_api::widget_spec::DataRow, usize) -> TreeRank + Send + Sync;

/// Configuration for creating a collection ReactiveView.
pub struct CollectionConfig {
    pub layout: CollectionVariant,
    pub item_template: RenderExpr,
    pub sort_key: Option<SortKey>,
    /// When set, the driver appends a virtual editable placeholder after all
    /// real rows. The virtual entity is rendered through the normal entity
    /// profile pipeline via `render_entity()`.
    pub virtual_child: Option<VirtualChildSlot>,
    /// `rules:` arg parsed at builder construction; the driver evaluates
    /// each rule's predicate per row and merges matching `override` maps
    /// into the row's `ctx.flags`. Empty = no overrides applied. See
    /// `crate::row_pipeline` for the per-row pipeline.
    ///
    /// Streaming rules see the row's own columns plus, on the TREE driver,
    /// the `level`/`depth` positional keys (computed from the rowset's
    /// parent chain). position/count/is_first/is_last are NOT injected
    /// (the driver receives rows incrementally via VecDiff and the
    /// collection size shifts with each event).
    pub rules: Vec<holon_api::render_types::RuleSpec>,
    /// The id of the entity this collection renders INSIDE (see
    /// `render_interpreter::collection_context_root_id`). The TREE driver
    /// compares each row id against it to inject the `is_context_root`
    /// positional key rules dispatch on; `None` for collections built with
    /// no surrounding entity.
    pub context_root_id: Option<String>,
}

/// Pure function that partitions a parent's container-query allocation
/// among `count` equally-important children. Used by layout containers
/// (currently only `columns`) to refine `available_space` as it flows from
/// a parent into its children.
///
/// Must be a pure function: no services, no context, no signals. This is
/// enforced structurally (no capture of anything reactive) so that the
/// signal-cascade model stays acyclic.
pub type ChildSpaceFn = dyn Fn(AvailableSpace, usize) -> AvailableSpace + Send + Sync;

/// Interprets one row at a known tree depth + display occurrence into a
/// view model and its resolved props map.
type InterpretRowFn = dyn Fn(
        Arc<holon_api::widget_spec::DataRow>,
        usize,
        holon_api::Occurrence,
    ) -> (Arc<ReactiveViewModel>, HashMap<String, holon_api::Value>)
    + Send
    + Sync;

/// Shared, lock-guarded snapshot of the rows currently backing a flat
/// or grouped driver, keyed for stable-identity lookups on the next diff.
type RowEntries = Arc<Mutex<Vec<(holon_api::RowKey, Arc<holon_api::widget_spec::DataRow>)>>>;

enum ReactiveViewInner {
    /// A block with its own watcher and child management.
    Block {
        _block_id: EntityUri,
        data_source: Arc<dyn ReactiveRowProvider>,
        item_template: RenderExpr,
        /// Container-query allocation this view was given by its parent.
        /// Drivers read this at interpret time and pass it into
        /// `row_render_context` so per-row `pick_active_variant` sees the
        /// refined space. Initially `None`; updated reactively by the
        /// enclosing layout container (e.g. `columns`) or by the root
        /// bootstrap wiring it to `UiState::viewport`.
        space: Mutable<Option<AvailableSpace>>,
    },
    /// A collection rendering rows from a parent's data source.
    Collection {
        layout: CollectionVariant,
        data_source: Arc<dyn ReactiveRowProvider>,
        item_template: RenderExpr,
        /// When set, the driver sorts incoming rows by this column name
        /// before pushing them into `items`. Only plain `col(name)` sort keys
        /// are supported — expression-derived keys are a compile error.
        sort_key: Option<SortKey>,
        /// Container-query allocation for this collection's subtree.
        /// See `Block::space` for the full story.
        space: Mutable<Option<AvailableSpace>>,
        /// Optional partition function applied per-child. When `Some`, the
        /// flat driver computes `child_space = child_space_fn(space, count)`
        /// once per re-interpret and passes that refined value to every
        /// row's `row_render_context`. When `None`, children inherit the
        /// parent's space unchanged (the "non-partitioning container"
        /// default used by `list`, `table`, `outline`, `tree`).
        child_space_fn: Option<Arc<ChildSpaceFn>>,
        /// When set, the driver appends one virtual editable placeholder
        /// after all real rows, rendered via `render_entity()`.
        virtual_child: Option<VirtualChildSlot>,
        /// `rules:` arg from the DSL; the driver applies each rule's
        /// `when` predicate per row and merges matching `override` maps
        /// into the row's `ctx.flags`. Empty = no rules effect. See
        /// `crate::row_pipeline::apply_rules_and_interpret_with_ctx`.
        rules: Vec<holon_api::render_types::RuleSpec>,
        /// See [`CollectionConfig::context_root_id`]: the surrounding
        /// entity's id the TREE driver's `is_context_root` positional key
        /// compares row ids against.
        context_root_id: Option<String>,
    },
    /// A grouped collection (board, future calendar, …): rows are
    /// partitioned by a row column at runtime and the result is a list of
    /// "lane" view models, each containing the cards that fall into that
    /// group. Driven by a SINGLE upstream subscription that owns the
    /// partitioning, so cross-lane row movement is atomic from the GPUI
    /// render's perspective — there is no race between independent
    /// per-lane filters.
    Grouped {
        layout: CollectionVariant,
        data_source: Arc<dyn ReactiveRowProvider>,
        /// Per-card render expression. Each row that lands in a lane is
        /// interpreted through this template.
        item_template: RenderExpr,
        /// `rules:` arg from the DSL (FU-6). Driver applies each rule's
        /// predicate per card and merges matching `override` maps into
        /// the card's `ctx.flags`. Empty = no overrides.
        rules: Vec<holon_api::render_types::RuleSpec>,
        /// Column name used to bucket rows into lanes (e.g. `task_state`).
        lane_field: String,
        /// Title for the lane that collects rows whose `lane_field` is
        /// missing or empty.
        lane_label_default: String,
        /// Caller-preferred lane order. Lanes not listed are appended in
        /// lexicographic order — matches the static-path semantics.
        lane_order: Vec<String>,
        /// Per-card sort column inside a lane. Rows missing this column
        /// fall back to insertion order.
        sort_key: Option<SortKey>,
        /// Container-query allocation for this collection's subtree.
        space: Mutable<Option<AvailableSpace>>,
    },
    /// Static content — no driver, no signals.
    Static,
    /// Static collection with a layout variant (for snapshot consumers).
    StaticCollection { layout: CollectionVariant },
    /// Positional heterogeneous children with reactive space propagation.
    ///
    /// Unlike `Collection` (homogeneous rows + single item_template),
    /// each child has its own `RenderExpr` and `LayoutHint`. The driver
    /// watches `parent_space` and recomputes the Fixed/Flex partition,
    /// re-interpreting only children whose allocated space changed.
    ///
    /// Created by `columns()` Branch A when `available_space` is known.
    /// Falls back to `StaticCollection` for headless/snapshot consumers.
    PartitionedStatic {
        layout: CollectionVariant,
        /// Per-child render expression + layout hint (from Phase 1).
        children_config: Vec<(RenderExpr, LayoutHint)>,
        parent_space: Mutable<Option<AvailableSpace>>,
        gap: f32,
    },
}

impl ReactiveView {
    /// Create a view for a block (owns its watcher).
    pub fn new_block(
        block_id: EntityUri,
        data_source: Arc<dyn ReactiveRowProvider>,
        item_template: RenderExpr,
        initial_space: Option<AvailableSpace>,
    ) -> Self {
        Self {
            inner: ReactiveViewInner::Block {
                _block_id: block_id,
                data_source,
                item_template,
                space: Mutable::new(initial_space),
            },
            items: MutableVec::new(),
            notice: Mutable::new(None),
            driver_handle: Mutex::new(None),
            row_reads: Default::default(),
            partition_frame: Default::default(),
            row_wakes: Mutable::new(0),
            rows_since: Default::default(),
            size_owed: Default::default(),
            shell_slot: Default::default(),
            #[cfg(any(test, feature = "pbt"))]
            probe: Arc::new(DriverProbe::default()),
        }
    }

    /// Create a view for a collection (table/tree/list/outline/columns).
    pub fn new_collection(
        config: CollectionConfig,
        data_source: Arc<dyn ReactiveRowProvider>,
        initial_space: Option<AvailableSpace>,
        child_space_fn: Option<Arc<ChildSpaceFn>>,
    ) -> Self {
        let sort_key = config.sort_key;
        Self {
            inner: ReactiveViewInner::Collection {
                layout: config.layout,
                data_source,
                item_template: config.item_template,
                sort_key,
                space: Mutable::new(initial_space),
                child_space_fn,
                virtual_child: config.virtual_child,
                rules: config.rules,
                context_root_id: config.context_root_id,
            },
            items: MutableVec::new(),
            notice: Mutable::new(None),
            driver_handle: Mutex::new(None),
            row_reads: Default::default(),
            partition_frame: Default::default(),
            row_wakes: Mutable::new(0),
            rows_since: Default::default(),
            size_owed: Default::default(),
            shell_slot: Default::default(),
            #[cfg(any(test, feature = "pbt"))]
            probe: Arc::new(DriverProbe::default()),
        }
    }

    /// SignalVec of the collection's real `items` — the children to render.
    ///
    /// The stable "children to render" seam. The creation slot is injected
    /// upstream as a real row (streaming path: `AppendedRowsProvider`), so it
    /// arrives through `items` like any other row — there is no ViewModel-level
    /// suffix to chain.
    pub fn children_signal_vec(
        &self,
    ) -> std::pin::Pin<
        Box<dyn futures_signals::signal_vec::SignalVec<Item = Arc<ReactiveViewModel>> + Send>,
    > {
        Box::pin(self.items.signal_vec_cloned())
    }

    /// Eager snapshot of the collection's real `items` — the children to
    /// render.
    ///
    /// Used by initial-render sites that read the current children
    /// synchronously.
    pub fn children_snapshot(&self) -> Vec<Arc<ReactiveViewModel>> {
        self.items.lock_ref().iter().cloned().collect()
    }

    /// Handle to the container-query space `Mutable` for this view, if the
    /// variant supports it. Static variants have no space (they're
    /// interpretation-time snapshots).
    ///
    /// Used by the enclosing layout container (e.g. `columns` in Phase 3)
    /// to push refined partitioned space into child views when its own space
    /// changes.
    pub fn space_mutable(&self) -> Option<&Mutable<Option<AvailableSpace>>> {
        match &self.inner {
            ReactiveViewInner::Block { space, .. }
            | ReactiveViewInner::Collection { space, .. }
            | ReactiveViewInner::Grouped { space, .. } => Some(space),
            ReactiveViewInner::PartitionedStatic { parent_space, .. } => Some(parent_space),
            ReactiveViewInner::Static | ReactiveViewInner::StaticCollection { .. } => None,
        }
    }

    /// Update the container-query allocation for this view. Uses
    /// `Mutable::set_neq` so a no-op update is free at the signal level.
    pub fn set_space(&self, space: Option<AvailableSpace>) {
        if let Some(m) = self.space_mutable() {
            let same = m.get_cloned() == space;
            m.set_neq(space);
            // Rows that read the window size outside the space still owe it.
            if self
                .size_owed
                .swap(false, std::sync::atomic::Ordering::SeqCst)
                && same
            {
                self.row_wakes.replace_with(|w| *w + 1);
            }
        }
    }

    /// Create a partitioned static view for positional heterogeneous children.
    ///
    /// Each child has its own `RenderExpr` and `LayoutHint`. The driver watches
    /// `parent_space` and recomputes the partition on space changes.
    /// `initial_items` are the Phase 1 results (already correctly interpreted
    /// for the initial viewport).
    pub fn new_partitioned_static(
        initial_items: Vec<ReactiveViewModel>,
        children_config: Vec<(RenderExpr, LayoutHint)>,
        gap: f32,
        initial_space: Option<AvailableSpace>,
        layout: CollectionVariant,
    ) -> Self {
        let arced: Vec<Arc<ReactiveViewModel>> = initial_items.into_iter().map(Arc::new).collect();
        Self {
            inner: ReactiveViewInner::PartitionedStatic {
                layout,
                children_config,
                parent_space: Mutable::new(initial_space),
                gap,
            },
            items: MutableVec::new_with_values(arced),
            notice: Mutable::new(None),
            driver_handle: Mutex::new(None),
            row_reads: Default::default(),
            partition_frame: crate::reactive::current_frame(),
            row_wakes: Mutable::new(0),
            rows_since: Default::default(),
            size_owed: Default::default(),
            shell_slot: Default::default(),
            #[cfg(any(test, feature = "pbt"))]
            probe: Arc::new(DriverProbe::default()),
        }
    }

    /// Create a grouped view (board, future calendar, …) — partitioning is
    /// owned by ONE driver so cross-lane row movement is atomic from
    /// GPUI's render perspective.
    #[allow(clippy::too_many_arguments)]
    pub fn new_grouped(
        layout: CollectionVariant,
        data_source: Arc<dyn ReactiveRowProvider>,
        item_template: RenderExpr,
        lane_field: String,
        lane_label_default: String,
        lane_order: Vec<String>,
        sort_key: Option<SortKey>,
        initial_space: Option<AvailableSpace>,
        rules: Vec<holon_api::render_types::RuleSpec>,
    ) -> Self {
        Self {
            inner: ReactiveViewInner::Grouped {
                layout,
                data_source,
                item_template,
                rules,
                lane_field,
                lane_label_default,
                lane_order,
                sort_key,
                space: Mutable::new(initial_space),
            },
            items: MutableVec::new(),
            notice: Mutable::new(None),
            driver_handle: Mutex::new(None),
            row_reads: Default::default(),
            partition_frame: Default::default(),
            row_wakes: Mutable::new(0),
            rows_since: Default::default(),
            size_owed: Default::default(),
            shell_slot: Default::default(),
            #[cfg(any(test, feature = "pbt"))]
            probe: Arc::new(DriverProbe::default()),
        }
    }

    /// Create a static view (no driver, items populated once).
    pub fn new_static(items: Vec<ReactiveViewModel>) -> Self {
        let arced: Vec<Arc<ReactiveViewModel>> = items.into_iter().map(Arc::new).collect();
        Self {
            inner: ReactiveViewInner::Static,
            items: MutableVec::new_with_values(arced),
            notice: Mutable::new(None),
            driver_handle: Mutex::new(None),
            row_reads: Default::default(),
            partition_frame: Default::default(),
            row_wakes: Mutable::new(0),
            rows_since: Default::default(),
            size_owed: Default::default(),
            shell_slot: Default::default(),
            #[cfg(any(test, feature = "pbt"))]
            probe: Arc::new(DriverProbe::default()),
        }
    }

    /// Create a static view with a specific layout variant.
    pub fn new_static_with_layout(
        items: Vec<ReactiveViewModel>,
        layout: CollectionVariant,
    ) -> Self {
        let arced: Vec<Arc<ReactiveViewModel>> = items.into_iter().map(Arc::new).collect();
        Self {
            inner: ReactiveViewInner::StaticCollection { layout },
            items: MutableVec::new_with_values(arced),
            notice: Mutable::new(None),
            driver_handle: Mutex::new(None),
            row_reads: Default::default(),
            partition_frame: Default::default(),
            row_wakes: Mutable::new(0),
            rows_since: Default::default(),
            size_owed: Default::default(),
            shell_slot: Default::default(),
            #[cfg(any(test, feature = "pbt"))]
            probe: Arc::new(DriverProbe::default()),
        }
    }

    /// The collection layout variant, if this is a collection.
    pub fn layout(&self) -> Option<CollectionVariant> {
        match &self.inner {
            ReactiveViewInner::Collection { layout, .. }
            | ReactiveViewInner::Grouped { layout, .. }
            | ReactiveViewInner::StaticCollection { layout }
            | ReactiveViewInner::PartitionedStatic { layout, .. } => Some(layout.clone()),
            _ => None,
        }
    }

    /// Underlying row-set provider for streaming variants (`Block` /
    /// `Collection`). Returns `None` for static variants. Used by PBT
    /// invariants that walk the reactive tree to assert cache identity
    /// / arg variance of value-fn providers (`focus_chain`, `ops_of`,
    /// `chain_ops`).
    pub fn data_source(&self) -> Option<&Arc<dyn ReactiveRowProvider>> {
        match &self.inner {
            ReactiveViewInner::Block { data_source, .. }
            | ReactiveViewInner::Collection { data_source, .. } => Some(data_source),
            _ => None,
        }
    }

    /// Per-row template expression for streaming variants. Used together
    /// with `data_source()` to spot collections whose rows are produced
    /// by a given value function.
    pub fn item_template(&self) -> Option<&RenderExpr> {
        match &self.inner {
            ReactiveViewInner::Block { item_template, .. }
            | ReactiveViewInner::Collection { item_template, .. } => Some(item_template),
            _ => None,
        }
    }

    /// Stable identity for entity caching across structural rebuilds.
    ///
    /// When a block's interpreted tree is structurally rebuilt, a brand-new
    /// `Arc<ReactiveView>` is created but it wraps the same underlying
    /// `Arc<ReactiveRenderedRows>` (the block's data source) and the same
    /// item template. We derive the cache key from those — so a downstream
    /// consumer (`frontends/gpui/src/render/builders/mod.rs`) can reuse the
    /// same GPUI entity across rebuilds and preserve its `ListState`
    /// (scroll position, measured row heights).
    ///
    /// For the Static variant there's no data source; we fall back to the
    /// pointer of `items`, which is stable for static content.
    pub fn stable_cache_key(&self) -> u64 {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::Hash;
        use std::hash::Hasher;
        let mut h = DefaultHasher::new();
        // Include the layout variant so two collections that share a data
        // source + item_template but differ in variant (e.g. a `table_view`
        // and a `tree_view` on the same block, swapped via
        // `view_mode_switcher`) hash differently. Without this, the GPUI
        // entity cache returns the stale shell from the previous mode and
        // the user sees table-layout rows even after clicking "tree".
        // Regression-guarded by `layout_pbt.rs`'s shared-data_source
        // LiveBlock arm.
        format!("{:?}", self.layout()).hash(&mut h);
        match &self.inner {
            ReactiveViewInner::Block {
                data_source,
                item_template,
                ..
            }
            | ReactiveViewInner::Collection {
                data_source,
                item_template,
                ..
            } => {
                // `cache_identity()` — trait method. Stable for the
                // provider's lifetime; a concrete `ReactiveRenderedRows`
                // hashes its inner `ReactiveRowSet`, so two QRs wrapping
                // the same row set share identity (synthetic providers
                // define their own identity policy).
                data_source.cache_identity().hash(&mut h);
                format!("{:?}", item_template).hash(&mut h);
            }
            ReactiveViewInner::Grouped {
                data_source,
                item_template,
                lane_field,
                ..
            } => {
                data_source.cache_identity().hash(&mut h);
                format!("{:?}", item_template).hash(&mut h);
                lane_field.hash(&mut h);
            }
            ReactiveViewInner::PartitionedStatic {
                children_config, ..
            } => {
                for (expr, hint) in children_config {
                    format!("{:?}", expr).hash(&mut h);
                    format!("{:?}", hint).hash(&mut h);
                }
            }
            ReactiveViewInner::Static | ReactiveViewInner::StaticCollection { .. } => {
                (&self.items as *const _ as usize).hash(&mut h);
            }
        }
        h.finish()
    }

    /// The key of the shell that shows this list: two lists of one view with
    /// the same `stable_cache_key` get two shells. The first one keeps the
    /// `stable_cache_key` itself.
    pub fn shell_key(&self) -> u64 {
        use std::hash::Hash;
        use std::hash::Hasher;
        let key = self.stable_cache_key();
        match self.shell_slot.load(std::sync::atomic::Ordering::Relaxed) {
            0 => key,
            slot => {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                (key, slot).hash(&mut h);
                h.finish()
            }
        }
    }

    /// The rows a streaming list shows, as its provider names them.
    fn rows_identity(&self) -> Option<u64> {
        match &self.inner {
            ReactiveViewInner::Block { data_source, .. }
            | ReactiveViewInner::Collection { data_source, .. }
            | ReactiveViewInner::Grouped { data_source, .. } => Some(data_source.cache_identity()),
            ReactiveViewInner::Static
            | ReactiveViewInner::StaticCollection { .. }
            | ReactiveViewInner::PartitionedStatic { .. } => None,
        }
    }

    /// Whether `other` shows the same rows as `self` in the same way, for
    /// every value that is written into a list when its view is made. A list
    /// with a function that divides the width is never the same: functions
    /// cannot be compared.
    pub fn same_list_as(&self, other: &ReactiveView) -> bool {
        let same_rows = |a: &Arc<dyn ReactiveRowProvider>, b: &Arc<dyn ReactiveRowProvider>| {
            a.cache_identity() == b.cache_identity()
        };
        match (&self.inner, &other.inner) {
            (
                ReactiveViewInner::Block {
                    _block_id: block_a,
                    data_source: rows_a,
                    item_template: template_a,
                    space: _,
                },
                ReactiveViewInner::Block {
                    _block_id: block_b,
                    data_source: rows_b,
                    item_template: template_b,
                    space: _,
                },
            ) => block_a == block_b && same_rows(rows_a, rows_b) && template_a == template_b,
            (
                ReactiveViewInner::Collection {
                    layout: layout_a,
                    data_source: rows_a,
                    item_template: template_a,
                    sort_key: sort_a,
                    space: _,
                    child_space_fn: None,
                    virtual_child: new_line_a,
                    rules: rules_a,
                    context_root_id: root_a,
                },
                ReactiveViewInner::Collection {
                    layout: layout_b,
                    data_source: rows_b,
                    item_template: template_b,
                    sort_key: sort_b,
                    space: _,
                    child_space_fn: None,
                    virtual_child: new_line_b,
                    rules: rules_b,
                    context_root_id: root_b,
                },
            ) => {
                layout_a == layout_b
                    && same_rows(rows_a, rows_b)
                    && template_a == template_b
                    && sort_a == sort_b
                    && new_line_a == new_line_b
                    && rules_a == rules_b
                    && root_a == root_b
            }
            (
                ReactiveViewInner::Grouped {
                    layout: layout_a,
                    data_source: rows_a,
                    item_template: template_a,
                    rules: rules_a,
                    lane_field: field_a,
                    lane_label_default: unnamed_a,
                    lane_order: order_a,
                    sort_key: sort_a,
                    space: _,
                },
                ReactiveViewInner::Grouped {
                    layout: layout_b,
                    data_source: rows_b,
                    item_template: template_b,
                    rules: rules_b,
                    lane_field: field_b,
                    lane_label_default: unnamed_b,
                    lane_order: order_b,
                    sort_key: sort_b,
                    space: _,
                },
            ) => {
                layout_a == layout_b
                    && same_rows(rows_a, rows_b)
                    && template_a == template_b
                    && rules_a == rules_b
                    && field_a == field_b
                    && unnamed_a == unnamed_b
                    && order_a == order_b
                    && sort_a == sort_b
            }
            _ => false,
        }
    }

    /// Whether an input the rows read changed after the driver answered the
    /// last change.
    fn rows_outdated(&self, changes: &crate::reactive::ViewChanges) -> bool {
        changes
            .outdated_by(
                &self.row_reads.lock().unwrap(),
                self.rows_since.load(std::sync::atomic::Ordering::SeqCst),
            )
            .is_some()
    }

    fn is_running(&self) -> bool {
        self.driver_handle.lock().unwrap().is_some()
    }

    /// Start the streaming pipeline. Spawns the driver internally, stores
    /// AbortHandle. No-op for Static variant.
    pub fn start(
        &self,
        services: Arc<dyn crate::reactive::BuilderServices>,
        rt: &tokio::runtime::Handle,
    ) {
        if matches!(
            self.inner,
            ReactiveViewInner::Static | ReactiveViewInner::StaticCollection { .. }
        ) {
            tracing::debug!("[ReactiveView::start] skipped — static variant");
            return;
        }

        tracing::debug!(
            "[ReactiveView::start] starting driver, layout={:?}",
            self.layout()
        );

        // Stop any existing driver first
        self.stop();

        let view_changes = services.view_changes();
        let wakes: futures::future::BoxFuture<'static, ()> = match view_changes.clone() {
            Some(changes) => {
                self.rows_since
                    .store(changes.now(), std::sync::atomic::Ordering::SeqCst);
                let row_wakes = self.row_wakes.clone();
                let rows_since = self.rows_since.clone();
                let row_reads = self.row_reads.clone();
                let size_owed = self.size_owed.clone();
                let reads =
                    crate::reactive::ViewReads::new(changes.clone(), self.row_reads.clone());
                Box::pin(reads.wakes_after(changes.now()).for_each(move |n| {
                    if n > 0 {
                        let mut others = row_reads.lock().unwrap().clone();
                        others.remove(&crate::reactive::ViewInput::WindowSize);
                        let only_size = changes
                            .outdated_by(
                                &others,
                                rows_since.load(std::sync::atomic::Ordering::SeqCst),
                            )
                            .is_none();
                        // The driver makes its rows again for every change up
                        // to now.
                        rows_since.store(changes.now(), std::sync::atomic::Ordering::SeqCst);
                        if only_size {
                            size_owed.store(true, std::sync::atomic::Ordering::SeqCst);
                        } else {
                            row_wakes.replace_with(|w| *w + 1);
                        }
                    }
                    async {}
                }))
            }
            None => Box::pin(std::future::pending()),
        };
        let notice = self.create_notice_driver(services.clone());
        let mut driver = Box::pin(futures::future::join3(
            self.create_driver(services),
            notice,
            wakes,
        ));
        let partition_frame = match &self.inner {
            ReactiveViewInner::PartitionedStatic { .. } => Some(self.partition_frame.clone()),
            _ => None,
        };
        let row_reads = self.row_reads.clone();
        // A row's space comes from the list, whose own making read it and so
        // wakes the list's holder; the rows count it from now.
        let driver = futures::future::poll_fn(move |cx| {
            let frame = partition_frame
                .clone()
                .unwrap_or_else(|| crate::reactive::ReadFrame {
                    sinks: vec![row_reads.clone()],
                    space_at: view_changes.as_ref().map_or(0, |changes| changes.now()),
                });
            crate::reactive::reading_into(frame, || std::future::Future::poll(driver.as_mut(), cx))
        });
        let (abort_handle, abort_reg) = AbortHandle::new_pair();
        let abortable = futures::future::Abortable::new(driver, abort_reg);

        rt.spawn(async move {
            let _ = abortable.await; // Ok(()) on completion, Err on abort —
            // both fine
        });

        *self.driver_handle.lock().unwrap() = Some(abort_handle);
    }

    /// Stop the driver. Called on Drop, or explicitly before replacing.
    pub fn stop(&self) {
        if let Some(handle) = self.driver_handle.lock().unwrap().take() {
            handle.abort();
        }
    }

    /// Create the driver future for this view.
    fn create_driver(
        &self,
        services: Arc<dyn crate::reactive::BuilderServices>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        match &self.inner {
            ReactiveViewInner::Block {
                data_source,
                item_template,
                space,
                ..
            } => self.create_flat_driver(data_source, item_template, space, None, services),
            ReactiveViewInner::Collection {
                data_source,
                item_template,
                space,
                child_space_fn,
                layout,
                virtual_child,
                ..
            } => {
                // Advice weave (ADR 0022) is NOT wired here: it lives in the
                // session-level sidecar (`crate::advice_weaver`) that the pure
                // interpret path reads synchronously via
                // `BuilderServices::advice_children`, so it is observable on
                // the snapshot/MCP path — not only on this streaming driver.
                // See the static collection builders
                // (`shadow_builders::weave_advice`).
                let effective_source: Arc<dyn ReactiveRowProvider> = match virtual_child {
                    Some(slot) => Arc::new(AppendedRowsProvider::creation_slot(
                        data_source.clone(),
                        slot,
                        services.clone(),
                    )),
                    None => data_source.clone(),
                };
                let is_tree = layout.is_hierarchical();
                if is_tree {
                    self.create_tree_driver(&effective_source, item_template, space, services)
                } else {
                    self.create_flat_driver(
                        &effective_source,
                        item_template,
                        space,
                        child_space_fn.clone(),
                        services,
                    )
                }
            }
            ReactiveViewInner::PartitionedStatic {
                children_config,
                parent_space,
                gap,
                ..
            } => self.create_partitioned_driver(children_config, parent_space, *gap, services),
            ReactiveViewInner::Grouped {
                data_source,
                item_template,
                rules,
                lane_field,
                lane_label_default,
                lane_order,
                sort_key,
                space,
                ..
            } => self.create_grouped_driver(
                data_source,
                item_template,
                rules,
                lane_field,
                lane_label_default,
                lane_order,
                sort_key,
                space,
                services,
            ),
            ReactiveViewInner::Static | ReactiveViewInner::StaticCollection { .. } => {
                Box::pin(std::future::pending())
            }
        }
    }

    /// Keeps `notice` at what the source rows and the profiles say about the
    /// columns this view sorts by. It reads the source itself, so the creation
    /// slot is not judged.
    fn create_notice_driver(
        &self,
        services: Arc<dyn crate::reactive::BuilderServices>,
    ) -> futures::future::BoxFuture<'static, ()> {
        let (layout, source, sort_key, rules) = match &self.inner {
            ReactiveViewInner::Collection {
                layout,
                data_source,
                sort_key,
                rules,
                ..
            } => (layout, data_source.clone(), sort_key, rules.as_slice()),
            ReactiveViewInner::Grouped {
                layout,
                data_source,
                sort_key,
                ..
            } => (layout, data_source.clone(), sort_key, &[][..]),
            _ => return Box::pin(std::future::ready(())),
        };
        let mut columns: std::collections::BTreeSet<String> =
            sort_key.iter().map(|key| key.column.clone()).collect();
        if layout.is_hierarchical() {
            if sort_key.is_none() {
                columns.insert(SortKey::store_order().column);
            }
            let root = crate::row_pipeline::extract_root_sort_key(rules)
                .expect("the tree builder refuses a root sort key that names no column");
            columns.extend(root.map(|key| key.column));
        }
        if columns.is_empty() {
            return Box::pin(std::future::ready(()));
        }
        let report = DriverReport::register(&source, &services, "notice");
        let profiles = InputReport::register(
            &services.profile_signal(),
            &services,
            format!("profiles of {}", report.label("notice")),
        );
        let widget = layout.name().to_string();
        let query = source
            .query_text()
            .or_else(|| source.delivery().map(|d| d.label().to_string()));
        let notice = self.notice.clone();
        let rows = source.rows_signal_vec();
        let columns = Arc::new(Mutex::new(holon_api::render_eval::SortColumns::new(
            columns,
            Vec::new(),
            services.profile_signal().get_cloned(),
        )));
        let counted = columns.clone();
        let judge = move |profiles: Arc<holon_api::ProfileCache>| {
            let mut columns = columns.lock().unwrap();
            columns.set_profiles(profiles);
            let judged = crate::sort_notice::sort_notice(&widget, &columns, query.as_deref());
            let message = |node: &Option<Arc<ReactiveViewModel>>| {
                node.as_ref().and_then(|node| node.prop_str("message"))
            };
            if message(&judged) != message(&notice.lock_ref()) {
                notice.set(judged);
            }
        };
        Box::pin(async move {
            let judge = &judge;
            let profiles = &profiles;
            let rejudge = || {
                let mut pass = profiles.pass();
                pass.row(judge);
                pass.finish();
            };
            // Kept apart from the counted rows, so a profile change in the
            // middle of a batch judges the rows before it.
            let batch = Mutex::new(Vec::new());
            futures::future::join(
                report.drive_batches(
                    rows,
                    |diff| batch.lock().unwrap().push(diff),
                    || {
                        for diff in batch.lock().unwrap().drain(..) {
                            counted.lock().unwrap().apply(diff);
                        }
                        profiles.interpreting(judge);
                    },
                ),
                profiles.drive(&|| true, &rejudge),
            )
            .await;
        })
    }

    /// Tree/Outline driver: uses MutableTree for parent-child structural
    /// updates.
    ///
    /// **v1 limitation**: this driver reads the container-query `space`
    /// once at startup and does not re-interpret on space changes. Trees
    /// inside blocks will not adapt to viewport changes until the next
    /// structural rebuild. The flat driver is space-reactive; trees are a
    /// follow-up because their keyed incremental diff model is harder to
    /// combine with a space signal.
    fn create_tree_driver(
        &self,
        data_source: &Arc<dyn ReactiveRowProvider>,
        item_template: &RenderExpr,
        space: &Mutable<Option<AvailableSpace>>,
        services: Arc<dyn crate::reactive::BuilderServices>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        use holon_api::widget_spec::data_row_parent_id as extract_parent_id;

        use crate::mutable_tree::MutableTree;

        // `tree` and `key_index` need to be reachable from both the data
        // driver and the focus driver (added below); wrap in Arc<Mutex<_>> so
        // both drivers can mutate. `row_map` is new — it mirrors the rows
        // currently in the tree so the focus driver can re-interpret affected
        // rows without going back to the backend.
        let tree = Arc::new(Mutex::new(MutableTree::new(self.items.clone())));
        let key_index: Arc<Mutex<Vec<holon_api::RowKey>>> = Arc::new(Mutex::new(Vec::new()));
        let row_map: Arc<Mutex<HashMap<holon_api::RowKey, Arc<holon_api::widget_spec::DataRow>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        // Capture the focus signal before `services` is moved into the
        // interpret closures below.
        let focus_mutable = services.focused_block_mutable();
        let report = DriverReport::register(data_source, &services, "tree");
        let focus_report = focus_mutable.as_ref().map(|m| {
            Arc::new(InputReport::register(
                m,
                &services,
                format!("focus of {}", report.label("tree")),
            ))
        });
        let tmpl = item_template.clone();
        let space_handle = space.clone();

        let config_sort_key: Option<SortKey> = match &self.inner {
            ReactiveViewInner::Collection { sort_key, .. } => sort_key.clone(),
            _ => None,
        };
        let config_rules: Vec<holon_api::render_types::RuleSpec> = match &self.inner {
            ReactiveViewInner::Collection { rules, .. } => rules.clone(),
            _ => Vec::new(),
        };
        let root_sort_key = crate::row_pipeline::extract_root_sort_key(&config_rules)
            .expect("the tree builder refuses a root sort key that names no column");
        let config_context_root: Option<String> = match &self.inner {
            ReactiveViewInner::Collection {
                context_root_id, ..
            } => context_root_id.clone(),
            _ => None,
        };

        let node_interpret_fn: InterpretFn = {
            let svc = services.clone();
            let space = space_handle.clone();
            let ds = data_source.clone();
            let fast_widget = match item_template {
                RenderExpr::FunctionCall { name, .. }
                    if crate::render_interpreter::is_props_only_widget(name) =>
                {
                    Some(name.clone())
                }
                _ => None,
            };
            Arc::new(move |expr, data| {
                let parent_space = space.get_cloned();
                if let Some(fast_widget) = fast_widget.as_ref() {
                    return crate::render_interpreter::resolve_props(
                        fast_widget,
                        expr,
                        data,
                        svc.as_ref(),
                        parent_space,
                    );
                }
                let handle =
                    holon_api::data_row_entity_uri(data).and_then(|uri| ds.row_mutable(&uri));
                let ctx = row_render_context(data.clone(), handle, svc.as_ref(), parent_space);
                svc.interpret(expr, &ctx).props_update()
            })
        };

        // Interprets a row at a known tree depth. Injects the same `level` /
        // `depth` / `is_context_root` positional keys as the static tree path
        // so rules like `eq("level", 0)` and `eq("is_context_root", 1)` fire
        // on the streaming path too; the returned
        // override map is threaded into the TreeItem wrapper by MutableTree.
        // The virtual creation-slot row skips rules to mirror the static
        // path, which appends the slot after rule evaluation.
        // `occurrence` rides in as node metadata (ADR 0015 rule 4), NOT in the
        // id string — it is the display coordinate the row's identity key
        // carries, stamped onto the node so GPUI can suffix its per-row keys.
        // `Canonical` for every real row.
        let interpret_unrecorded: Arc<InterpretRowFn> = {
            let svc = services.clone();
            let space = space_handle.clone();
            let nif = node_interpret_fn;
            let ds = data_source.clone();
            let rules = config_rules;
            let context_root = config_context_root;
            let advice_tmpl = advice_readonly_template();
            let slot_tmpl = creation_affordance_template();
            Arc::new(
                move |row: Arc<holon_api::widget_spec::DataRow>,
                      depth: usize,
                      occurrence: holon_api::Occurrence| {
                    // The row's identity is resolved before ANY consumer reads
                    // the column: the origin reader, the row-mutability handle
                    // and the item template all read it, and a value that names
                    // no entity is answered here — once, with the one node the
                    // row renders as.
                    if let holon_api::RowId::Unusable(refusal) = holon_api::row_id_of(&row) {
                        let mut node = <ReactiveViewModel as crate::render_interpreter::WithEntity>::refused_row(&refusal);
                        node.interpret_fn = Some(nif.clone());
                        node.occurrence = occurrence;
                        return (Arc::new(node), HashMap::new());
                    }
                    let parent_space = space.get_cloned();
                    let handle =
                        holon_api::data_row_entity_uri(&row).and_then(|uri| ds.row_mutable(&uri));
                    let ctx = row_render_context(row.clone(), handle, svc.as_ref(), parent_space);
                    let is_virtual =
                        crate::row_origin::RowOrigin::from_row(&row).is_creation_placeholder();
                    // A woven advice row (ADR 0022) rides `Occurrence::Placed`
                    // in its identity key. It renders READ-ONLY (ADR 0021 v1) —
                    // the dismiss/click template, never the collection's
                    // editable `item_template` — and skips rules (like the
                    // virtual slot).
                    let is_advice = occurrence != holon_api::Occurrence::Canonical;
                    let slot_is_editing = is_virtual && caret_is_on_row(&row, svc.as_ref());
                    let template = if is_advice {
                        &advice_tmpl
                    } else if is_virtual && !slot_is_editing {
                        &slot_tmpl
                    } else {
                        &tmpl
                    };
                    // The slot skips rules even while it holds the caret: the
                    // positional level-0 rule would hand it `role:
                    // "page_title"`, whose variant outranks `editing` and has
                    // no editor.
                    let active_rules: &[holon_api::render_types::RuleSpec] =
                        if is_virtual || is_advice { &[] } else { &rules };
                    let is_context_root = context_root.as_deref().is_some_and(|cid| {
                        // ALLOW(raw_row_id_column): key — equality against the
                        // collection's `context_root` id; compared as text
                        row.get("id")
                            .and_then(|v| v.as_string())
                            .is_some_and(|rid| rid == cid)
                    });
                    let positional = HashMap::from([
                        ("level".to_string(), holon_api::Value::Integer(depth as i64)),
                        ("depth".to_string(), holon_api::Value::Integer(depth as i64)),
                        (
                            "is_context_root".to_string(),
                            holon_api::Value::Integer(is_context_root as i64),
                        ),
                    ]);
                    let svc_for_interpret = svc.clone();
                    let (mut node, overrides) =
                        crate::row_pipeline::apply_rules_and_interpret_with_ctx(
                            ctx,
                            template,
                            active_rules,
                            &row,
                            positional,
                            move |expr, c| svc_for_interpret.interpret(expr, c),
                        );
                    node.interpret_fn = Some(nif.clone());
                    node.occurrence = occurrence;
                    let overrides = if is_virtual {
                        creation_slot_chrome()
                    } else {
                        overrides
                    };
                    (Arc::new(node), overrides)
                },
            )
        };
        let interpret_row: Arc<InterpretRowFn> = match &focus_report {
            Some(focus_report) => {
                let focus_report = focus_report.clone();
                let interpret_unrecorded = interpret_unrecorded.clone();
                Arc::new(move |row, depth, occurrence| {
                    focus_report.interpreting(|_| interpret_unrecorded(row, depth, occurrence))
                })
            }
            None => interpret_unrecorded.clone(),
        };

        // Depth computed the same way `MutableTree::insert` resolves
        // parenthood: walk stated parents while they are present in the
        // rowset. Bounded so a transient parent cycle can't hang the driver.
        // A stated parent always references a CANONICAL row (a display-placed
        // occurrence is never itself a parent target), so parent lookups key
        // the canonical occurrence.
        fn rowset_depth(
            row_map: &HashMap<holon_api::RowKey, Arc<holon_api::widget_spec::DataRow>>,
            row: &holon_api::widget_spec::DataRow,
        ) -> usize {
            let mut depth = 0usize;
            let mut cur = holon_api::widget_spec::data_row_parent_id(row);
            while depth <= row_map.len() {
                let parent_key = cur
                    .as_ref()
                    .map(|p| (p.clone(), holon_api::Occurrence::Canonical));
                match parent_key.and_then(|k| row_map.get(&k)) {
                    Some(parent_row) => {
                        depth += 1;
                        cur = holon_api::widget_spec::data_row_parent_id(parent_row);
                    }
                    None => break,
                }
            }
            // WP-F projection assertion (free — the loop above already counts
            // the walk): a chain longer than the rowset can only repeat a row,
            // i.e. a parent CYCLE. Previously this was swallowed by the `depth
            // <= len` bound and returned a bogus depth. The self-parented
            // `sentinel:no_parent` FK anchor never reaches this projection
            // (filtered from the `block` matview), so it cannot trip a false
            // cycle. This closure returns `usize` with no `Result` on the path
            // → per the fail-loud directive a `panic!` is used.
            if depth > row_map.len() {
                panic!(
                    "{}",
                    holon_api::ProjectionInvariantViolated {
                        detail: format!(
                            "rowset depth walk for row {:?} exceeded the {}-row set — parent cycle",
                            holon_api::widget_spec::data_row_parent_id(row),
                            row_map.len()
                        ),
                    }
                );
            }
            depth
        }

        let sort_key = config_sort_key.unwrap_or_else(SortKey::store_order);
        let get_sort_key: Arc<GetTreeRank> = Arc::new(move |row, depth| {
            let root_rank = root_sort_key
                .as_ref()
                .filter(|_| depth == 0)
                .map(|root_sort_key| root_sort_key.rank(row));
            (root_rank, sort_key.rank(row))
        });

        let data_driver = {
            let tree = tree.clone();
            let key_index = key_index.clone();
            let row_map = row_map.clone();
            let interpret_row = interpret_row.clone();
            let get_sort_key = get_sort_key.clone();
            let ds_probe = data_source.clone();
            // Second handle for the settle-boundary probe below: `apply_one`
            // takes ownership of `row_map`.
            let row_map_probe = row_map.clone();
            #[cfg(any(test, feature = "pbt"))]
            let probe = self.probe.clone();
            #[cfg(any(test, feature = "pbt"))]
            let probe_settle = probe.clone();
            let diff_stream = report.events(data_source.keyed_rows_signal_vec());
            async move {
                use futures::FutureExt as _;
                use futures::StreamExt as _;
                futures::pin_mut!(diff_stream);
                let mut apply_one = move |diff: VecDiff<(
                    holon_api::RowKey,
                    Arc<holon_api::widget_spec::DataRow>,
                )>| {
                    #[cfg(any(test, feature = "pbt"))]
                    if probe
                        .suppress_next_diffs
                        .load(std::sync::atomic::Ordering::Relaxed)
                        > 0
                    {
                        probe
                            .suppress_next_diffs
                            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                        return;
                    }
                    let mut tree = tree.lock().unwrap();
                    let mut key_index = key_index.lock().unwrap();
                    let mut row_map = row_map.lock().unwrap();
                    // Adopted orphans changed depth, so their interpreted
                    // widgets (depth-dependent rule outcomes baked in) are
                    // stale — re-interpret them at their post-adoption depth.
                    // A row's stated parent is always canonical (see
                    // `rowset_depth`).
                    let parent_key = |row: &holon_api::widget_spec::DataRow| {
                        extract_parent_id(row).map(|p| (p, holon_api::Occurrence::Canonical))
                    };
                    let reinterpret_adopted =
                        |tree: &mut MutableTree<TreeRank>,
                         row_map: &HashMap<
                            holon_api::RowKey,
                            Arc<holon_api::widget_spec::DataRow>,
                        >,
                         adopted: Vec<holon_api::RowKey>,
                         interpret_row: &InterpretRowFn,
                         get_sort_key: &GetTreeRank| {
                            for id in adopted {
                                let Some(row) = row_map.get(&id).cloned() else {
                                    continue;
                                };
                                let parent = parent_key(&row);
                                let depth = rowset_depth(row_map, &row);
                                let sk = get_sort_key(&row, depth);
                                let (w, ov) = interpret_row(row, depth, id.1.clone());
                                tree.update(&id, parent, sk, w, ov);
                            }
                        };
                    // `tree.remove` evicts the node's whole subtree, but
                    // upstream only dropped the one key — the survivors are
                    // still live in `row_map`/`key_index`. Re-insert them (DFS
                    // order, so parents land before children); each becomes a
                    // root until its own parent reappears, at which point
                    // `adopt_orphans` re-attaches it. Skipping this desyncs
                    // `key_index` from upstream indices and strands the
                    // survivors for `tree.update` to trip over.
                    let reinstate_evicted =
                        |tree: &mut MutableTree<TreeRank>,
                         row_map: &HashMap<
                            holon_api::RowKey,
                            Arc<holon_api::widget_spec::DataRow>,
                        >,
                         evicted: Vec<holon_api::RowKey>,
                         interpret_row: &InterpretRowFn,
                         get_sort_key: &GetTreeRank| {
                            for id in evicted {
                                let row = row_map
                            .get(&id)
                            .unwrap_or_else(|| {
                                panic!(
                                    "tree evicted {id:?} as a descendant of a removed node, but \
                                     it is absent from row_map — the driver's row_map and the \
                                     tree have diverged"
                                )
                            })
                            .clone();
                                let parent = parent_key(&row);
                                let depth = rowset_depth(row_map, &row);
                                let sk = get_sort_key(&row, depth);
                                let (w, ov) = interpret_row(row, depth, id.1.clone());
                                let adopted = tree.insert(id, parent, sk, w, ov);
                                for aid in adopted {
                                    let arow = row_map
                                    .get(&aid)
                                    .unwrap_or_else(|| {
                                        panic!(
                                            "reinstated node adopted {aid:?}, which is absent from \
                                         row_map — the driver's row_map and the tree have diverged"
                                        )
                                    })
                                    .clone();
                                    let aparent = parent_key(&arow);
                                    let adepth = rowset_depth(row_map, &arow);
                                    let ask = get_sort_key(&arow, adepth);
                                    let (aw, aov) = interpret_row(arow, adepth, aid.1.clone());
                                    tree.update(&aid, aparent, ask, aw, aov);
                                }
                            }
                        };
                    let diff_label = match &diff {
                        VecDiff::Replace { values } => format!("Replace({} rows)", values.len()),
                        VecDiff::InsertAt { index, value } => {
                            format!("InsertAt({index}, {})", value.0.0)
                        }
                        VecDiff::UpdateAt { index, value } => {
                            format!("UpdateAt({index}, {})", value.0.0)
                        }
                        VecDiff::RemoveAt { index } => format!("RemoveAt({index})"),
                        VecDiff::Push { value } => format!("Push({})", value.0.0),
                        VecDiff::Pop {} => "Pop".to_string(),
                        VecDiff::Clear {} => "Clear".to_string(),
                        VecDiff::Move {
                            old_index,
                            new_index,
                        } => {
                            format!("Move({old_index} -> {new_index})")
                        }
                    };
                    match diff {
                        VecDiff::Replace { values } => {
                            row_map.clear();
                            *key_index = values.iter().map(|(k, _)| k.clone()).collect();
                            // Fill row_map first: rowset_depth needs the FULL
                            // rowset to resolve parent chains regardless of row
                            // arrival order within the batch.
                            for (k, row) in &values {
                                row_map.insert(k.clone(), row.clone());
                            }
                            let entries: Vec<_> = values
                                .into_iter()
                                .map(|(k, row)| {
                                    let parent = parent_key(&row);
                                    let depth = rowset_depth(&row_map, &row);
                                    let sk = get_sort_key(&row, depth);
                                    let (w, ov) = interpret_row(row, depth, k.1.clone());
                                    (k, parent, sk, w, ov)
                                })
                                .collect();
                            tree.rebuild(entries);
                        }
                        VecDiff::InsertAt {
                            index,
                            value: (key, row),
                        } => {
                            row_map.insert(key.clone(), row.clone());
                            key_index.insert(index, key.clone());
                            let parent = parent_key(&row);
                            let depth = rowset_depth(&row_map, &row);
                            let sk = get_sort_key(&row, depth);
                            let (w, ov) = interpret_row(row, depth, key.1.clone());
                            let adopted = tree.insert(key, parent, sk, w, ov);
                            reinterpret_adopted(
                                &mut tree,
                                &row_map,
                                adopted,
                                interpret_row.as_ref(),
                                get_sort_key.as_ref(),
                            );
                        }
                        VecDiff::UpdateAt {
                            index: _,
                            value: (key, row),
                        } => {
                            row_map.insert(key.clone(), row.clone());
                            let parent = parent_key(&row);
                            let depth = rowset_depth(&row_map, &row);
                            let sk = get_sort_key(&row, depth);
                            let (w, ov) = interpret_row(row, depth, key.1.clone());
                            tree.update(&key, parent, sk, w, ov);
                        }
                        VecDiff::RemoveAt { index } => {
                            let key = key_index.remove(index);
                            row_map.remove(&key);
                            let evicted = tree.remove(&key);
                            reinstate_evicted(
                                &mut tree,
                                &row_map,
                                evicted,
                                interpret_row.as_ref(),
                                get_sort_key.as_ref(),
                            );
                        }
                        VecDiff::Push { value: (key, row) } => {
                            row_map.insert(key.clone(), row.clone());
                            key_index.push(key.clone());
                            let parent = parent_key(&row);
                            let depth = rowset_depth(&row_map, &row);
                            let sk = get_sort_key(&row, depth);
                            let (w, ov) = interpret_row(row, depth, key.1.clone());
                            let adopted = tree.insert(key, parent, sk, w, ov);
                            reinterpret_adopted(
                                &mut tree,
                                &row_map,
                                adopted,
                                interpret_row.as_ref(),
                                get_sort_key.as_ref(),
                            );
                        }
                        VecDiff::Pop {} => {
                            if let Some(key) = key_index.pop() {
                                row_map.remove(&key);
                                let evicted = tree.remove(&key);
                                reinstate_evicted(
                                    &mut tree,
                                    &row_map,
                                    evicted,
                                    interpret_row.as_ref(),
                                    get_sort_key.as_ref(),
                                );
                            }
                        }
                        VecDiff::Clear {} => {
                            key_index.clear();
                            row_map.clear();
                            tree.rebuild(vec![]);
                        }
                        VecDiff::Move { .. } => {}
                    }
                    // The tree renders exactly the rows the driver holds: both
                    // are maintained under this one lock scope, so they must
                    // agree at every diff boundary. A divergence is the
                    // dropped-row bug — a row the panel was given that renders
                    // no node — and recording it here names the diff that
                    // caused it.
                    if crate::reactive::tree_desync::enabled() {
                        let tree_ids: std::collections::HashSet<EntityUri> =
                            tree.flat_ids().into_iter().map(|k| k.0).collect();
                        let row_ids: std::collections::HashSet<EntityUri> =
                            row_map.keys().map(|k| k.0.clone()).collect();
                        if tree_ids != row_ids {
                            crate::reactive::tree_desync::record(
                                &diff_label,
                                "row_map",
                                "tree",
                                &row_ids,
                                &tree_ids,
                            );
                        }
                    }
                };

                // Provider vs `row_map` is a CONVERGENCE contract, not a
                // per-diff one: the provider snapshot flips to the new page in
                // one step while `row_map` catches up one `VecDiff` at a time,
                // so during a multi-row drain they necessarily disagree.
                // Judging it per diff produced 300+ ERRORs per page navigation
                // whose divergence drained monotonically to zero — noise that
                // trains readers to ignore a probe that exists to catch a real
                // dropped row. Evaluate it once the ready backlog is empty
                // instead.
                //
                // Diffs are applied in exactly the arrival order they always
                // were; only WHEN this probe runs changed.
                while let Some(event) = diff_stream.next().await {
                    event.into_iter().for_each(&mut apply_one);
                    // Drain everything already queued before judging. The inner
                    // poll uses a noop waker, but the loop always returns to
                    // the awaited `next()` above, which re-registers the real
                    // one — so no wakeup is lost.
                    while let Some(Some(queued)) = diff_stream.next().now_or_never() {
                        queued.into_iter().for_each(&mut apply_one);
                    }

                    if crate::reactive::tree_desync::enabled() {
                        // The provider is the driver's only source of rows, so
                        // a row it holds that never reached `row_map` — once
                        // the backlog is empty — is a delivery gap in the
                        // signal-vec subscription, a different culprit from a
                        // tree that lost a row it was given.
                        let sample = || {
                            let row_ids: std::collections::HashSet<EntityUri> = row_map_probe
                                .lock()
                                .unwrap()
                                .keys()
                                .map(|k| k.0.clone())
                                .collect();
                            let provider_ids: std::collections::HashSet<EntityUri> = ds_probe
                                .rows_snapshot()
                                .iter()
                                .filter_map(|r| holon_api::data_row_entity_uri(r))
                                .collect();
                            (provider_ids != row_ids).then_some((provider_ids, row_ids))
                        };

                        // CONFIRM before recording. A write can land between
                        // the drain ending and the sample above, which leaves
                        // the provider legitimately ahead of `row_map` — the
                        // diff for it is queued, not lost. Draining again and
                        // re-sampling absorbs exactly that case, so the window
                        // in which a concurrent write can fake a divergence
                        // shrinks to the second sample. A divergence that
                        // survives both passes is the real dropped-row bug this
                        // probe exists for.
                        let divergence = match sample() {
                            None => None,
                            Some(_) => {
                                while let Some(Some(queued)) = diff_stream.next().now_or_never() {
                                    queued.into_iter().for_each(&mut apply_one);
                                }
                                sample()
                            }
                        };

                        if let Some((provider_ids, row_ids)) = divergence {
                            crate::reactive::tree_desync::record(
                                "settle",
                                "provider",
                                "row_map",
                                &provider_ids,
                                &row_ids,
                            );
                            #[cfg(any(test, feature = "pbt"))]
                            probe_settle
                                .desync_records
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                    let whole = report.drained_through(|| {
                        while let Some(Some(queued)) = diff_stream.next().now_or_never() {
                            queued.into_iter().for_each(&mut apply_one);
                        }
                    });
                    if let Some(delivered) = whole {
                        report.applied(delivered);
                    }
                }
            }
        };

        // `pick_active_variant` reads `is_focused` at interpret time, so a row
        // that gains or loses the focus is re-interpreted.
        let focus_driver: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> =
            match focus_mutable {
                Some(m) => {
                    use futures_signals::signal::SignalExt;
                    let focus_report = focus_report.expect("registered with the focus mutable");
                    let tree = tree.clone();
                    let row_map = row_map.clone();
                    let interpret_unrecorded = interpret_unrecorded.clone();
                    let get_sort_key = get_sort_key.clone();
                    Box::pin(m.signal_ref(|_| ()).for_each(move |()| {
                        let mut pass = focus_report.pass();
                        // Focus flips only the CANONICAL occurrence of a block.
                        let affected: Vec<holon_api::RowKey> = match pass.flipped() {
                            Some(blocks) => blocks
                                .into_iter()
                                .map(|uri| (uri, holon_api::Occurrence::Canonical))
                                .collect(),
                            None => row_map.lock().unwrap().keys().cloned().collect(),
                        };
                        {
                            // The row_map lock is released before the tree lock
                            // is taken (the data driver takes tree, then
                            // row_map).
                            let updates: Vec<crate::mutable_tree::TreeEntry<TreeRank>> = {
                                let rm = row_map.lock().unwrap();
                                affected
                                    .iter()
                                    .filter_map(|key| {
                                        rm.get(key).cloned().map(|row| {
                                            let parent = extract_parent_id(&row)
                                                .map(|p| (p, holon_api::Occurrence::Canonical));
                                            let depth = rowset_depth(&rm, &row);
                                            let sk = get_sort_key(&row, depth);
                                            let (w, ov) = pass.row(|_| {
                                                interpret_unrecorded(row, depth, key.1.clone())
                                            });
                                            (key.clone(), parent, sk, w, ov)
                                        })
                                    })
                                    .collect()
                            };
                            if !updates.is_empty() {
                                let mut t = tree.lock().unwrap();
                                for (id, parent, sk, w, ov) in updates {
                                    t.update(&id, parent, sk, w, ov);
                                }
                            }
                        }
                        pass.finish();
                        async {}
                    }))
                }
                None => Box::pin(std::future::pending()),
            };

        // A change of a view input the rows read, or of the list's space,
        // makes every row again, as one change of the list.
        let view_driver = {
            use futures_signals::signal::SignalExt;
            let tree = tree.clone();
            let row_map = row_map.clone();
            let interpret_unrecorded = interpret_unrecorded.clone();
            let get_sort_key = get_sort_key.clone();
            let mut shown = (self.row_wakes.get(), space.get_cloned());
            futures_signals::map_ref! {
                let wakes = self.row_wakes.signal(),
                let space = space.signal_cloned() => (*wakes, *space)
            }
            .for_each(move |now| {
                if now != shown {
                    shown = now;
                    let updates: Vec<crate::mutable_tree::TreeEntry<TreeRank>> = {
                        let rm = row_map.lock().unwrap();
                        rm.iter()
                            .map(|(key, row)| {
                                let parent = extract_parent_id(row)
                                    .map(|p| (p, holon_api::Occurrence::Canonical));
                                let depth = rowset_depth(&rm, row);
                                let sk = get_sort_key(row, depth);
                                let (w, ov) =
                                    interpret_unrecorded(row.clone(), depth, key.1.clone());
                                (key.clone(), parent, sk, w, ov)
                            })
                            .collect()
                    };
                    tree.lock().unwrap().update_all(updates);
                }
                async {}
            })
        };

        Box::pin(async move {
            futures::future::join3(data_driver, focus_driver, view_driver).await;
        })
    }

    /// Flat collection driver: Table/List/Columns.
    ///
    /// Handles fine-grained VecDiff events from the data source incrementally
    /// (UpdateAt → set_cloned, InsertAt → insert_cloned, etc.) instead of
    /// rebuilding the entire MutableVec on every CDC change.
    ///
    /// A write of one of its [`RowInputs`] re-interprets every row.
    ///
    /// With `sort_key`, incremental insert/remove/update falls back to a
    /// full rebuild since the sort position may change.
    fn create_flat_driver(
        &self,
        data_source: &Arc<dyn ReactiveRowProvider>,
        item_template: &RenderExpr,
        space: &Mutable<Option<AvailableSpace>>,
        child_space_fn: Option<Arc<ChildSpaceFn>>,
        services: Arc<dyn crate::reactive::BuilderServices>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        let sort_key = match &self.inner {
            ReactiveViewInner::Collection { sort_key, .. } => sort_key.clone(),
            _ => None,
        };
        let config_rules: Vec<holon_api::render_types::RuleSpec> = match &self.inner {
            ReactiveViewInner::Collection { rules, .. } => rules.clone(),
            _ => Vec::new(),
        };
        let has_sort = sort_key.is_some();
        let report = DriverReport::register(data_source, &services, "flat");
        let inputs = Arc::new(RowInputs::register(
            space,
            &self.row_wakes,
            &services,
            &report.label("flat"),
        ));

        let target = self.items.clone();
        let space_handle = space.clone();

        // Shared entries for the two concurrent drivers. Keyed by the widened
        // `RowKey`; the tie-break in `full_rebuild` compares the whole key. The
        // flat driver renders canonical rows only (display placement targets
        // the tree path first), so nodes keep the default `Canonical`
        // occurrence.
        let entries: RowEntries = Arc::new(Mutex::new(Vec::new()));

        // Self-interpretation closure: captures services + space, recomputes
        // props from (expr, data) without creating a fresh ReactiveViewModel.
        //
        // For props_only widgets (text, badge, icon, etc.) we take a fast path
        // that resolves args and extracts props directly, bypassing the full
        // `services.interpret()` pipeline.
        let node_interpret_fn: InterpretFn = {
            let svc = services.clone();
            let space = space_handle.clone();
            let ds = data_source.clone();
            Arc::new(move |expr, data| {
                let parent_space = space.get_cloned();
                let fast_widget = match expr {
                    RenderExpr::FunctionCall { name, .. }
                        if crate::render_interpreter::is_props_only_widget(name) =>
                    {
                        Some(name)
                    }
                    _ => None,
                };
                if let Some(fast_widget) = fast_widget {
                    return crate::render_interpreter::resolve_props(
                        fast_widget,
                        expr,
                        data,
                        svc.as_ref(),
                        parent_space,
                    );
                }
                let handle =
                    holon_api::data_row_entity_uri(data).and_then(|uri| ds.row_mutable(&uri));
                let ctx = row_render_context(data.clone(), handle, svc.as_ref(), parent_space);
                svc.interpret(expr, &ctx).props_update()
            })
        };

        // Helper: interpret a row and attach the self-interpretation closure.
        // Each interpreted node also carries its source row in `data` so
        // downstream renderers (e.g. the GPUI board's per-card lane lookup)
        // can read row columns without going back through context. Builders
        // that don't read `data` are unaffected — `with_entity` just sets a
        // ReadOnlyMutable cell that's never observed.
        let advice_tmpl = advice_readonly_template();
        let interpret_and_attach = {
            let svc = services.clone();
            let nif = node_interpret_fn;
            let ds = data_source.clone();
            let rules = config_rules;
            let advice_tmpl = advice_tmpl.clone();
            let shown = target.clone();
            move |tmpl: &RenderExpr,
                  row: Arc<holon_api::widget_spec::DataRow>,
                  child_space: Option<AvailableSpace>,
                  occurrence: holon_api::Occurrence|
                  -> Arc<ReactiveViewModel> {
                // See the tree driver: the classification answers for the row
                // before any consumer reads its `id` column.
                if let holon_api::RowId::Unusable(refusal) = holon_api::row_id_of(&row) {
                    let mut node =
                        <ReactiveViewModel as crate::render_interpreter::WithEntity>::refused_row(
                            &refusal,
                        );
                    node.interpret_fn = Some(nif.clone());
                    node.occurrence = occurrence;
                    return Arc::new(node);
                }
                let handle =
                    holon_api::data_row_entity_uri(&row).and_then(|uri| ds.row_mutable(&uri));
                let ctx = row_render_context(row.clone(), handle, svc.as_ref(), child_space);
                // A woven advice row (`Occurrence::Placed`) renders READ-ONLY
                // (ADR 0021/0022): the dismiss/click template, never the
                // collection's editable `item_template`, and skips rules.
                let is_advice = occurrence != holon_api::Occurrence::Canonical;
                let template = if is_advice { &advice_tmpl } else { tmpl };
                let active_rules: &[holon_api::render_types::RuleSpec] =
                    if is_advice { &[] } else { &rules };
                // FU-6: rules: per-row. Streaming has no count/is_last so the
                // positional context is empty (column-only predicates fire).
                let positional = std::collections::HashMap::new();
                let svc_for_interpret = svc.clone();
                let (mut node, _) = crate::row_pipeline::apply_rules_and_interpret_with_ctx(
                    ctx,
                    template,
                    active_rules,
                    &row,
                    positional,
                    move |expr, c| svc_for_interpret.interpret(expr, c),
                );
                node.interpret_fn = Some(nif.clone());
                node.occurrence = occurrence;
                // The row shown now, not the one at the start of this making.
                let old = node.row_id().and_then(|id| {
                    shown
                        .lock_ref()
                        .iter()
                        .find(|o| o.row_id() == Some(id.clone()) && o.occurrence == node.occurrence)
                        .cloned()
                });
                if let Some(old) = old {
                    take_over_lists(&old, &mut node, svc.as_ref());
                }
                let node = Arc::new(node);
                // An item template may itself contain a collection (the
                // integration row's `ops_of` cluster). `start_reactive_views`
                // walked the tree once, before this row existed, so nothing
                // else will ever start this item's own drivers — it would build
                // the collection node and leave it permanently empty.
                start_reactive_views(&node, &svc, &svc.runtime_handle());
                node
            }
        };

        // Full rebuild: interpret every entry in DISPLAY order and replace
        // target.
        //
        // `entries` is the index-addressed mirror of the upstream
        // `keyed_rows_signal_vec` — a `VecDiff`'s `index` addresses it directly
        // — so the display sort runs on a COPY. Sorting `entries` itself
        // permuted it away from upstream's order, and the next `UpdateAt {
        // index }` then wrote its row over an unrelated entry: that entry
        // vanished and the updated one rendered twice (dogfood 2026-08-20, the
        // journals feed showing one day as two adjacent sections).
        let full_rebuild = {
            let entries = entries.clone();
            let sort_key = sort_key.clone();
            let target = target.clone();
            let tmpl = item_template.clone();
            let inputs = inputs.clone();
            let csf = child_space_fn.clone();
            let interpret = interpret_and_attach.clone();
            Arc::new(move || {
                let mut ordered = entries.lock().unwrap().clone();
                if let Some(sort_key) = &sort_key {
                    ordered.sort_by_cached_key(|(key, row)| (sort_key.rank(row), key.clone()));
                }
                let mut pass = inputs.pass();
                let items: Vec<Arc<ReactiveViewModel>> = ordered
                    .iter()
                    .map(|(k, row)| {
                        pass.row(|parent_space| {
                            let child_space = match (parent_space, csf.as_ref()) {
                                (Some(p), Some(f)) => Some(f(p, ordered.len())),
                                _ => parent_space,
                            };
                            interpret(&tmpl, row.clone(), child_space, k.1.clone())
                        })
                    })
                    .collect();
                tracing::trace!("[ReactiveView::flat_driver] rebuilt, len={}", items.len());
                target.lock_mut().replace_cloned(items);
                pass.finish();
            })
        };

        // Data driver: fine-grained VecDiff from the reactive row set.
        let data_driver = {
            let entries = entries.clone();
            let target = target.clone();
            let csf = child_space_fn.clone();
            let rebuild = full_rebuild.clone();
            let interpret_row = {
                let tmpl = item_template.clone();
                let inputs = inputs.clone();
                let interpret = interpret_and_attach;
                move |row, occ| {
                    inputs.interpreting(|parent_space| interpret(&tmpl, row, parent_space, occ))
                }
            };

            report.drive(data_source.keyed_rows_signal_vec(), move |diff| {
                match diff {
                    VecDiff::Replace { values } => {
                        *entries.lock().unwrap() = values;
                        rebuild();
                    }
                    VecDiff::UpdateAt {
                        index,
                        value: (key, row),
                    } => {
                        let occ = key.1.clone();
                        entries.lock().unwrap()[index] = (key, row.clone());
                        if has_sort || csf.is_some() {
                            // Sort key may have changed → reorder.
                            rebuild();
                        } else {
                            // Re-interpret the row: variant selection can
                            // depend on row data (computed fields like
                            // `has_task_state`), so a data update can flip
                            // which variant is active and change the widget
                            // kind. Per-row signal cells handle leaf-level
                            // prop updates, but they can't switch the
                            // active variant — only re-interpret can.
                            // The making reads `target`, so it is not locked
                            // meanwhile.
                            let made = interpret_row(row, occ);
                            target.lock_mut().set_cloned(index, made);
                        }
                    }
                    VecDiff::InsertAt {
                        index,
                        value: (key, row),
                    } => {
                        let occ = key.1.clone();
                        entries.lock().unwrap().insert(index, (key, row.clone()));
                        if has_sort || csf.is_some() {
                            rebuild();
                        } else {
                            let made = interpret_row(row, occ);
                            target.lock_mut().insert_cloned(index, made);
                        }
                    }
                    VecDiff::RemoveAt { index } => {
                        entries.lock().unwrap().remove(index);
                        if has_sort || csf.is_some() {
                            rebuild();
                        } else {
                            target.lock_mut().remove(index);
                        }
                    }
                    VecDiff::Push { value: (key, row) } => {
                        let occ = key.1.clone();
                        entries.lock().unwrap().push((key, row.clone()));
                        if has_sort || csf.is_some() {
                            rebuild();
                        } else {
                            let made = interpret_row(row, occ);
                            target.lock_mut().push_cloned(made);
                        }
                    }
                    VecDiff::Pop {} => {
                        entries.lock().unwrap().pop();
                        if has_sort || csf.is_some() {
                            rebuild();
                        } else {
                            target.lock_mut().pop();
                        }
                    }
                    VecDiff::Clear {} => {
                        entries.lock().unwrap().clear();
                        target.lock_mut().clear();
                    }
                    VecDiff::Move { .. } => {}
                }
            })
        };

        // A row's content also depends on inputs that no row change carries:
        // the profile of its entity, the focused block and the space.
        Box::pin(async move {
            let rows_shown = || !entries.lock().unwrap().is_empty();
            futures::future::join(
                data_driver,
                inputs.drive(rows_shown, &*full_rebuild, &*full_rebuild),
            )
            .await;
        })
    }

    /// Grouped driver: ONE subscription that owns lane partitioning.
    ///
    /// Subscribes to the upstream's `keyed_rows_signal_vec` once and, on
    /// each `VecDiff`, fully rebuilds the lane list (board → lanes → cards).
    /// Each rebuild atomically replaces `self.items` — there is no window
    /// where two lanes can be observed in inconsistent post-update states,
    /// which was the failure mode of N independent per-lane filtered
    /// providers (a row in transit could appear in BOTH source and target
    /// lanes for one frame).
    ///
    /// Cost: every row event re-interprets all cards. For typical kanban
    /// sizes (≤ 1k rows / ~5 lanes) this is fine; if it ever isn't, the
    /// rebuild can be replaced with fine-grained per-lane diff emission
    /// without changing the public surface.
    #[allow(clippy::too_many_arguments)]
    fn create_grouped_driver(
        &self,
        data_source: &Arc<dyn ReactiveRowProvider>,
        item_template: &RenderExpr,
        rules: &[holon_api::render_types::RuleSpec],
        lane_field: &str,
        lane_label_default: &str,
        lane_order: &[String],
        sort_key: &Option<SortKey>,
        space: &Mutable<Option<AvailableSpace>>,
        services: Arc<dyn crate::reactive::BuilderServices>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        // Snapshot config that the closure needs.
        let target = self.items.clone();
        let lane_field = lane_field.to_string();
        let lane_label_default = lane_label_default.to_string();
        let lane_order: Vec<String> = lane_order.to_vec();
        let sort_key = sort_key.clone();
        let tmpl = item_template.clone();
        let ds = data_source.clone();
        let report = DriverReport::register(&ds, &services, "grouped");
        let inputs = Arc::new(RowInputs::register(
            space,
            &self.row_wakes,
            &services,
            &report.label("grouped"),
        ));
        let svc = services;
        let rules: Vec<holon_api::render_types::RuleSpec> = rules.to_vec();

        // Per-row entry tracking. Mirrors flat_driver's `entries` shape so
        // we can rebuild lanes deterministically on every event.
        let entries: RowEntries = Arc::new(Mutex::new(Vec::new()));

        let lane_field_for_partition = lane_field.clone();
        let label_default_for_partition = lane_label_default.clone();
        let lane_order_for_partition = lane_order.clone();

        let card = {
            let ds = ds.clone();
            Arc::new(
                move |title: &str,
                      row: &Arc<holon_api::widget_spec::DataRow>,
                      parent_space: Option<AvailableSpace>| {
                    // No id guard here, unlike the tree and flat drivers:
                    // nothing between this point and
                    // `apply_rules_and_interpret_with_ctx` CONVERTS the `id`
                    // column (the lane sort reads it as a text tie-break), and
                    // that call refuses the row.
                    let handle =
                        holon_api::data_row_entity_uri(row).and_then(|uri| ds.row_mutable(&uri));
                    // FU-6: per-card rules: apply. Lane-position (which lane
                    // this card is in) is available via `lane` positional,
                    // alongside the card's own columns. Predicate authors can
                    // write `eq("lane", "Done")` to match cards in specific
                    // lanes.
                    let positional = HashMap::from([(
                        "lane".to_string(),
                        holon_api::Value::String(title.to_string()),
                    )]);
                    let (node, _) = crate::row_pipeline::apply_rules_and_interpret_with_ctx(
                        row_render_context(row.clone(), handle, svc.as_ref(), parent_space),
                        &tmpl,
                        &rules,
                        row,
                        positional,
                        |expr, c| svc.interpret(expr, c),
                    );
                    Arc::new(node)
                },
            )
        };
        let lane = |title: String, cards: Vec<Arc<ReactiveViewModel>>| {
            Arc::new(ReactiveViewModel {
                children: cards,
                ..ReactiveViewModel::from_widget(
                    "board_lane",
                    HashMap::from([("title".to_string(), holon_api::Value::String(title))]),
                )
            })
        };

        let rebuild = {
            let entries = entries.clone();
            let target = target.clone();
            let inputs = inputs.clone();
            let card = card.clone();
            let sort_key = sort_key.clone();
            let lane_field = lane_field_for_partition;
            let lane_label_default = label_default_for_partition;
            let lane_order = lane_order_for_partition;
            Arc::new(move || {
                let lock = entries.lock().unwrap();
                let mut pass = inputs.pass();

                // Bucket entries by lane_value (raw → label-substitute).
                let mut buckets: HashMap<String, Vec<Arc<holon_api::widget_spec::DataRow>>> =
                    HashMap::new();
                for (_key, row) in lock.iter() {
                    let raw = row
                        .get(&lane_field)
                        .and_then(|v| v.as_string())
                        .unwrap_or("");
                    let title = if raw.is_empty() {
                        lane_label_default.clone()
                    } else {
                        raw.to_string()
                    };
                    buckets.entry(title).or_default().push(row.clone());
                }

                for rows in buckets.values_mut() {
                    *rows = sorted_rows(rows, sort_key.as_ref());
                }

                // Order lanes: caller-preferred first (only those present),
                // remaining lex.
                let mut ordered: Vec<String> = Vec::new();
                for k in &lane_order {
                    if buckets.contains_key(k) {
                        ordered.push(k.clone());
                    }
                }
                let mut remaining: Vec<String> = buckets
                    .keys()
                    .filter(|k| !ordered.contains(k))
                    .cloned()
                    .collect();
                remaining.sort();
                ordered.extend(remaining);

                // Build lane VMs. Each lane is a `board_lane` with cards as
                // its `children`. The static-children shape works because
                // we replace the whole lane list atomically per event —
                // GPUI never sees mid-update state.
                let mut lane_vms: Vec<Arc<ReactiveViewModel>> = Vec::with_capacity(ordered.len());
                for title in ordered {
                    let rows = buckets.remove(&title).unwrap_or_default();
                    let cards: Vec<Arc<ReactiveViewModel>> = rows
                        .into_iter()
                        .map(|row| pass.row(|parent_space| card(&title, &row, parent_space)))
                        .collect();

                    lane_vms.push(lane(title, cards));
                }

                drop(lock);
                target.lock_mut().replace_cloned(lane_vms);
                pass.finish();
            })
        };

        let initial_rebuild = rebuild.clone();
        let input_rebuild = rebuild.clone();
        let input_entries = entries.clone();

        // A card holds state of its own, such as an unsent draft, so a focus
        // change keeps the node of every card whose focus did not flip.
        let refocus = {
            let entries = entries.clone();
            let inputs = inputs.clone();
            let rebuild = rebuild.clone();
            move || {
                let focus = inputs.focus.as_ref().expect("the focus was written");
                let mut pass = focus.pass();
                let Some(flipped) = pass.flipped() else {
                    return rebuild();
                };
                let rows = entries.lock().unwrap();
                let row_of = |card: &ReactiveViewModel| {
                    let id = card.bound_id.as_ref().filter(|id| flipped.contains(id))?;
                    rows.iter()
                        .find(|((uri, _), _)| uri == id)
                        .map(|(_, row)| row)
                };
                let shown = target.lock_ref().to_vec();
                let mut changed = Vec::new();
                for (index, old) in shown.iter().enumerate() {
                    if !old.children.iter().any(|c| row_of(c).is_some()) {
                        continue;
                    }
                    let title = old.prop_str("title").expect("a lane has a title");
                    let cards = old
                        .children
                        .iter()
                        .map(|kept| match row_of(kept) {
                            None => kept.clone(),
                            Some(row) => pass.row(|_| {
                                inputs.space.interpreting(|space| {
                                    inputs.profiles.interpreting(|_| card(&title, row, space))
                                })
                            }),
                        })
                        .collect();
                    changed.push((index, lane(title, cards)));
                }
                let mut lanes = target.lock_mut();
                for (index, new) in changed {
                    lanes.set_cloned(index, new);
                }
                drop(lanes);
                pass.finish();
            }
        };

        let data_driver = report.drive(ds.keyed_rows_signal_vec(), move |diff| {
            match diff {
                VecDiff::Replace { values } => {
                    *entries.lock().unwrap() = values;
                }
                VecDiff::InsertAt {
                    index,
                    value: (key, row),
                } => {
                    entries.lock().unwrap().insert(index, (key, row));
                }
                VecDiff::UpdateAt {
                    index,
                    value: (key, row),
                } => {
                    entries.lock().unwrap()[index] = (key, row);
                }
                VecDiff::RemoveAt { index } => {
                    entries.lock().unwrap().remove(index);
                }
                VecDiff::Push { value: (key, row) } => {
                    entries.lock().unwrap().push((key, row));
                }
                VecDiff::Pop {} => {
                    entries.lock().unwrap().pop();
                }
                VecDiff::Move {
                    old_index,
                    new_index,
                } => {
                    let mut lock = entries.lock().unwrap();
                    let entry = lock.remove(old_index);
                    lock.insert(new_index, entry);
                }
                VecDiff::Clear {} => {
                    entries.lock().unwrap().clear();
                }
            }
            rebuild();
        });

        // Trigger an initial rebuild so the first render after `start()`
        // sees lanes (driver futures don't poll until the runtime ticks).
        initial_rebuild();
        Box::pin(async move {
            let rows_shown = || !input_entries.lock().unwrap().is_empty();
            futures::future::join(
                data_driver,
                inputs.drive(rows_shown, &*input_rebuild, &refocus),
            )
            .await;
        })
    }

    /// Partitioned driver for heterogeneous positional children.
    ///
    /// Watches `parent_space` and re-interprets children when the parent's
    /// allocation changes. Fixed children (drawers, spacers) keep their
    /// declared width; Flex children get a proportional share of the
    /// remaining space.
    fn create_partitioned_driver(
        &self,
        children_config: &[(RenderExpr, LayoutHint)],
        parent_space: &Mutable<Option<AvailableSpace>>,
        gap: f32,
        services: Arc<dyn crate::reactive::BuilderServices>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        let target = self.items.clone();
        let config: Vec<(RenderExpr, LayoutHint)> = children_config.to_vec();
        let space_signal = parent_space.signal();
        // The first emission replaces the rows the view was built with.
        let report = InputReport::register(
            parent_space,
            &services,
            "space of a partitioned view".into(),
        )
        .owe_rows();
        #[cfg(any(test, feature = "pbt"))]
        let probe = self.probe.clone();

        let driver = space_signal.for_each(move |_| {
            #[cfg(any(test, feature = "pbt"))]
            if let Some(hold) = probe.on_partitioned_emission.lock().unwrap().as_mut() {
                hold();
            }
            report.emitted(|| true, &|| {
                let mut pass = report.pass();
                let new_items: Vec<Arc<ReactiveViewModel>> =
                    pass.row(|parent_space| match parent_space {
                        Some(parent) => {
                            let hints: Vec<LayoutHint> = config.iter().map(|(_, h)| *h).collect();

                            let flow_count = hints
                                .iter()
                                .filter(|h| !matches!(h, LayoutHint::Fixed { px } if *px == 0.0))
                                .count();
                            let gap_total = gap * flow_count.saturating_sub(1) as f32;

                            let fixed_total: f32 = hints.iter().filter_map(|h| h.fixed_px()).sum();
                            let flex_weight_total: f32 =
                                hints.iter().filter_map(|h| h.flex_weight()).sum();

                            let remaining = (parent.width_px - fixed_total - gap_total).max(0.0);

                            config
                                .iter()
                                .map(|(expr, hint)| {
                                    let width = match hint.flex_weight() {
                                        Some(weight) => {
                                            remaining * weight / flex_weight_total.max(f32::EPSILON)
                                        }
                                        None => hint.fixed_px().expect("a hint is fixed or flex"),
                                    };
                                    let child_space = AvailableSpace {
                                        width_px: width,
                                        width_physical_px: width * parent.scale_factor,
                                        ..parent
                                    };
                                    let ctx = crate::RenderContext::default()
                                        .with_available_space(child_space);
                                    Arc::new(services.interpret(expr, &ctx))
                                })
                                .collect()
                        }
                        None => config
                            .iter()
                            .map(|(expr, _)| {
                                let ctx = crate::RenderContext::default();
                                Arc::new(services.interpret(expr, &ctx))
                            })
                            .collect(),
                    });
                tracing::trace!(
                    "[ReactiveView::partitioned_driver] rebuilt, len={}",
                    new_items.len(),
                );
                target.lock_mut().replace_cloned(new_items);
                pass.finish();
            });
            async {}
        });
        Box::pin(driver)
    }

    /// Snapshot into a static LazyChildren list, the notice first.
    pub fn snapshot(&self) -> crate::view_model::LazyChildren {
        let items: Vec<ViewModel> = self
            .notice
            .get_cloned()
            .into_iter()
            .chain(self.children_snapshot())
            .map(|rvm| rvm.snapshot())
            .collect();
        crate::view_model::LazyChildren::fully_materialized(items)
    }

    /// Snapshot with resolved LiveBlock nodes.
    pub fn snapshot_resolved(
        &self,
        resolve_block: &dyn Fn(&EntityUri) -> ViewModel,
    ) -> crate::view_model::LazyChildren {
        let items: Vec<ViewModel> = self
            .notice
            .get_cloned()
            .into_iter()
            .chain(self.children_snapshot())
            .map(|rvm| rvm.snapshot_resolved(resolve_block))
            .collect();
        crate::view_model::LazyChildren::fully_materialized(items)
    }
}

impl Drop for ReactiveView {
    fn drop(&mut self) {
        self.stop();
    }
}

// ── Helpers ─────────────────────────────────────────────────────────────

/// A started collection driver's UI subscription: owed while its rows hold an
/// engine batch the driver has not written into `items` yet.
struct DriverReport(Option<DriverReportInner>);

struct DriverReportInner {
    delivery: Arc<holon_api::live_data::RowDelivery>,
    subscription: crate::render_epoch::UiSubscription,
    applied_batches: Arc<std::sync::atomic::AtomicU64>,
    _batches_check: crate::render_epoch::UiCheck,
}

type DriverEvents<T> = std::pin::Pin<Box<dyn futures::Stream<Item = Option<VecDiff<T>>> + Send>>;

impl DriverReport {
    /// Registers synchronously, so a view started inside a frame or inside
    /// another driver's pass is owed before that frame or pass ends.
    fn register(
        source: &Arc<dyn ReactiveRowProvider>,
        services: &Arc<dyn crate::reactive::BuilderServices>,
        driver: &str,
    ) -> Self {
        Self(
            source
                .delivery()
                .zip(services.ui_watermark())
                .map(|(delivery, watermark)| {
                    let key = format!("{driver} driver of {}", delivery.label());
                    let applied_batches = Arc::new(std::sync::atomic::AtomicU64::new(0));
                    let batches_check = {
                        let delivery = delivery.clone();
                        let applied_batches = applied_batches.clone();
                        watermark.register_check(format!("batches of {key}"), move || {
                            delivery.delivered_so_far().batches
                                > applied_batches.load(std::sync::atomic::Ordering::Acquire)
                        })
                    };
                    let subscription = watermark.register(key);
                    delivery.attach(subscription.cursor());
                    DriverReportInner {
                        delivery,
                        subscription,
                        applied_batches,
                        _batches_check: batches_check,
                    }
                }),
        )
    }

    /// The key the driver's other inputs are owed under.
    fn label(&self, driver: &str) -> String {
        match &self.0 {
            Some(inner) => format!("{driver} driver of {}", inner.delivery.label()),
            None => format!("{driver} driver of rows with no engine batches"),
        }
    }

    /// The row diffs as `Some`, and `None` after each delivered engine batch,
    /// also one that changed no row.
    fn events<T: Clone + Send + 'static>(
        &self,
        diffs: std::pin::Pin<Box<dyn futures_signals::signal_vec::SignalVec<Item = T> + Send>>,
    ) -> DriverEvents<T> {
        use futures::StreamExt as _;
        let delivered: DriverEvents<T> = match &self.0 {
            Some(inner) => Box::pin(inner.delivery.delivered_signal().to_stream().map(|_| None)),
            None => Box::pin(futures::stream::pending()),
        };
        Box::pin(futures::stream::select(
            diffs.to_stream().map(Some),
            delivered,
        ))
    }

    fn delivered_so_far(&self) -> holon_api::live_data::Delivered {
        self.0
            .as_ref()
            .map_or_else(Default::default, |inner| inner.delivery.delivered_so_far())
    }

    /// Drain the queued events and return the batches to report. A batch's
    /// row diffs are queued before it is counted, so the batches read before a
    /// drain are in it; the drain can also take the notice of a later batch,
    /// so that batch is drained and reported now, else nothing wakes the
    /// driver for it. `None` when the drain can hold a part of a batch: its
    /// delivery wakes the driver.
    fn drained_through(&self, mut drain: impl FnMut()) -> Option<holon_api::live_data::Delivered> {
        let mut delivered = self.delivered_so_far();
        loop {
            drain();
            // Read before the count: a batch that ends in between is counted.
            let in_batch = self
                .0
                .as_ref()
                .is_some_and(|inner| inner.delivery.in_batch());
            match self.delivered_so_far() {
                now if now == delivered => return (!in_batch).then_some(delivered),
                now => delivered = now,
            }
        }
    }

    fn applied(&self, delivered: holon_api::live_data::Delivered) {
        if let Some(inner) = &self.0 {
            inner
                .applied_batches
                .store(delivered.batches, std::sync::atomic::Ordering::Release);
            inner.subscription.applied(delivered.seq);
        }
    }

    /// Apply every event as it comes, and report each drained batch.
    async fn drive<T: Clone + Send + 'static>(
        self,
        diffs: std::pin::Pin<Box<dyn futures_signals::signal_vec::SignalVec<Item = T> + Send>>,
        apply: impl FnMut(VecDiff<T>) + Send,
    ) {
        self.drive_batches(diffs, apply, || {}).await;
    }

    /// [`Self::drive`], with `settle` run on whole batches only, before they
    /// are reported.
    async fn drive_batches<T: Clone + Send + 'static>(
        self,
        diffs: std::pin::Pin<Box<dyn futures_signals::signal_vec::SignalVec<Item = T> + Send>>,
        mut apply: impl FnMut(VecDiff<T>) + Send,
        mut settle: impl FnMut() + Send,
    ) {
        use futures::FutureExt as _;
        use futures::StreamExt as _;
        let mut events = self.events(diffs);
        while let Some(first) = events.next().await {
            first.into_iter().for_each(&mut apply);
            let whole = self.drained_through(|| {
                while let Some(Some(event)) = events.next().now_or_never() {
                    event.into_iter().for_each(&mut apply);
                }
            });
            if let Some(delivered) = whole {
                settle();
                self.applied(delivered);
            }
        }
    }
}

/// A driver input, such as the focused block, that the watermark owes until
/// the driver re-interpreted its rows at the input's current generation.
struct InputReport<T> {
    input: Mutable<T>,
    state: Arc<Mutex<InputState<T>>>,
    watermark: Option<Arc<crate::render_epoch::UiWatermark>>,
    _check: Option<crate::render_epoch::UiCheck>,
}

struct InputState<T> {
    /// A private subscription: every write marks it changed, also a write
    /// that sets the value back, so values never decide owed-ness.
    writes: std::pin::Pin<Box<dyn futures_signals::signal::Signal<Item = ()> + Send>>,
    /// Keeps `writes` from ending while a watermark check still holds this
    /// state after the report dropped.
    _input: Mutable<T>,
    generation: u64,
    /// The generation and value every shown row was interpreted at; `None`
    /// while the rows were interpreted at different generations.
    shown: Option<(u64, T)>,
}

/// What the shown rows were interpreted at, relative to the current
/// generation.
enum Shown<T> {
    Current,
    Stale(T),
    Mixed,
}

impl<T> InputState<T> {
    /// Each poll that finds a write since the last one bumps the generation,
    /// so a value read between two equal generations is the current one.
    fn generation(&mut self) -> u64 {
        let mut cx = std::task::Context::from_waker(futures::task::noop_waker_ref());
        match self.writes.as_mut().poll_change(&mut cx) {
            std::task::Poll::Ready(Some(())) => self.generation += 1,
            std::task::Poll::Pending => {}
            std::task::Poll::Ready(None) => unreachable!("the state holds the input"),
        }
        self.generation
    }

    fn shown_at(&self, generation: u64) -> Shown<T>
    where
        T: Clone,
    {
        match &self.shown {
            Some((at, _)) if *at == generation => Shown::Current,
            Some((_, value)) => Shown::Stale(value.clone()),
            None => Shown::Mixed,
        }
    }

    fn owed(&mut self) -> bool {
        let generation = self.generation();
        !matches!(&self.shown, Some((at, _)) if *at == generation)
    }
}

impl<T: Clone + Send + Sync + 'static> InputReport<T> {
    /// The rows are interpreted for the input's value at registration.
    fn register(
        input: &Mutable<T>,
        services: &Arc<dyn crate::reactive::BuilderServices>,
        key: String,
    ) -> Self {
        let mut state = InputState {
            writes: Box::pin(input.signal_ref(|_| ())),
            _input: input.clone(),
            generation: 0,
            shown: None,
        };
        let generation = state.generation();
        state.shown = Some((generation, input.get_cloned()));
        let state = Arc::new(Mutex::new(state));
        let watermark = services.ui_watermark();
        let check = watermark.as_ref().map(|watermark| {
            let state = state.clone();
            watermark.register_check(key, move || state.lock().unwrap().owed())
        });
        Self {
            input: input.clone(),
            state,
            watermark,
            _check: check,
        }
    }

    /// The rows were not interpreted for the input yet: owed until a pass.
    fn owe_rows(self) -> Self {
        self.state.lock().unwrap().shown = None;
        self
    }

    fn generation(&self) -> u64 {
        self.state.lock().unwrap().generation()
    }

    fn owed(&self) -> bool {
        self.state.lock().unwrap().owed()
    }

    /// The input was written: `rebuild` re-interprets every shown row (and
    /// records the generation it used) when some row is owed.
    fn emitted(&self, rows_shown: impl FnOnce() -> bool, rebuild: &dyn Fn()) {
        if self.owed() {
            if rows_shown() {
                rebuild();
            } else {
                self.pass().finish();
            }
        }
    }

    /// [`Self::emitted`] for every write of the input.
    async fn drive(
        &self,
        rows_shown: &(dyn Fn() -> bool + Send + Sync),
        rebuild: &(dyn Fn() + Send + Sync),
    ) {
        self.input
            .signal_ref(|_| ())
            .for_each(|()| {
                self.emitted(rows_shown, &|| rebuild());
                async {}
            })
            .await;
    }

    /// Runs `interpret` for the input's current value and records its
    /// generation for the rows it interpreted. Interpreters that read the
    /// input themselves ignore the argument; a write while `interpret` runs
    /// leaves the rows owed.
    fn interpreting<R>(&self, interpret: impl FnOnce(T) -> R) -> R {
        let before = self.generation();
        let value = self.input.get_cloned();
        let result = interpret(value.clone());
        let mut state = self.state.lock().unwrap();
        let unchanged = state.generation() == before;
        let kept = matches!(&state.shown, Some((at, _)) if *at == before);
        state.shown = (unchanged && kept).then_some((before, value));
        result
    }

    /// A pass that re-interprets every shown row; see [`InputPass`].
    fn pass(&self) -> InputPass<'_, T> {
        let (start, shown) = {
            let mut state = self.state.lock().unwrap();
            let start = state.generation();
            (start, state.shown_at(start))
        };
        InputPass {
            report: self,
            start,
            value: self.input.get_cloned(),
            shown,
            consistent: true,
        }
    }
}

/// Re-interprets every shown row, each for the input's value at its own
/// interpret. [`InputPass::finish`] records the start generation only when no
/// write came during the pass, so a change and change back leaves rows owed.
struct InputPass<'a, T: Clone> {
    report: &'a InputReport<T>,
    start: u64,
    value: T,
    /// The shown rows before the pass, relative to its start generation.
    shown: Shown<T>,
    consistent: bool,
}

impl<T: Clone + Send + Sync + 'static> InputPass<'_, T> {
    fn row<R>(&mut self, interpret: impl FnOnce(T) -> R) -> R {
        let before = self.report.generation();
        let result = interpret(self.report.input.get_cloned());
        self.consistent &= before == self.start && self.report.generation() == self.start;
        result
    }

    /// Call after the rows are shown: until then the old rows are on screen.
    fn finish(self) {
        let consistent = {
            let mut state = self.report.state.lock().unwrap();
            let consistent = self.consistent && state.generation() == self.start;
            state.shown = consistent.then_some((self.start, self.value));
            consistent
        };
        if let (true, Some(watermark)) = (consistent, &self.report.watermark) {
            watermark.poke();
        }
    }
}

impl InputPass<'_, Option<EntityUri>> {
    /// The blocks whose `is_focused` differs from the shown rows'; `None` when
    /// the rows were interpreted at different generations, so any can.
    fn flipped(&self) -> Option<Vec<EntityUri>> {
        match &self.shown {
            Shown::Current => Some(Vec::new()),
            Shown::Mixed => None,
            Shown::Stale(shown) if *shown == self.value => Some(shown.iter().cloned().collect()),
            Shown::Stale(shown) => Some(shown.iter().chain(&self.value).cloned().collect()),
        }
    }
}

/// The inputs a flat or grouped driver interprets its rows for.
struct RowInputs {
    space: InputReport<Option<AvailableSpace>>,
    profiles: InputReport<Arc<holon_api::entity_profile::ProfileCache>>,
    focus: Option<InputReport<Option<EntityUri>>>,
    /// The view inputs the rows read; see [`ReactiveView::row_wakes`].
    view: InputReport<u64>,
}

impl RowInputs {
    /// `driver` is the driver's label.
    fn register(
        space: &Mutable<Option<AvailableSpace>>,
        row_wakes: &Mutable<u64>,
        services: &Arc<dyn crate::reactive::BuilderServices>,
        driver: &str,
    ) -> Self {
        Self {
            view: InputReport::register(row_wakes, services, format!("view of {driver}")),
            space: InputReport::register(space, services, format!("space of {driver}")),
            profiles: InputReport::register(
                &services.profile_signal(),
                services,
                format!("profiles of {driver}"),
            ),
            focus: services
                .focused_block_mutable()
                .map(|m| InputReport::register(&m, services, format!("focus of {driver}"))),
        }
    }

    /// [`InputReport::interpreting`] for every input; `interpret` gets the
    /// space.
    fn interpreting<R>(&self, interpret: impl FnOnce(Option<AvailableSpace>) -> R) -> R {
        self.space.interpreting(|space| {
            self.view.interpreting(|_| {
                self.profiles.interpreting(|_| match &self.focus {
                    Some(focus) => focus.interpreting(|_| interpret(space)),
                    None => interpret(space),
                })
            })
        })
    }

    fn pass(&self) -> RowPass<'_> {
        RowPass {
            space: self.space.pass(),
            view: self.view.pass(),
            profiles: self.profiles.pass(),
            focus: self.focus.as_ref().map(InputReport::pass),
        }
    }

    /// Runs `rebuild` for each write of an input that the shown rows do not
    /// show yet, and `refocus` for a write of the focus.
    async fn drive(
        &self,
        rows_shown: impl Fn() -> bool + Send + Sync,
        rebuild: &(dyn Fn() + Send + Sync),
        refocus: &(dyn Fn() + Send + Sync),
    ) {
        let focus = async {
            match &self.focus {
                Some(focus) => focus.drive(&rows_shown, refocus).await,
                None => std::future::pending().await,
            }
        };
        futures::future::join4(
            self.space.drive(&rows_shown, rebuild),
            self.profiles.drive(&rows_shown, rebuild),
            self.view.drive(&rows_shown, rebuild),
            focus,
        )
        .await;
    }
}

/// [`InputPass`] for every input of [`RowInputs`].
struct RowPass<'a> {
    space: InputPass<'a, Option<AvailableSpace>>,
    view: InputPass<'a, u64>,
    profiles: InputPass<'a, Arc<holon_api::entity_profile::ProfileCache>>,
    focus: Option<InputPass<'a, Option<EntityUri>>>,
}

impl RowPass<'_> {
    fn row<R>(&mut self, interpret: impl FnOnce(Option<AvailableSpace>) -> R) -> R {
        let Self {
            space,
            view,
            profiles,
            focus,
        } = self;
        space.row(|space| {
            view.row(|_| {
                profiles.row(|_| match focus {
                    Some(focus) => focus.row(|_| interpret(space)),
                    None => interpret(space),
                })
            })
        })
    }

    fn finish(self) {
        self.space.finish();
        self.view.finish();
        self.profiles.finish();
        if let Some(focus) = self.focus {
            focus.finish();
        }
    }
}

/// Walk a ReactiveViewModel tree and start all ReactiveViews found within;
/// a list taken over from an older view runs already.
pub fn start_reactive_views(
    tree: &ReactiveViewModel,
    services: &Arc<dyn crate::reactive::BuilderServices>,
    rt: &tokio::runtime::Handle,
) {
    if let Some(ref view) = tree.collection {
        if !view.is_running() {
            view.start(services.clone(), rt);
        }
    }

    // Walk children recursively
    walk_children(tree, &|child| {
        start_reactive_views(child, services, rt);
    });
}

/// Gives a view made again the lists of the view it replaces, so it never
/// shows a list with 0 rows. Old and new lists pair by their rows, in the
/// order of the view, each old list at most once. A new list takes the old
/// list object when both are the same list and no input its rows read is
/// unanswered; else it starts with the old list's rows. Call it before
/// [`start_reactive_views`].
///
/// Numbers the lists of `new` (see [`number_lists`]) and returns the
/// `(old, new)` shell keys of each pair whose key changed, so the shell of
/// the old list can show the new one.
pub fn take_over_lists(
    old: &ReactiveViewModel,
    new: &mut ReactiveViewModel,
    services: &dyn crate::reactive::BuilderServices,
) -> Vec<(u64, u64)> {
    let mut olds = Vec::new();
    collect_lists(old, &mut olds);
    let mut lists = OldLists {
        free: olds.into_iter().map(|o| Some((o.shell_key(), o))).collect(),
        pairs: Vec::new(),
    };
    take_over_in(new, &mut lists, services.view_changes().as_ref());
    number_lists(new);
    lists
        .pairs
        .into_iter()
        .map(|(old_key, shown)| (old_key, shown.shell_key()))
        .filter(|(old_key, new_key)| old_key != new_key)
        .collect()
}

/// Gives each list of `tree` its place among the lists with the same
/// `stable_cache_key`, in view order.
pub fn number_lists(tree: &ReactiveViewModel) {
    let mut seen: HashMap<u64, usize> = HashMap::new();
    walk_made(tree, &mut |n| {
        if let Some(view) = &n.collection {
            let slot = seen.entry(view.stable_cache_key()).or_default();
            view.shell_slot
                .store(*slot, std::sync::atomic::Ordering::Relaxed);
            *slot += 1;
        }
    });
}

/// The lists of the old view: free ones with their shell key, and the pairs
/// made so far with the list each pair shows now.
struct OldLists {
    free: Vec<Option<(u64, Arc<ReactiveView>)>>,
    pairs: Vec<(u64, Arc<ReactiveView>)>,
}

impl OldLists {
    /// The first free old list with the rows of `new`.
    fn claim(&mut self, new: &ReactiveView) -> Option<(u64, Arc<ReactiveView>)> {
        let rows = new.rows_identity()?;
        self.free
            .iter_mut()
            .find(|old| {
                old.as_ref()
                    .is_some_and(|(_, o)| o.rows_identity() == Some(rows))
            })
            .and_then(Option::take)
    }
}

fn collect_lists(node: &ReactiveViewModel, out: &mut Vec<Arc<ReactiveView>>) {
    walk_made(node, &mut |n| {
        if let Some(view) = &n.collection {
            out.push(view.clone());
        }
    });
}

/// Visits `node` and every node made with it; the rows of a streaming list
/// are made by its driver, not with the view.
fn walk_made(node: &ReactiveViewModel, f: &mut dyn FnMut(&ReactiveViewModel)) {
    f(node);
    for child in &node.children {
        walk_made(child, f);
    }
    if let Some(slot) = &node.slot {
        walk_made(&slot.content.get_cloned(), f);
    }
    if let Some(view) = node
        .collection
        .as_ref()
        .filter(|v| v.rows_identity().is_none())
    {
        for item in view.children_snapshot() {
            walk_made(&item, f);
        }
    }
}

fn take_over_in(
    node: &mut ReactiveViewModel,
    lists: &mut OldLists,
    changes: Option<&crate::reactive::ViewChanges>,
) {
    if let Some(new) = node.collection.clone() {
        if let Some((old_key, old)) = lists.claim(&new) {
            let current = changes.is_some_and(|c| !old.rows_outdated(c));
            if current && old.same_list_as(&new) {
                old.set_space(new.space_mutable().and_then(|s| s.get_cloned()));
                lists.pairs.push((old_key, old.clone()));
                node.collection = Some(old);
            } else {
                start_with_rows_of(&new, &old);
                lists.pairs.push((old_key, new));
            }
        }
    }
    for child in &mut node.children {
        match Arc::get_mut(child) {
            Some(child) => take_over_in(child, lists, changes),
            None => seed_in(child, lists),
        }
    }
    if let Some(slot) = &node.slot {
        let mut content = slot.content.lock_mut();
        match Arc::get_mut(&mut *content) {
            Some(content) => take_over_in(content, lists, changes),
            None => seed_in(&content, lists),
        }
    }
    if let Some(view) = node
        .collection
        .as_ref()
        .filter(|v| v.rows_identity().is_none())
    {
        for item in view.children_snapshot() {
            seed_in(&item, lists);
        }
    }
}

/// A node that is not ours alone keeps its lists; they start with the rows
/// of the old ones.
fn seed_in(node: &ReactiveViewModel, lists: &mut OldLists) {
    walk_made(node, &mut |n| {
        if let Some(new) = &n.collection {
            if let Some((old_key, old)) = lists.claim(new) {
                start_with_rows_of(new, &old);
                lists.pairs.push((old_key, new.clone()));
            }
        }
    });
}

/// Only a provider with rows sends a first message that replaces the seed;
/// an empty one sends nothing, and the old rows would stay.
fn start_with_rows_of(new: &ReactiveView, old: &ReactiveView) {
    assert!(
        !new.is_running(),
        "a new list starts with old rows before its driver runs"
    );
    let has_rows = match &new.inner {
        ReactiveViewInner::Block { data_source, .. }
        | ReactiveViewInner::Collection { data_source, .. }
        | ReactiveViewInner::Grouped { data_source, .. } => !data_source.rows_snapshot().is_empty(),
        ReactiveViewInner::Static
        | ReactiveViewInner::StaticCollection { .. }
        | ReactiveViewInner::PartitionedStatic { .. } => {
            unreachable!("only a streaming list is paired with an old one")
        }
    };
    if has_rows {
        new.items.lock_mut().replace_cloned(old.children_snapshot());
    }
}

/// Walk immediate children of a ReactiveViewModel node.
fn walk_children(node: &ReactiveViewModel, f: &dyn Fn(&ReactiveViewModel)) {
    // Static children
    for child in &node.children {
        f(child);
    }

    // Reactive collection children
    if let Some(ref view) = node.collection {
        let items: Vec<Arc<ReactiveViewModel>> = view.items.lock_ref().iter().cloned().collect();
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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use holon_api::ChangeOrigin;
    use holon_api::Value;
    use holon_api::widget_spec::DataRow;
    use holon_api::widget_spec::EnrichedRow;

    use super::*;
    use crate::reactive::ReactiveRowSet;
    use crate::reactive::StubBuilderServices;
    use crate::reactive_view_model::CollectionVariant;

    fn make_row(id: &str, content: &str) -> DataRow {
        let mut row = DataRow::new();
        row.insert("id".to_string(), Value::String(id.to_string()));
        row.insert("content".to_string(), Value::String(content.to_string()));
        row
    }

    /// A minimal `ReactiveRowProvider` returning a fixed row set — for tests
    /// that need `inner` to hold specific rows (e.g. so the creation slot can
    /// resolve its focus-root parent).
    struct FixedRows(Vec<Arc<DataRow>>);
    impl ReactiveRowProvider for FixedRows {
        fn rows_snapshot(&self) -> Vec<Arc<DataRow>> {
            self.0.clone()
        }
        fn rows_signal_vec(
            &self,
        ) -> std::pin::Pin<
            Box<dyn futures_signals::signal_vec::SignalVec<Item = Arc<DataRow>> + Send>,
        > {
            Box::pin(futures_signals::signal_vec::always(self.0.clone()))
        }
        fn keyed_rows_signal_vec(
            &self,
        ) -> std::pin::Pin<
            Box<
                dyn futures_signals::signal_vec::SignalVec<Item = (holon_api::RowKey, Arc<DataRow>)>
                    + Send,
            >,
        > {
            let keyed: Vec<_> = self
                .0
                .iter()
                .map(|r| {
                    (
                        (
                            holon_api::data_row_entity_uri(r).expect("row has id"),
                            holon_api::Occurrence::Canonical,
                        ),
                        r.clone(),
                    )
                })
                .collect();
            Box::pin(futures_signals::signal_vec::always(keyed))
        }
        fn cache_identity(&self) -> u64 {
            0
        }
    }

    fn row_with_parent(id: &str, parent: &str) -> Arc<DataRow> {
        let mut r = DataRow::new();
        r.insert("id".to_string(), Value::String(id.to_string()));
        r.insert("parent_id".to_string(), Value::String(parent.to_string()));
        Arc::new(r)
    }

    fn stub_services() -> Arc<dyn crate::reactive::BuilderServices> {
        Arc::new(block_services())
    }

    fn block_services() -> StubBuilderServices {
        StubBuilderServices::new().with_block_virtual_child(
            holon_api::entity_profile::VirtualChildConfig {
                defaults: HashMap::new(),
            },
        )
    }

    fn appended_row_count(inner: Vec<Arc<DataRow>>, slot: &VirtualChildSlot) -> usize {
        let inner_len = inner.len();
        let provider =
            AppendedRowsProvider::creation_slot(Arc::new(FixedRows(inner)), slot, stub_services());
        provider.rows_snapshot().len() - inner_len
    }

    /// The declared-schema defaults (Null-seeded, incl. `id`/`parent_id`/
    /// `sort_key`) must never overwrite the slot's structural identity.
    #[test]
    fn creation_slot_structural_columns_win_over_declared_defaults() {
        let parent = holon_api::EntityUri::block("journals");
        let defaults = HashMap::from([
            ("id".to_string(), holon_api::Value::Null),
            ("parent_id".to_string(), holon_api::Value::Null),
            ("sort_key".to_string(), holon_api::Value::Null),
            ("source_language".to_string(), holon_api::Value::Null),
        ]);
        let (_key, row) = creation_slot_keyed_row(&parent, &defaults);
        assert_eq!(
            row.get("id").and_then(|v| v.as_string()),
            Some("block:__virtual:journals")
        );
        assert_eq!(
            row.get("parent_id").and_then(|v| v.as_string()),
            Some("block:journals")
        );
        assert_eq!(
            row.get("sort_key").and_then(|v| v.as_string()),
            Some("\u{10FFFF}")
        );
        assert!(row.contains_key("source_language"));
    }

    /// BugFunnel #61: the Pages sidebar is a read-only navigation list — a flat
    /// forest of top-level pages each parented to the `no_parent` sentinel —
    /// that does NOT opt in (`allow_root_creation = false`). Its rendered
    /// rowset must equal its backing rows: NO virtual
    /// `sentinel:__virtual:no_parent` row is appended.
    #[test]
    fn sidebar_forest_without_optin_appends_no_creation_slot() {
        let sentinel = holon_api::EntityUri::no_parent();
        let inner = vec![
            row_with_parent("block:pageA", sentinel.as_str()),
            row_with_parent("block:pageB", sentinel.as_str()),
        ];
        let slot = VirtualChildSlot {
            parent_id: Some(holon_api::EntityUri::block("journals")),
            allow_root_creation: false,
            parent_is_explicit: false,
        };
        assert_eq!(appended_row_count(inner, &slot), 0);
    }

    /// BugFunnel #67: a NESTED-PAGE forest reaches the SAME read-only sidebar
    /// render path. A subdir page-file (`Journals/2026-07-10.org`) roots the
    /// date page under the `journals` folder-page, which is not itself a
    /// `Page`, so the `WHERE tag='Page'` rowset shows a mix: top-level
    /// pages at the `no_parent` sentinel PLUS a date page whose parent is
    /// filtered out. This USED TO PANIC at boot ("disjoint root rows").
    /// Read-only (`allow_root_creation = false`) must resolve to NO slot
    /// without panicking, and both pages stay in the rendered rowset.
    #[test]
    fn nested_page_sidebar_forest_boots_without_panic() {
        let sentinel = holon_api::EntityUri::no_parent();
        let inner = vec![
            row_with_parent("block:pageA", sentinel.as_str()),
            row_with_parent("block:journal-2026-07-10", "block:journals"), // parent filtered out
        ];
        let slot = VirtualChildSlot {
            parent_id: Some(holon_api::EntityUri::block("journals-sidebar")),
            allow_root_creation: false,
            parent_is_explicit: false,
        };
        // No panic; no creation slot appended.
        let provider = AppendedRowsProvider::creation_slot(
            Arc::new(FixedRows(inner.clone())),
            &slot,
            stub_services(),
        );
        let snap = provider.rows_snapshot();
        assert_eq!(snap.len(), inner.len(), "no virtual row appended");
        // Both real pages survive into the rendered rowset.
        let ids: Vec<Option<&str>> = snap
            .iter()
            .map(|r| r.get("id").and_then(|v| v.as_string()))
            .collect();
        assert!(ids.contains(&Some("block:pageA")));
        assert!(ids.contains(&Some("block:journal-2026-07-10")));
    }

    /// The main panel is a single focus-rooted tree; its creation slot is
    /// PRESERVED regardless of the `allow_root_creation` opt-in — the fix must
    /// not regress it (BugFunnel #61).
    #[test]
    fn main_panel_single_root_still_appends_creation_slot() {
        let inner = vec![
            row_with_parent("block:page", "block:root-layout"), // focus root
            row_with_parent("block:c1", "block:page"),
        ];
        let slot = VirtualChildSlot {
            parent_id: Some(holon_api::EntityUri::block("default-main-panel")),
            allow_root_creation: false,
            parent_is_explicit: false,
        };
        assert_eq!(appended_row_count(inner, &slot), 1);
        // The appended row is a creation placeholder parented to the focus
        // root.
        let provider = AppendedRowsProvider::creation_slot(
            Arc::new(FixedRows(vec![row_with_parent(
                "block:page",
                "block:root-layout",
            )])),
            &slot,
            stub_services(),
        );
        let snap = provider.rows_snapshot();
        let slot_row = snap
            .iter()
            .find(|r| crate::row_origin::RowOrigin::from_row(r).is_creation_placeholder())
            .expect("main-panel creation slot present");
        assert_eq!(
            slot_row.get("parent_id").and_then(|v| v.as_string()),
            Some("block:page")
        );
    }

    #[test]
    fn a_read_only_focus_root_appends_no_creation_slot() {
        let page = holon_api::EntityUri::block("recipe-page");
        let slot = VirtualChildSlot {
            parent_id: Some(holon_api::EntityUri::block("default-main-panel")),
            allow_root_creation: false,
            parent_is_explicit: false,
        };
        let provider = AppendedRowsProvider::creation_slot(
            Arc::new(FixedRows(vec![
                row_with_parent("block:recipe-page", "block:root-layout"),
                row_with_parent("block:step-1", "block:recipe-page"),
            ])),
            &slot,
            Arc::new(block_services().with_write_refused(page)),
        );
        assert_eq!(
            provider.rows_snapshot().len(),
            2,
            "a creation slot was offered under a parent the write tier refuses"
        );
    }

    /// An editable top-level-pages list that DOES opt in (`creation_slot:
    /// true`) keeps the "create a new top-level page" slot at the
    /// `no_parent` sentinel.
    #[test]
    fn forest_with_optin_appends_root_creation_slot() {
        let sentinel = holon_api::EntityUri::no_parent();
        let inner = vec![
            row_with_parent("block:pageA", sentinel.as_str()),
            row_with_parent("block:pageB", sentinel.as_str()),
        ];
        let slot = VirtualChildSlot {
            parent_id: Some(holon_api::EntityUri::block("journals")),
            allow_root_creation: true,
            parent_is_explicit: false,
        };
        assert_eq!(appended_row_count(inner, &slot), 1);
    }

    fn enriched(row: DataRow) -> EnrichedRow {
        EnrichedRow::from_raw(row, |_| HashMap::new())
    }

    fn remote_origin() -> ChangeOrigin {
        ChangeOrigin::Remote {
            operation_id: None,
            trace_id: None,
        }
    }

    /// Simulate production sibling-key minting. Each position applies a
    /// `gen_key_between` against the current neighbours — exactly the call
    /// production makes when a real child is inserted between two siblings.
    /// Repeated insertions at the same slot grow longer hex keys ("7F80", …),
    /// tail insertions mint after-keys, giving a diverse, prod-faithful set.
    fn mint_fractional_keys(positions: &[usize]) -> Vec<String> {
        use holon_core::fractional_index::gen_key_between;
        let mut keys: Vec<String> = Vec::new();
        for &raw_pos in positions {
            let pos = raw_pos % (keys.len() + 1);
            let prev = if pos == 0 {
                None
            } else {
                Some(keys[pos - 1].as_str())
            };
            let next = keys.get(pos).map(|s| s.as_str());
            let k = gen_key_between(prev, next).expect("gen_key_between mints a valid key"); // ALLOW(order_minting): test-only reproduction of the order owner's sibling-key
            // minting to prove the virtual-slot sort contract
            keys.insert(pos, k);
        }
        keys
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config {
            failure_persistence: None,
            ..proptest::test_runner::Config::default()
        })]

        /// The creation slot stands after every real sibling, whatever the
        /// direction of the view's sort key.
        #[test]
        fn virtual_child_sort_key_sorts_after_any_fractional_index_key(
            positions in proptest::collection::vec(0usize..8usize, 1..40),
        ) {
            // Pull the virtual row's sort_key from an ACTUAL constructed
            // provider so the test tracks the real production value.
            let slot = VirtualChildSlot {
                parent_id: Some(EntityUri::block("parent-under-test")),
                allow_root_creation: false,
                parent_is_explicit: false,
            };
            // The creation slot resolves its parent from `inner`'s rows (bug 2A):
            // seed the row of the block itself so a slot row is produced. (An
            // empty inner is not-yet-resolvable → no slot — see `row_origin`
            // tests.)
            let page = row_with_parent("block:parent-under-test", "block:root-layout");
            let inner: Arc<dyn ReactiveRowProvider> = Arc::new(FixedRows(vec![page]));
            let provider = AppendedRowsProvider::creation_slot(inner, &slot, stub_services());
            // The creation slot's row is appended after inner's rows; it is the
            // one whose id parses to a `CreationPlaceholder`.
            let snap = provider.rows_snapshot();
            let slot_row = snap
                .iter()
                .find(|r| {
                    crate::row_origin::RowOrigin::from_row(r).is_creation_placeholder()
                })
                .expect("creation slot row present");

            let mut keys = mint_fractional_keys(&positions);
            // Always include an after-chain off the greatest key so far (the
            // highest keys production mints) and the column default, the two
            // hardest cases for "sorts last" to satisfy. The chain must start
            // from a MINTED key: the default is not a position and cannot be
            // anchored on.
            let mut hi = keys
                .iter()
                .max()
                .cloned()
                .unwrap_or_else(|| holon_core::fractional_index::gen_key_between(None, None).expect("gen_key_between mints a valid key")); // ALLOW(order_minting): test-only reproduction of the order owner's minting to prove the virtual-slot sort contract
            for _ in 0..5 {
                hi = holon_core::fractional_index::gen_key_after(&hi).expect("gen_key_after mints a valid key"); // ALLOW(order_minting): test-only reproduction of the order owner's after-key minting to prove the virtual-slot sort contract
                keys.push(hi.clone());
            }
            keys.push(holon_core::fractional_index::default_sort_key());

            for descending in [false, true] {
                let sort_key = SortKey { descending, ..SortKey::store_order() };
                for k in &keys {
                    let real =
                        DataRow::from([("sort_key".to_string(), Value::String(k.clone()))]);
                    proptest::prop_assert!(
                        sort_key.rank(slot_row) > sort_key.rank(&real),
                        "the creation slot must stand after the key {k:?} (descending: {descending})"
                    );
                }
            }
        }
    }

    /// The grouped driver carries no id guard of its own — it reaches the row
    /// through `apply_rules_and_interpret_with_ctx`, whose classification is
    /// the one that answers for the column. A lane card over a row whose `id`
    /// names no entity must be that refusal, not a card built from it.
    #[tokio::test]
    async fn grouped_driver_paints_a_refused_row_as_an_error_card() {
        let row_set = ReactiveRowSet::new();
        row_set.set_generation(1);
        for id in ["my task", "block:ok"] {
            row_set.apply_change(
                holon_api::Change::Created {
                    data: enriched(make_row(id, "hello")),
                    origin: remote_origin(),
                },
                1,
            );
        }
        let data_source: Arc<dyn holon_api::ReactiveRowProvider> = Arc::new(row_set);

        let view = ReactiveView::new_grouped(
            CollectionVariant::from_name("board", 0.0).expect("`board` is a registered builtin"),
            data_source,
            RenderExpr::FunctionCall {
                name: "row".to_string(),
                args: vec![],
            },
            "task_state".to_string(),
            "No state".to_string(),
            Vec::new(),
            None,
            None,
            Vec::new(),
        );

        let services: Arc<dyn crate::reactive::BuilderServices> =
            Arc::new(StubBuilderServices::new());
        view.start(services, &tokio::runtime::Handle::current());
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        let cards: Vec<Arc<ReactiveViewModel>> = view
            .items
            .lock_ref()
            .iter()
            .flat_map(|lane| lane.children.clone())
            .collect();

        assert_eq!(cards.len(), 2, "one card per row, refused or not");
        let refused = cards
            .iter()
            .find(|c| c.widget_name().as_deref() == Some("error"))
            .expect("the row whose id names no entity renders an error card");
        let message = refused.prop_str("message").unwrap_or_default();
        assert!(message.contains("my task"), "{message}");
    }

    fn text_of(arg: RenderExpr) -> RenderExpr {
        RenderExpr::FunctionCall {
            name: "text".to_string(),
            args: vec![holon_api::render_types::Arg {
                name: None,
                value: arg,
            }],
        }
    }

    fn x_column() -> RenderExpr {
        RenderExpr::ColumnRef {
            name: "x".to_string(),
        }
    }

    fn x_times_ten() -> RenderExpr {
        text_of(RenderExpr::BinaryOp {
            op: holon_api::render_types::BinaryOperator::Mul,
            left: Box::new(x_column()),
            right: Box::new(RenderExpr::Literal {
                value: Value::Float(10.0),
            }),
        })
    }

    fn row_with_x(x: f64) -> DataRow {
        let mut row = make_row("block:a", "a");
        row.insert("x".to_string(), Value::Float(x));
        row
    }

    async fn started_list(row_set: Arc<ReactiveRowSet>, item_template: RenderExpr) -> ReactiveView {
        let data_source: Arc<dyn holon_api::ReactiveRowProvider> = row_set;
        let view = ReactiveView::new_collection(
            CollectionConfig {
                layout: CollectionVariant::from_name("list", 0.0)
                    .expect("`list` layout is registered as a builtin"),
                item_template,
                sort_key: None,
                virtual_child: None,
                rules: Vec::new(),
                context_root_id: None,
            },
            data_source,
            None,
            None,
        );
        let services: Arc<dyn crate::reactive::BuilderServices> =
            Arc::new(StubBuilderServices::new());
        view.start(services, &tokio::runtime::Handle::current());
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
        view
    }

    /// The node the full interpret path renders for `expr` over `row`.
    fn fully_interpreted(expr: &RenderExpr, row: DataRow) -> ReactiveViewModel {
        use crate::reactive::BuilderServices;
        let ctx = crate::RenderContext::for_row(Arc::new(row));
        StubBuilderServices::new().interpret(expr, &ctx)
    }

    fn assert_renders_as(view: &ReactiveView, expected: &ReactiveViewModel, leg: &str) {
        let items = view.items.lock_ref();
        assert_eq!(items.len(), 1, "{leg}: one row, one node");
        assert_eq!(
            (
                items[0].widget_name(),
                items[0].prop_str("message"),
                items[0].prop_str("content")
            ),
            (
                expected.widget_name(),
                expected.prop_str("message"),
                expected.prop_str("content")
            ),
            "{leg}: the live node must be the node the full interpret path renders; live props: \
             {:?}",
            items[0].props.get_cloned()
        );
    }

    #[tokio::test]
    async fn a_cdc_update_into_an_overflow_renders_the_full_path_error_node() {
        let row_set = Arc::new(ReactiveRowSet::new());
        row_set.set_generation(1);
        row_set.apply_change(
            holon_api::Change::Created {
                data: enriched(row_with_x(1.0)),
                origin: remote_origin(),
            },
            1,
        );
        let view = started_list(row_set.clone(), x_times_ten()).await;

        row_set.apply_change(
            holon_api::Change::Updated {
                id: "block:a".to_string(),
                data: enriched(row_with_x(1e308)),
                origin: remote_origin(),
            },
            1,
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let expected = fully_interpreted(&x_times_ten(), row_with_x(1e308));
        assert_eq!(expected.widget_name().as_deref(), Some("error"));
        assert_renders_as(&view, &expected, "CDC update");
        view.stop();
    }

    /// Reproducer: a single CDC field update on one row should NOT produce a
    /// full `VecDiff::Replace` with all N rows. The flat driver converts
    /// fine-grained diffs to `to_signal_cloned()` which collapses every
    /// per-row update into a full-collection re-emit, causing downstream
    /// GPUI to reconcile the entire view on every minor change.
    #[tokio::test]
    async fn flat_driver_emits_replace_on_single_row_update() {
        let row_set = ReactiveRowSet::new();
        row_set.set_generation(1);

        // Seed 3 rows
        for (id, content) in [("a", "alpha"), ("b", "beta"), ("c", "gamma")] {
            row_set.apply_change(
                holon_api::Change::Created {
                    data: enriched(make_row(id, content)),
                    origin: remote_origin(),
                },
                1,
            );
        }

        let row_set = Arc::new(row_set);
        let data_source: Arc<dyn holon_api::ReactiveRowProvider> = row_set.clone();

        let view = ReactiveView::new_collection(
            CollectionConfig {
                layout: CollectionVariant::from_name("list", 0.0)
                    .expect("`list` layout is registered as a builtin"),
                item_template: RenderExpr::FunctionCall {
                    name: "row".to_string(),
                    args: vec![],
                },
                sort_key: None,
                virtual_child: None,
                rules: Vec::new(),
                context_root_id: None,
            },
            data_source,
            None,
            None,
        );

        let services: Arc<dyn crate::reactive::BuilderServices> =
            Arc::new(StubBuilderServices::new());

        view.start(services, &tokio::runtime::Handle::current());

        // Let the driver process the initial Replace.
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        // Subscribe to the items signal vec AFTER initial population.
        let signal = view.items.signal_vec_cloned();

        // Collect VecDiff events into a shared vec.
        let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let events_clone = events.clone();
        let collector = signal.for_each(move |diff| {
            let tag = match &diff {
                VecDiff::Replace { values } => format!("Replace({})", values.len()),
                VecDiff::InsertAt { index, .. } => format!("InsertAt({index})"),
                VecDiff::UpdateAt { index, .. } => format!("UpdateAt({index})"),
                VecDiff::RemoveAt { index } => format!("RemoveAt({index})"),
                VecDiff::Push { .. } => "Push".to_string(),
                VecDiff::Pop {} => "Pop".to_string(),
                VecDiff::Clear {} => "Clear".to_string(),
                VecDiff::Move { .. } => "Move".to_string(),
            };
            events_clone.lock().unwrap().push(tag);
            async {}
        });

        let _collector_handle = tokio::spawn(collector);

        // Let the collector subscribe and receive any initial snapshot.
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
        events.lock().unwrap().clear();

        // Now apply a SINGLE field update to row "b".
        row_set.apply_change(
            holon_api::Change::Updated {
                id: "b".to_string(),
                data: enriched(make_row("b", "beta-updated")),
                origin: remote_origin(),
            },
            1,
        );

        // Let the driver process the CDC event.
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let collected = events.lock().unwrap().clone();
        eprintln!("[flat_driver_churn_test] events after single update: {collected:?}");

        let has_replace = collected.iter().any(|e| e.starts_with("Replace"));
        assert!(
            !has_replace,
            "Flat driver emitted VecDiff::Replace on a single-row update — expected a targeted \
             UpdateAt instead. Events: {collected:?}"
        );
        let has_update = collected.iter().any(|e| e.starts_with("UpdateAt"));
        assert!(
            has_update,
            "Expected flat driver to emit VecDiff::UpdateAt for a single-row update. Events: \
             {collected:?}"
        );

        view.stop();
    }

    /// dogfood #6 row 34 (flat-driver half): the STREAMING `list` collection —
    /// the journal feed's own render path (`block:journals::render::0`) — must
    /// honor the `-`-prefixed DESCENDING sort convention. Rows arrive
    /// ASCENDING; `sort_key = "-content"` must render them NEWEST-FIRST.
    #[tokio::test]
    async fn flat_driver_honors_descending_sort_key_prefix() {
        crate::shadow_builders::register_render_dsl_widget_names();

        let row_set = ReactiveRowSet::new();
        row_set.set_generation(1);
        // Arrive in ascending / mixed order (10 last, as in the aged vault).
        for content in [
            "2026-07-11",
            "2026-07-12",
            "2026-07-13",
            "2026-07-15",
            "2026-07-16",
            "2026-07-10",
        ] {
            row_set.apply_change(
                holon_api::Change::Created {
                    data: enriched(make_row(content, content)),
                    origin: remote_origin(),
                },
                1,
            );
        }
        let row_set = Arc::new(row_set);
        let data_source: Arc<dyn holon_api::ReactiveRowProvider> = row_set.clone();

        let item_template = holon_api::render_dsl::parse_render_dsl(r#"text(col("content"))"#)
            .expect("item_template parses");

        let view = ReactiveView::new_collection(
            CollectionConfig {
                layout: CollectionVariant::from_name("list", 0.0).expect("`list` layout"),
                item_template,
                sort_key: Some(SortKey::parse("-content").unwrap()),
                virtual_child: None,
                rules: Vec::new(),
                context_root_id: None,
            },
            data_source,
            None,
            None,
        );

        let services: Arc<dyn crate::reactive::BuilderServices> =
            Arc::new(StubBuilderServices::new());
        view.start(services, &tokio::runtime::Handle::current());
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let order: Vec<String> = view
            .items
            .lock_ref()
            .iter()
            .filter_map(|n| n.prop_str("content"))
            .collect();
        view.stop();

        assert_eq!(
            order,
            vec![
                "2026-07-16",
                "2026-07-15",
                "2026-07-13",
                "2026-07-12",
                "2026-07-11",
                "2026-07-10",
            ],
            "streaming `list` must sort NEWEST-FIRST for sort_key=\"-content\" (DESC by content); \
             got {order:?}"
        );
    }

    /// Dogfood (Martin, 2026-08-20): the live journals feed showed the SAME day
    /// (`2026-08-20`) as TWO adjacent day sections, and healed on restart.
    ///
    /// `create_flat_driver` keeps ONE `entries` vec serving two incompatible
    /// roles: it is the index-addressed mirror of the upstream
    /// `keyed_rows_signal_vec` (a `VecDiff`'s `index` addresses it directly),
    /// AND the buffer `full_rebuild` sorts by `sort_key`. Sorting it IN PLACE
    /// permutes it away from upstream's order, so the NEXT `UpdateAt { index }`
    /// writes the updated row over an unrelated entry: that entry's day
    /// vanishes and the updated day appears twice — adjacent, once
    /// re-sorted.
    ///
    /// Prod sequence reproduced here: the feed boots sorted (`ORDER BY content
    /// DESC`, indices aligned), the `daily_journal` rule mints the new day at
    /// the midnight rollover (arrives as a trailing `Push` → the rebuild's
    /// sort moves it to the FRONT and breaks alignment), then the org
    /// write-back of `Journals/<day>.org` updates that same block
    /// (`UpdateAt` at its upstream trailing index → clobbers the OLDEST
    /// day).
    #[tokio::test]
    async fn flat_driver_sorted_feed_survives_update_after_reorder() {
        crate::shadow_builders::register_render_dsl_widget_names();

        let row_set = ReactiveRowSet::new();
        row_set.set_generation(1);
        // Boot snapshot: already newest-first, exactly as `SELECT * FROM
        // journal_feed ORDER BY content DESC` delivers it.
        for content in ["2026-08-19", "2026-08-18", "2026-08-17"] {
            row_set.apply_change(
                holon_api::Change::Created {
                    data: enriched(make_row(content, content)),
                    origin: remote_origin(),
                },
                1,
            );
        }
        let row_set = Arc::new(row_set);
        let data_source: Arc<dyn holon_api::ReactiveRowProvider> = row_set.clone();

        let item_template = holon_api::render_dsl::parse_render_dsl(r#"text(col("content"))"#)
            .expect("item_template parses");

        let view = ReactiveView::new_collection(
            CollectionConfig {
                layout: CollectionVariant::from_name("list", 0.0).expect("`list` layout"),
                item_template,
                sort_key: Some(SortKey::parse("-content").unwrap()),
                virtual_child: None,
                rules: Vec::new(),
                context_root_id: None,
            },
            data_source,
            None,
            None,
        );

        let services: Arc<dyn crate::reactive::BuilderServices> =
            Arc::new(StubBuilderServices::new());
        view.start(services, &tokio::runtime::Handle::current());
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Midnight rollover: `daily_journal` mints today's page. It arrives at
        // the END of the upstream vec; the sort renders it FIRST.
        row_set.apply_change(
            holon_api::Change::Created {
                data: enriched(make_row("2026-08-20", "2026-08-20")),
                origin: remote_origin(),
            },
            1,
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        // Org write-back of `Journals/2026-08-20.org` re-emits the same block
        // with a fresh `updated_at` — a REAL field change, so it is not
        // swallowed by the `set_neq` CDC-echo suppressor.
        let mut written_back = make_row("2026-08-20", "2026-08-20");
        written_back.insert("updated_at".to_string(), Value::String("1".to_string()));
        row_set.apply_change(
            holon_api::Change::Updated {
                id: "2026-08-20".to_string(),
                data: enriched(written_back),
                origin: remote_origin(),
            },
            1,
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        let order: Vec<String> = view
            .items
            .lock_ref()
            .iter()
            .filter_map(|n| n.prop_str("content"))
            .collect();
        view.stop();

        assert_eq!(
            order,
            vec!["2026-08-20", "2026-08-19", "2026-08-18", "2026-08-17"],
            "a sorted streaming `list` must stay a faithful mirror of its upstream row set across \
             an update that follows a sort-induced reorder — no day duplicated, none lost; got \
             {order:?}"
        );
    }

    /// One generated CDC step: which row, what it becomes, and what happens to
    /// it. The op is a REQUEST — `drive_sorted_collection` maps it against the
    /// live model so only VALID changes reach the driver (no update of a row
    /// that does not exist), which is what the CDC stream itself guarantees.
    #[derive(Clone, Copy, Debug)]
    enum RowOp {
        /// Create the row, or — if it is already live — re-sort it by writing a
        /// new sort value. Both are the same request: "this row exists, with
        /// this value".
        Upsert {
            slot: usize,
            value: usize,
        },
        Delete {
            slot: usize,
        },
    }

    /// Upserts outnumber deletes 3:1 so a case builds up a populated
    /// collection to reorder rather than emptying itself. The slot and value
    /// domains are small and deliberately unequal: 5 identities against 3 sort
    /// values, so reorders and ties are frequent inside a short sequence.
    fn arb_row_op() -> impl proptest::strategy::Strategy<Value = RowOp> {
        use proptest::strategy::Strategy;
        proptest::prop_oneof![
            3 => (0usize..5, 0usize..3)
                .prop_map(|(slot, value)| RowOp::Upsert { slot, value }),
            1 => (0usize..5).prop_map(|slot| RowOp::Delete { slot }),
        ]
    }

    /// A row of the generated collection: `id` is the stable identity the
    /// oracle reads back, `sortval` is the ONLY thing the collection sorts on.
    /// They are separate columns on purpose — the sort value has a deliberately
    /// tiny domain so ties (and therefore tie-break ordering) are common, while
    /// identity stays unique so a duplicated or dropped row is unambiguous.
    fn sortable_row(slot: usize, value: usize) -> DataRow {
        let mut row = DataRow::new();
        row.insert("id".to_string(), Value::String(format!("row-{slot}")));
        row.insert("sortval".to_string(), Value::String(format!("v{value}")));
        row
    }

    /// The MODEL's order: the live rows, sorted the way a sorted collection is
    /// defined to render them. Deliberately computed from an independently
    /// maintained map — the property is that the driver's index-addressed
    /// mirror stays faithful, NOT that the comparator is correct, so sharing
    /// the comparator with production is what isolates the mirror.
    fn model_order(
        model: &std::collections::BTreeMap<String, Arc<DataRow>>,
        spec: &str,
    ) -> Vec<String> {
        let sort_key = SortKey::parse(spec).expect("the spec names a column");
        let mut rows: Vec<(holon_api::EntityUri, Arc<DataRow>)> = model
            .values()
            .map(|row| {
                let uri = holon_api::data_row_entity_uri(row).expect("generated row carries an id");
                (uri, row.clone())
            })
            .collect();
        rows.sort_by_cached_key(|(key, row)| (sort_key.rank(row), key.clone()));
        rows.iter()
            .map(|(_, row)| {
                row.get("id")
                    .and_then(|v| v.as_string())
                    .expect("generated row carries an id")
                    .to_string()
            })
            .collect()
    }

    /// Drive `ops` through a live sorted collection, checking convergence after
    /// EVERY step. Returns `Err` with the first divergence.
    ///
    /// Settle-then-assert: each step polls until the rendered order matches the
    /// model, up to a generous timeout, and only then compares. A reactive
    /// collection's contract is EVENTUAL — a slow machine must not fail the
    /// test — but a mirror that has desynchronised never converges, so it
    /// spends the timeout and reports the order it is stuck in.
    async fn drive_sorted_collection(
        ops: &[RowOp],
        spec: &str,
        handle: &tokio::runtime::Handle,
    ) -> Result<(), String> {
        crate::shadow_builders::register_render_dsl_widget_names();

        let row_set = ReactiveRowSet::new();
        row_set.set_generation(1);
        let row_set = Arc::new(row_set);
        let data_source: Arc<dyn holon_api::ReactiveRowProvider> = row_set.clone();

        // Renders the row's IDENTITY, so the observed sequence names exactly
        // which row landed where — a swap of two equal-`sortval` rows is
        // legitimate, a duplicated or missing id never is.
        let item_template = holon_api::render_dsl::parse_render_dsl(r#"text(col("id"))"#)
            .expect("item_template parses");

        let view = ReactiveView::new_collection(
            CollectionConfig {
                layout: CollectionVariant::from_name("list", 0.0).expect("`list` layout"),
                item_template,
                sort_key: Some(SortKey::parse(spec).expect("the spec names a column")),
                virtual_child: None,
                rules: Vec::new(),
                context_root_id: None,
            },
            data_source,
            None,
            None,
        );
        let services: Arc<dyn crate::reactive::BuilderServices> =
            Arc::new(StubBuilderServices::new());
        view.start(services, handle);

        let mut model: std::collections::BTreeMap<String, Arc<DataRow>> =
            std::collections::BTreeMap::new();

        for (step, op) in ops.iter().enumerate() {
            match *op {
                RowOp::Upsert { slot, value } => {
                    let row = sortable_row(slot, value);
                    let id = format!("row-{slot}");
                    let change = if model.contains_key(&id) {
                        holon_api::Change::Updated {
                            id: id.clone(),
                            data: enriched(row.clone()),
                            origin: remote_origin(),
                        }
                    } else {
                        holon_api::Change::Created {
                            data: enriched(row.clone()),
                            origin: remote_origin(),
                        }
                    };
                    model.insert(id, Arc::new(row));
                    row_set.apply_change(change, 1);
                }
                RowOp::Delete { slot } => {
                    let id = format!("row-{slot}");
                    // A delete of a row that is not live is not a change the
                    // CDC stream can emit; skip rather than model it.
                    if model.remove(&id).is_none() {
                        continue;
                    }
                    row_set.apply_change(
                        holon_api::Change::Deleted {
                            id,
                            origin: remote_origin(),
                        },
                        1,
                    );
                }
            }

            let expected = model_order(&model, spec);
            let mut observed = Vec::new();
            for _ in 0..100 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                observed = view
                    .items
                    .lock_ref()
                    .iter()
                    .filter_map(|n| n.prop_str("content"))
                    .collect();
                if observed == expected {
                    break;
                }
            }
            if observed != expected {
                view.stop();
                return Err(format!(
                    "step {step} ({op:?}) under sort_key {spec:?}: the collection never converged \
                     on its row set.\n  expected: {expected:?}\n  observed: {observed:?}\n  ops so \
                     far: {:?}",
                    &ops[..=step],
                ));
            }
        }
        view.stop();
        Ok(())
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config {
            // Each case boots a live collection and settles after every step.
            // Measured: 48 cases ≈ 3s, which keeps this inside the crate's
            // ordinary test run rather than needing a lane of its own.
            cases: 48,
            failure_persistence: None,
            ..proptest::test_runner::Config::default()
        })]

        /// THE convergence contract of a SORTED streaming collection: after
        /// every CDC change, `create_flat_driver` must render exactly the live
        /// row set in sorted order — no row duplicated, none lost.
        ///
        /// This is the property the duplicate-day dogfood bug of 2026-08-20 is
        /// one instance of (see
        /// [`flat_driver_sorted_feed_survives_update_after_reorder`], the
        /// hand-authored pin for that exact sequence). The mechanism it guards:
        /// `entries` is the index-addressed mirror of the upstream keyed rows —
        /// every `VecDiff` arm writes it at an UPSTREAM index — while
        /// `full_rebuild` needs a DISPLAY-ordered view of the same rows. Sorting
        /// the mirror itself satisfies the second role and destroys the first,
        /// and the corruption only shows up on the NEXT indexed delta. A single
        /// example pins one path to that state; this reaches the others
        /// (`InsertAt`/`RemoveAt`/`Pop` after an arbitrary reorder) and shrinks
        /// any failure to a minimal sequence.
        ///
        /// Generated at the `Change` level, not by synthesising `VecDiff`s:
        /// `Change` is what production feeds the provider, and the provider
        /// decides which diff arm that becomes. Hand-built diffs would test an
        /// input production never produces.
        ///
        /// UNSORTED collections are deliberately out of scope: with no
        /// `sort_key` the driver never reorders, so display order IS upstream
        /// order and the mirror has nothing to desynchronise from.
        #[test]
        fn sorted_collection_converges_on_its_row_set_after_every_change(
            ops in proptest::collection::vec(arb_row_op(), 1..14),
            descending in proptest::bool::ANY,
        ) {
            let spec = if descending { "-sortval" } else { "sortval" };
            let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
            let handle = runtime.handle().clone();
            let outcome = runtime.block_on(drive_sorted_collection(&ops, spec, &handle));
            if let Err(divergence) = outcome {
                proptest::prop_assert!(false, "{}", divergence);
            }
        }
    }

    /// Increment B smallest-first-step (also validates Increment G's premise):
    /// the [`AppendedRowsProvider::placement`] (`LiveCell`) case injects a
    /// LIVE second occurrence of block `L` under an anchor collection that
    /// does not contain `L`, DERIVED FROM `L`'s own row cell
    /// — so a write to the canonical block propagates to the placed occurrence
    /// with no copy (the shared-cell model, ADR 0015 §1a). Proves the
    /// wrapper-injection mechanism and the data half of the identity
    /// reframe without touching the store.
    /// The creation affordance's template is EDITOR-FREE, and that is the whole
    /// safety property: with no `editable_text` there is no caret to sit in a
    /// row that is not a block, hence no breadcrumb lookup of an id with no
    /// path, no silently swallowed indent, and no Enter that has to mean
    /// something special (ruling C + sub-ruling B).
    ///
    /// This asserts the TEMPLATE, so it holds for every consumer of it. Which
    /// rows get handed this template is asserted separately, and only for the
    /// snapshot path — see
    /// `sidebar_creation_slot::the_creation_affordance_mounts_no_editor`
    /// and the disclosure in lane-report-36.md.
    #[test]
    fn the_creation_affordance_template_interprets_without_any_editor() {
        let services: Arc<dyn crate::reactive::BuilderServices> =
            Arc::new(StubBuilderServices::new());

        let mut row = DataRow::new();
        row.insert("id".into(), Value::String("block:__virtual:page-1".into()));
        row.insert("parent_id".into(), Value::String("block:page-1".into()));
        let row = Arc::new(row);

        let node = services.interpret(
            &creation_affordance_template(),
            &crate::RenderContext::for_row(row),
        );

        fn names(n: &ReactiveViewModel, out: &mut Vec<String>) {
            if let Some(name) = n.widget_name() {
                out.push(name);
            }
            for c in &n.children {
                names(c, out);
            }
        }
        let mut widgets = Vec::new();
        names(&node, &mut widgets);

        assert!(
            !widgets.iter().any(|w| w == "editable_text"),
            "the affordance template must mount NO editor; got {widgets:?}"
        );
        assert!(
            widgets.iter().any(|w| w == "selectable"),
            "the affordance must be selectable so focus can reach it and be turned into a \
             birth; got {widgets:?}"
        );
    }

    /// The read-only advice template (ADR 0021 v1): a `Placed` advice row must
    /// interpret to a selectable (click-through) row of read-only content + a
    /// `dismiss_advice` op_button — and MUST NOT contain an `editable_text` /
    /// `render_entity` (the collection's normal editable path).
    #[test]
    fn advice_readonly_template_interprets_without_editable_and_with_dismiss() {
        let services: Arc<dyn crate::reactive::BuilderServices> =
            Arc::new(StubBuilderServices::new());

        // A synthesized advice row carries the columns the template binds:
        // id (lesson, click-through target), content, target_id/anchor_id
        // (dismiss dispatch), parent_id (anchor placement).
        let mut row = DataRow::new();
        row.insert("id".into(), Value::String("block:lessonA".into()));
        row.insert("content".into(), Value::String("a woven lesson".into()));
        row.insert("target_id".into(), Value::String("block:lessonA".into()));
        row.insert("anchor_id".into(), Value::String("block:task1".into()));
        row.insert("parent_id".into(), Value::String("block:task1".into()));
        let row = Arc::new(row);

        let expr = advice_readonly_template();
        let ctx = crate::RenderContext::for_row(row);
        let node = services.interpret(&expr, &ctx);

        // Collect every widget name + find the op_button / selectable nodes.
        fn walk<'a>(
            n: &'a ReactiveViewModel,
            names: &mut Vec<String>,
            out: &mut Vec<&'a ReactiveViewModel>,
        ) {
            if let Some(name) = n.widget_name() {
                names.push(name);
            }
            out.push(n);
            for c in &n.children {
                walk(c, names, out);
            }
        }
        let mut names = Vec::new();
        let mut nodes = Vec::new();
        walk(&node, &mut names, &mut nodes);

        assert!(
            names.iter().any(|n| n == "selectable"),
            "has selectable: {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "op_button"),
            "has op_button: {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "text"),
            "has read-only text: {names:?}"
        );
        assert!(
            !names
                .iter()
                .any(|n| n == "editable_text" || n == "render_entity"),
            "read-only: NO editable_text / render_entity, got {names:?}"
        );

        // The op_button carries the dismiss op name.
        let dismiss = nodes
            .iter()
            .find(|n| n.widget_name().as_deref() == Some("op_button"))
            .expect("op_button node present");
        assert_eq!(
            dismiss
                .props
                .lock_ref()
                .get("op_name")
                .and_then(|v| v.as_string()),
            Some("dismiss_advice"),
            "op_button dispatches dismiss_advice"
        );

        // The selectable carries the click-through navigation.focus action
        // bound to the canonical lesson id.
        let selectable = nodes
            .iter()
            .find(|n| n.widget_name().as_deref() == Some("selectable"))
            .expect("selectable node present");
        let nav = selectable
            .operations
            .iter()
            .find(|w| w.descriptor.entity_name.as_str() == "navigation")
            .expect("selectable has a navigation action");
        assert_eq!(
            nav.descriptor.name, "focus",
            "click-through = navigation.focus"
        );
        assert_eq!(
            nav.descriptor
                .bound_params
                .get("block_id")
                .and_then(|v| v.as_string()),
            Some("block:lessonA"),
            "click-through targets the CANONICAL lesson id"
        );
    }

    #[tokio::test]
    async fn appended_rows_provider_injects_live_second_occurrence() {
        use futures::StreamExt;
        use futures_signals::signal::Mutable;
        use futures_signals::signal::SignalExt;
        use futures_signals::signal_vec::SignalVecExt;

        // A minimal anchor-collection provider holding ONE unrelated row (it
        // does NOT contain L → the bare-id suffix key cannot collide yet).
        struct MockProvider(Vec<Arc<DataRow>>);
        impl ReactiveRowProvider for MockProvider {
            fn rows_snapshot(&self) -> Vec<Arc<DataRow>> {
                self.0.clone()
            }
            fn rows_signal_vec(
                &self,
            ) -> std::pin::Pin<
                Box<dyn futures_signals::signal_vec::SignalVec<Item = Arc<DataRow>> + Send>,
            > {
                Box::pin(futures_signals::signal_vec::always(self.0.clone()))
            }
            fn keyed_rows_signal_vec(
                &self,
            ) -> std::pin::Pin<
                Box<
                    dyn futures_signals::signal_vec::SignalVec<
                            Item = (holon_api::RowKey, Arc<DataRow>),
                        > + Send,
                >,
            > {
                let keyed: Vec<_> = self
                    .0
                    .iter()
                    .map(|r| {
                        (
                            (
                                holon_api::data_row_entity_uri(r).expect("row has id"),
                                holon_api::Occurrence::Canonical,
                            ),
                            r.clone(),
                        )
                    })
                    .collect();
                Box::pin(futures_signals::signal_vec::always(keyed))
            }
            fn cache_identity(&self) -> u64 {
                0
            }
        }

        let anchor = EntityUri::block("panel-b");
        let inner: Arc<dyn ReactiveRowProvider> =
            Arc::new(MockProvider(vec![Arc::new(make_row("other", "other"))]));

        let l = EntityUri::block("c1");
        // L's canonical live row cell — what `ReactiveRowSet::row_mutable`
        // hands out.
        let source = Mutable::new(Arc::new(make_row("c1", "c1")));

        let placed =
            AppendedRowsProvider::placement(inner, l.clone(), anchor.clone(), source.read_only());

        // ── Structure: snapshot = anchor row + one placed occurrence of L ──
        let snap = placed.rows_snapshot();
        assert_eq!(snap.len(), 2, "anchor row + placed occurrence");
        let placed_row = &snap[1];
        assert_eq!(
            holon_api::data_row_entity_uri(placed_row).as_ref(),
            Some(&l),
            "placed row id stays canonical L → edits route to canonical (ADR 0015 rule 3)"
        );
        assert_eq!(
            placed_row.get("parent_id").and_then(|v| v.as_string()),
            Some("block:panel-b"),
            "placed row parent_id = display-local anchor (rule 1, never merged)"
        );
        assert_eq!(
            placed_row.get("content").and_then(|v| v.as_string()),
            Some("c1"),
            "placed occurrence shows canonical content"
        );

        // ── Liveness (SIGNAL): a write to the canonical cell re-emits the
        // suffix,    so the render pipeline sees the placed occurrence update —
        // the    shared-cell dividend, no `converge_input` reconciliation. ──
        // The placed occurrence keys `(l, Placed(occ))`, so match on the entity
        // part of the widened key.
        let l_content = |v: &Vec<(holon_api::RowKey, Arc<DataRow>)>| {
            v.iter().find(|((id, _), _)| id == &l).and_then(|(_, r)| {
                r.get("content")
                    .and_then(|c| c.as_string())
                    .map(str::to_string)
            })
        };
        let mut stream = placed
            .keyed_rows_signal_vec()
            .to_signal_cloned()
            .to_stream();

        let initial = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
            .await
            .expect("initial emission within 2s")
            .expect("stream open");
        assert_eq!(
            l_content(&initial).as_deref(),
            Some("c1"),
            "initial placed content mirrors canonical"
        );

        source.set(Arc::new(make_row("c1", "c1-edited")));

        let updated = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
            .await
            .expect("re-emission after canonical write within 2s")
            .expect("stream open");
        assert_eq!(
            l_content(&updated).as_deref(),
            Some("c1-edited"),
            "placed occurrence tracks the canonical block's live cell (converged by construction)"
        );
    }

    /// A keyed provider whose diff stream the test scripts directly, so the
    /// tree driver sees an exact `VecDiff` sequence rather than whatever a
    /// `ReactiveRowSet` happens to emit.
    struct ScriptedRows(MutableVec<(holon_api::RowKey, Arc<DataRow>)>);

    impl ReactiveRowProvider for ScriptedRows {
        fn rows_snapshot(&self) -> Vec<Arc<DataRow>> {
            self.0.lock_ref().iter().map(|(_, r)| r.clone()).collect()
        }
        fn rows_signal_vec(
            &self,
        ) -> std::pin::Pin<
            Box<dyn futures_signals::signal_vec::SignalVec<Item = Arc<DataRow>> + Send>,
        > {
            use futures_signals::signal_vec::SignalVecExt;
            Box::pin(self.0.signal_vec_cloned().map(|(_, r)| r))
        }
        fn keyed_rows_signal_vec(
            &self,
        ) -> std::pin::Pin<
            Box<
                dyn futures_signals::signal_vec::SignalVec<Item = (holon_api::RowKey, Arc<DataRow>)>
                    + Send,
            >,
        > {
            Box::pin(self.0.signal_vec_cloned())
        }
        fn cache_identity(&self) -> u64 {
            0
        }
    }

    fn keyed(row: Arc<DataRow>) -> (holon_api::RowKey, Arc<DataRow>) {
        (
            (
                holon_api::data_row_entity_uri(&row).expect("row has id"),
                holon_api::Occurrence::Canonical,
            ),
            row,
        )
    }

    /// Deterministic settle: yield to the spawned driver task until it has
    /// reached the observable state, instead of a fixed sleep that couples
    /// correctness to CPU scheduling.
    async fn settle_until(mut ready: impl FnMut() -> bool, desc: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !ready() {
            assert!(
                std::time::Instant::now() < deadline,
                "tree driver did not settle within 10s waiting for {desc}",
            );
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    }

    fn start_tree_view(data_source: Arc<dyn holon_api::ReactiveRowProvider>) -> ReactiveView {
        let view = ReactiveView::new_collection(
            CollectionConfig {
                layout: CollectionVariant::from_name("tree", 0.0)
                    .expect("`tree` layout is registered as a builtin"),
                item_template: RenderExpr::FunctionCall {
                    name: "row".to_string(),
                    args: vec![],
                },
                sort_key: None,
                virtual_child: None,
                rules: Vec::new(),
                context_root_id: None,
            },
            data_source,
            None,
            None,
        );
        let services: Arc<dyn crate::reactive::BuilderServices> =
            Arc::new(StubBuilderServices::new());
        view.start(services, &tokio::runtime::Handle::current());
        view
    }

    /// Page navigation empties the provider in one step while the driver still
    /// holds a backlog of `RemoveAt` diffs — provider and `row_map` disagree at
    /// every intermediate diff, but converge once the backlog drains. Judging
    /// the pair per diff turned one navigation into a 300+ ERROR storm; judging
    /// it at the settle boundary must stay silent.
    #[tokio::test]
    async fn page_drain_does_not_report_tree_desync() {
        crate::shadow_builders::register_render_dsl_widget_names();
        const N: usize = 24;

        let rows = MutableVec::new();
        rows.lock_mut().replace_cloned(
            (0..N)
                .map(|i| keyed(Arc::new(make_row(&format!("b{i}"), "seeded"))))
                .collect(),
        );
        let source = Arc::new(ScriptedRows(rows.clone()));
        let view = start_tree_view(source.clone());

        settle_until(|| view.items.lock_ref().len() == N, "N rows seeded").await;
        assert_eq!(
            view.items.lock_ref().len(),
            N,
            "seeding must not be vacuous"
        );

        // No await between removals: the provider snapshot empties in one go
        // while the driver task, on this current-thread runtime, cannot run.
        for _ in 0..N {
            rows.lock_mut().remove(0);
        }

        settle_until(|| view.items.lock_ref().is_empty(), "backlog drained").await;
        assert!(
            view.items.lock_ref().is_empty(),
            "the drain must actually have removed every row"
        );
        assert_eq!(
            view.probe
                .desync_records
                .load(std::sync::atomic::Ordering::Relaxed),
            0,
            "draining a {N}-row page reported a provider/row_map divergence, but the driver \
             converged"
        );

        view.stop();
    }

    /// The settle-boundary probe must still bite: a diff the driver never
    /// applies leaves `row_map` permanently short of the provider, and that
    /// survives the drain-and-resample confirmation.
    #[tokio::test]
    async fn a_persistent_provider_row_map_divergence_still_reports() {
        crate::shadow_builders::register_render_dsl_widget_names();

        let rows = MutableVec::new();
        rows.lock_mut()
            .replace_cloned(vec![keyed(Arc::new(make_row("b0", "seeded")))]);
        let source = Arc::new(ScriptedRows(rows.clone()));
        let view = start_tree_view(source.clone());

        settle_until(|| view.items.lock_ref().len() == 1, "seed row").await;
        view.probe
            .suppress_next_diffs
            .store(1, std::sync::atomic::Ordering::Relaxed);

        rows.lock_mut()
            .push_cloned(keyed(Arc::new(make_row("b1", "never applied"))));

        // The probe runs in the same driver wake as the suppressed diff, with
        // no await in between — so an observed counter of 0 means it has run.
        settle_until(
            || {
                view.probe
                    .suppress_next_diffs
                    .load(std::sync::atomic::Ordering::Relaxed)
                    == 0
            },
            "the suppressed diff to reach the driver",
        )
        .await;
        view.probe
            .suppress_next_diffs
            .store(0, std::sync::atomic::Ordering::Relaxed);

        assert_eq!(
            source.rows_snapshot().len(),
            2,
            "the provider must hold the new row — otherwise nothing diverges"
        );
        assert!(
            view.probe
                .desync_records
                .load(std::sync::atomic::Ordering::Relaxed)
                >= 1,
            "a row the provider holds never reached row_map and stayed missing, yet the \
             settle-boundary probe recorded nothing"
        );

        view.stop();
    }

    /// One write to the parent space of a partitioned view.
    #[derive(Clone, Copy, Debug)]
    struct SpaceWrite {
        width: Option<u16>,
        /// `Mutable::set`, which marks a change also for the shown value;
        /// else `ReactiveView::set_space`, which writes only a new one.
        marks_always: bool,
    }

    /// One run of the driver to idle.
    #[derive(Clone, Debug)]
    struct SpaceTurn {
        /// Written while the driver is idle.
        idle: Vec<SpaceWrite>,
        /// Written after the driver took an emission, before it reads the
        /// space.
        in_hold: Option<SpaceWrite>,
        /// Written while the driver interprets its n-th column (modulo their
        /// number).
        in_interpret: Option<(usize, SpaceWrite)>,
    }

    #[derive(Clone, Debug)]
    struct PartitionedTurns {
        weights: Vec<u8>,
        initial: Option<u16>,
        turns: Vec<SpaceTurn>,
    }

    fn arb_partitioned_turns() -> impl proptest::strategy::Strategy<Value = PartitionedTurns> {
        use proptest::prelude::*;
        let width = || prop::option::of(prop::sample::select(vec![120u16, 300, 700, 1400]));
        let write = move || {
            (width(), any::<bool>()).prop_map(|(width, marks_always)| SpaceWrite {
                width,
                marks_always,
            })
        };
        let turn = (
            prop::collection::vec(write(), 0..=2),
            prop::option::of(write()),
            prop::option::of((0usize..4, write())),
        )
            .prop_map(|(idle, in_hold, in_interpret)| SpaceTurn {
                idle,
                in_hold,
                in_interpret,
            });
        (
            prop::collection::vec(1u8..=2, 1..=4),
            width(),
            prop::collection::vec(turn, 1..=4),
        )
            .prop_map(|(weights, initial, turns)| PartitionedTurns {
                weights,
                initial,
                turns,
            })
    }

    fn drive_partitioned_turns(case: &PartitionedTurns) -> Result<(), String> {
        use futures::FutureExt as _;
        use futures::StreamExt as _;
        use futures_signals::signal_vec::SignalVecExt as _;

        type Armed<T> = Arc<Mutex<Option<T>>>;

        let space = |width: Option<u16>| {
            width.map(|width| AvailableSpace {
                width_px: f32::from(width),
                height_px: 600.0,
                width_physical_px: f32::from(width),
                height_physical_px: 600.0,
                scale_factor: 1.0,
            })
        };
        let columns = case.weights.len();
        let weight_total: f32 = case.weights.iter().map(|w| f32::from(*w)).sum();
        let partition = |width: Option<u16>| -> Vec<String> {
            case.weights
                .iter()
                .map(|w| {
                    let share = width.map(|px| f32::from(px) * f32::from(*w) / weight_total);
                    format!("{share:?}")
                })
                .collect()
        };

        let view = ReactiveView::new_partitioned_static(
            Vec::new(),
            case.weights
                .iter()
                .map(|w| {
                    (
                        RenderExpr::FunctionCall {
                            name: "width_column".to_string(),
                            args: vec![],
                        },
                        LayoutHint::Flex {
                            weight: f32::from(*w),
                        },
                    )
                })
                .collect(),
            0.0,
            space(case.initial),
            CollectionVariant::from_name("columns", 0.0).expect("`columns` is registered"),
        );
        let parent = view
            .space_mutable()
            .expect("a partitioned view has a parent space")
            .clone();
        let write = move |w: SpaceWrite| {
            if w.marks_always {
                parent.set(space(w.width));
            } else {
                parent.set_neq(space(w.width));
            }
        };

        let in_hold: Armed<SpaceWrite> = Arc::default();
        *view.probe.on_partitioned_emission.lock().unwrap() = Some(Box::new({
            let (in_hold, write) = (in_hold.clone(), write.clone());
            move || {
                if let Some(w) = in_hold.lock().unwrap().take() {
                    write(w);
                }
            }
        }));

        let in_interpret: Armed<(usize, SpaceWrite)> = Arc::default();
        let mut interpreter = crate::shadow_builders::build_shadow_interpreter();
        interpreter.register("width_column", {
            let (in_interpret, write) = (in_interpret.clone(), write.clone());
            move |ba: crate::render_interpreter::BuilderArgs<'_, ReactiveViewModel>| {
                let mut armed = in_interpret.lock().unwrap();
                match armed.take() {
                    Some((0, w)) => write(w),
                    Some((n, w)) => *armed = Some((n - 1, w)),
                    None => {}
                }
                let shown = ba.ctx.available_space().map(|s| s.width_px);
                ReactiveViewModel::from_widget(
                    "text",
                    HashMap::from([("content".to_string(), Value::String(format!("{shown:?}")))]),
                )
            }
        });

        let mut driver = view.create_driver(Arc::new(
            StubBuilderServices::new().with_interpreter(interpreter),
        ));
        let mut shown = view.items.signal_vec_cloned().to_stream();
        let mut replaces = move || {
            let mut replaces = 0;
            while let Some(Some(diff)) = shown.next().now_or_never() {
                match diff {
                    VecDiff::Replace { .. } => replaces += 1,
                    _ => unreachable!("the partitioned driver only replaces"),
                }
            }
            replaces
        };
        // The rows the subscription starts with.
        replaces();

        let mut width = case.initial;
        let mut emission = true;
        for (i, turn) in case.turns.iter().enumerate() {
            let mut lands = |w: SpaceWrite| {
                let marked = w.marks_always || w.width != width;
                width = w.width;
                marked
            };
            for w in &turn.idle {
                write(*w);
                emission |= lands(*w);
            }
            let mut expected = 0;
            if emission {
                expected = 1;
                *in_hold.lock().unwrap() = turn.in_hold;
                turn.in_hold.map(&mut lands);
                let during = turn.in_interpret.map(|(n, w)| (n % columns, w));
                *in_interpret.lock().unwrap() = during;
                if during.is_some_and(|(_, w)| lands(w)) {
                    expected += 1;
                }
            }
            emission = false;

            if driver.as_mut().now_or_never().is_some() {
                return Err(format!("turn {i}: the driver ended"));
            }
            let columns_shown: Vec<String> = view
                .items
                .lock_ref()
                .iter()
                .map(|c| c.prop_str("content").expect("a width column has content"))
                .collect();
            if columns_shown != partition(width) {
                return Err(format!(
                    "turn {i}: an idle driver shows {columns_shown:?}, not {:?}",
                    partition(width)
                ));
            }
            let rebuilds = replaces();
            if rebuilds != expected {
                return Err(format!(
                    "turn {i}: the columns were built {rebuilds} times, not {expected}"
                ));
            }
        }
        Ok(())
    }

    /// A partitioned view builds its columns once for each space it has to
    /// show, wherever the write lands relative to the driver's emission. The
    /// test polls the driver itself, so the order is the drawn one.
    #[test]
    fn a_partitioned_view_builds_its_columns_once_per_owed_space() {
        crate::shadow_builders::register_render_dsl_widget_names();
        let set = |width| SpaceWrite {
            width: Some(width),
            marks_always: true,
        };
        let turn = |idle: &[SpaceWrite]| SpaceTurn {
            idle: idle.to_vec(),
            in_hold: None,
            in_interpret: None,
        };
        let case = |turns| PartitionedTurns {
            weights: vec![1, 2],
            initial: Some(300),
            turns,
        };
        let found = [
            (
                "a view built for one space and started",
                case(vec![turn(&[])]),
            ),
            (
                "write in the hold",
                case(vec![SpaceTurn {
                    in_hold: Some(set(1400)),
                    ..turn(&[])
                }]),
            ),
            (
                "write while a column is interpreted",
                case(vec![SpaceTurn {
                    in_interpret: Some((1, set(1400))),
                    ..turn(&[])
                }]),
            ),
            (
                "write after idle",
                case(vec![turn(&[]), turn(&[set(1400)])]),
            ),
            (
                "space goes to none",
                case(vec![
                    turn(&[]),
                    turn(&[SpaceWrite {
                        width: None,
                        marks_always: false,
                    }]),
                ]),
            ),
            (
                "same value with set_space",
                case(vec![
                    turn(&[]),
                    turn(&[SpaceWrite {
                        width: Some(300),
                        marks_always: false,
                    }]),
                ]),
            ),
            (
                "two writes before the driver runs",
                case(vec![turn(&[]), turn(&[set(1400), set(700)])]),
            ),
        ];
        let red: Vec<String> = found
            .iter()
            .filter_map(|(name, case)| {
                let outcome = drive_partitioned_turns(case);
                eprintln!("{name}: {case:?}: {outcome:?}");
                outcome.err().map(|e| format!("{name}: {e}"))
            })
            .collect();
        assert!(red.is_empty(), "{}", red.join("\n"));

        proptest::test_runner::TestRunner::new(proptest::test_runner::Config {
            cases: 256,
            failure_persistence: None,
            ..proptest::test_runner::Config::default()
        })
        .run(&arb_partitioned_turns(), |case| {
            eprintln!("{case:?}");
            drive_partitioned_turns(&case).map_err(|e| {
                eprintln!("red: {e}");
                proptest::test_runner::TestCaseError::fail(e)
            })
        })
        .unwrap();
    }

    /// Boot-crash reproducer at the driver+tree PAIR level — the layer with no
    /// coverage until now (every `mutable_tree` test drives `MutableTree`
    /// directly, so the driver's bookkeeping was never exercised).
    ///
    /// `MutableTree::remove` evicts the node AND its whole subtree, but used to
    /// return `()`. The driver dropped exactly ONE key from `key_index`/
    /// `row_map`, so surviving descendants stayed live upstream while being
    /// gone from the tree. The next CDC touch of such a descendant arrives as
    /// `UpdateAt` (upstream still has the key) → `tree.update` → panic
    /// `MutableTree::update on unknown node`.
    #[tokio::test]
    async fn tree_driver_survives_update_of_child_whose_parent_was_removed() {
        crate::shadow_builders::register_render_dsl_widget_names();

        let parent = Arc::new(make_row("p", "parent"));
        let mut child_row = make_row("c", "child");
        child_row.insert("parent_id".to_string(), Value::String("p".to_string()));
        let child = Arc::new(child_row);

        let rows = MutableVec::new();
        let source = Arc::new(ScriptedRows(rows.clone()));
        let data_source: Arc<dyn holon_api::ReactiveRowProvider> = source.clone();

        let view = ReactiveView::new_collection(
            CollectionConfig {
                layout: CollectionVariant::from_name("tree", 0.0)
                    .expect("`tree` layout is registered as a builtin"),
                item_template: RenderExpr::FunctionCall {
                    name: "row".to_string(),
                    args: vec![],
                },
                sort_key: None,
                virtual_child: None,
                rules: Vec::new(),
                context_root_id: None,
            },
            data_source,
            None,
            None,
        );

        // The driver runs in a spawned task; a panic there aborts only that
        // task, so observe it through the panic hook to assert on it here.
        // `#[tokio::test]` drives that task on this very thread, so observing
        // only this thread's panics keeps the other tests sharing this
        // process out of the assertion below — and keeps their observation
        // intact, since `PanicsHere` chains the process hook instead of
        // replacing it.
        let panics = crate::panic_record::in_test::PanicsHere::observing();

        let services: Arc<dyn crate::reactive::BuilderServices> =
            Arc::new(StubBuilderServices::new());
        view.start(services, &tokio::runtime::Handle::current());

        // Deterministic settle: yield to the spawned driver task until it has
        // fully applied the pending diff (observed via the flat `MutableVec`),
        // instead of a fixed sleep. A fixed sleep couples correctness to CPU
        // scheduling — under parallel-nextest load the driver task can be
        // starved past the deadline, dropping this test into a flaky failure.
        // Breaks early on an observed driver panic so the assertions below
        // report the real cause rather than a settle timeout.
        macro_rules! settle_until {
            ($ready:expr, $desc:expr) => {{
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                loop {
                    if !panics.observed().is_empty() {
                        break; // driver panicked — let the assertions report it
                    }
                    if $ready {
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "tree driver did not settle within 10s waiting for {}; no panic \
                         observed — the spawned driver task was starved or a diff was dropped",
                        $desc,
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
            }};
        }

        // InsertAt parent → InsertAt child → RemoveAt parent → UpdateAt child.
        rows.lock_mut().insert_cloned(0, keyed(parent));
        settle_until!(
            view.items.lock_ref().len() == 1,
            "parent inserted (1 flat item)"
        );
        rows.lock_mut().insert_cloned(1, keyed(child.clone()));
        settle_until!(
            view.items.lock_ref().len() == 2,
            "child nested under parent (2 flat items)"
        );
        rows.lock_mut().remove(0);
        settle_until!(
            view.items.lock_ref().len() == 1,
            "parent removed, child re-rooted (1 flat item)"
        );

        // The update keeps the flat length at 1, so wait on the item's Arc
        // identity changing — `MutableTree::update` installs a fresh `Arc` via
        // `set_cloned`, which never runs if the driver panics reconciling it.
        let before = view
            .items
            .lock_ref()
            .first()
            .map(std::sync::Arc::as_ptr)
            .expect("child must be present as a root before its content edit");
        let mut edited = (*child).clone();
        edited.insert(
            "content".to_string(),
            Value::String("child-edited".to_string()),
        );
        rows.lock_mut().set_cloned(0, keyed(Arc::new(edited)));
        settle_until!(
            view.items.lock_ref().first().map(std::sync::Arc::as_ptr) != Some(before),
            "child content update applied (item replaced)"
        );

        let observed = panics.observed();
        assert!(
            observed.is_empty(),
            "tree driver panicked reconciling an update to a child whose parent was removed — \
             the remove cascade evicted the child from the tree without telling the driver. \
             Panics: {observed:?}"
        );
        assert_eq!(
            view.items.lock_ref().len(),
            1,
            "the child is still in the upstream row set, so it must still render — as a root, \
             its removed parent gone"
        );

        view.stop();
    }

    /// The creation slot draws the block's own bullet, faded, and no
    /// tree-chrome bullet, on the snapshot and the streaming tree path.
    ///
    /// Not a proptest: the input space (path × parent × caret) is finite and
    /// small, so every case runs every time.
    mod creation_slot_bullet {
        use super::*;

        const BLOCK_PROFILE_YAML: &str =
            include_str!("../../../assets/default/types/block_profile.yaml");
        const COLLECTION_PROFILE_YAML: &str =
            include_str!("../../../assets/default/types/collection_profile.yaml");
        const PAGE: &str = "block:page-1591";
        const DAY: &str = "block:day-2026-12-01";

        #[derive(Clone, Copy, Debug)]
        enum Path {
            Snapshot,
            Streaming,
        }

        #[derive(Clone, Copy, Debug)]
        pub(super) enum Parent {
            JournalDayExplicit,
            PageFocusRootDerived,
        }

        #[derive(Clone, Copy, Debug)]
        enum Caret {
            S1Elsewhere,
            S2OnSlot,
        }

        fn variant_render(yaml: &str, name: &str) -> String {
            let profile: serde_yaml::Value = serde_yaml::from_str(yaml).expect("profile parses");
            profile["variants"]
                .as_sequence()
                .expect("profile has variants")
                .iter()
                .find(|v| v["name"].as_str() == Some(name))
                .and_then(|v| v["render"].as_str())
                .unwrap_or_else(|| panic!("profile has a `{name}` variant with a render"))
                .to_string()
        }

        /// The shipped `editing` block variant; its bullet icon is the
        /// `default` variant's, byte for byte.
        fn block_template() -> String {
            variant_render(BLOCK_PROFILE_YAML, "editing")
        }

        /// The shipped main-panel tree with the block template in place of
        /// `render_entity()`, and for a journal day the container the live
        /// path resolves `virtual_parent: true` to.
        pub(super) fn tree_dsl(parent: Parent) -> String {
            let tree = variant_render(COLLECTION_PROFILE_YAML, "tree_view")
                .replace("render_entity()", &block_template());
            assert!(tree.contains("virtual_parent: true") && tree.contains("always()"));
            match parent {
                Parent::JournalDayExplicit => tree.replace(
                    "virtual_parent: true",
                    &format!("virtual_parent: \"{DAY}\""),
                ),
                Parent::PageFocusRootDerived => tree,
            }
        }

        pub(super) fn block_row(id: &str, parent: &str, content: &str) -> Arc<DataRow> {
            let mut r = DataRow::new();
            r.insert("id".into(), Value::String(id.into()));
            r.insert("parent_id".into(), Value::String(parent.into()));
            r.insert("content".into(), Value::String(content.into()));
            r.insert("sort_key".into(), Value::String(content.into()));
            // SQL computes this for every stored block (block_profile.yaml).
            r.insert("bullet_shape".into(), Value::String("circle".into()));
            Arc::new(r)
        }

        fn page_row() -> Arc<DataRow> {
            block_row(PAGE, "block:root-layout", "Page")
        }

        fn rows(parent: Parent, newborn: bool) -> Vec<Arc<DataRow>> {
            match parent {
                Parent::JournalDayExplicit => vec![],
                Parent::PageFocusRootDerived => {
                    let mut rows = vec![page_row(), block_row("block:child-1591", PAGE, "Child")];
                    if newborn {
                        rows.push(block_row("block:newborn-1591", PAGE, "Newborn"));
                    }
                    rows
                }
            }
        }

        pub(super) fn services(
            caret: Option<EntityUri>,
        ) -> Arc<dyn crate::reactive::BuilderServices> {
            let stub = StubBuilderServices::new().with_block_virtual_child(
                holon_api::entity_profile::VirtualChildConfig {
                    defaults: HashMap::from([(
                        "content".to_string(),
                        Value::String(String::new()),
                    )]),
                },
            );
            Arc::new(match caret {
                Some(uri) => stub.with_focused_block(uri),
                None => stub,
            })
        }

        pub(super) fn collection_of(vm: &ReactiveViewModel) -> Arc<ReactiveView> {
            if let Some(view) = vm.collection.as_ref() {
                return view.clone();
            }
            vm.children
                .iter()
                .find_map(|c| c.collection.clone())
                .unwrap_or_else(|| {
                    panic!("the tree rendered no collection: {:?}", vm.widget_name())
                })
        }

        /// The tree's items, in render order.
        async fn render(
            path: Path,
            parent: Parent,
            caret: Option<EntityUri>,
            rows: Vec<Arc<DataRow>>,
        ) -> Vec<Arc<ReactiveViewModel>> {
            crate::shadow_builders::register_render_dsl_widget_names();
            let expr = holon_api::render_dsl::parse_render_dsl(&tree_dsl(parent))
                .expect("the shipped tree DSL parses");
            let services = services(caret);
            let expected = rows.len() + 1;
            match path {
                Path::Snapshot => {
                    let ctx = crate::RenderContext::default().with_data_rows(rows);
                    collection_of(&services.interpret(&expr, &ctx)).children_snapshot()
                }
                Path::Streaming => {
                    let source = MutableVec::new();
                    source
                        .lock_mut()
                        .replace_cloned(rows.into_iter().map(keyed).collect());
                    let mut ctx = match parent {
                        Parent::JournalDayExplicit => crate::RenderContext::default(),
                        Parent::PageFocusRootDerived => crate::RenderContext::for_row(page_row()),
                    };
                    ctx.data_source = Some(Arc::new(ScriptedRows(source)));
                    let view = collection_of(&services.interpret(&expr, &ctx));
                    view.start(services.clone(), &tokio::runtime::Handle::current());
                    settle_until(
                        || view.items.lock_ref().len() == expected,
                        "every row plus the creation slot",
                    )
                    .await;
                    view.children_snapshot()
                }
            }
        }

        /// The snapshot path leaves a caret-held slot's `tree_item` without
        /// an entity, so the slot row is looked up in the item's subtree.
        fn is_slot(item: &ReactiveViewModel) -> bool {
            crate::row_origin::RowOrigin::from_row(&item.entity()).is_creation_placeholder()
                || item.children.iter().any(|c| is_slot(c))
        }

        fn the_slot(items: &[Arc<ReactiveViewModel>], case: &str) -> Arc<ReactiveViewModel> {
            let slots: Vec<_> = items.iter().filter(|i| is_slot(i)).cloned().collect();
            assert_eq!(slots.len(), 1, "{case}: exactly one creation slot renders");
            slots[0].clone()
        }

        /// `tree_item.rs` draws its chrome `bullet_dot` unless `show_bullet` is
        /// false.
        fn draws_chrome_bullet(item: &ReactiveViewModel) -> bool {
            assert_eq!(item.widget_name().as_deref(), Some("tree_item"));
            item.prop_bool("show_bullet").unwrap_or(true)
        }

        #[derive(Debug, PartialEq)]
        struct Icon {
            name: Option<String>,
            size: Option<f64>,
            color: Option<String>,
            first_line: Option<bool>,
            opacity: Option<f64>,
        }

        fn icons(vm: &ReactiveViewModel, out: &mut Vec<Icon>) {
            if vm.widget_name().as_deref() == Some("icon") {
                out.push(Icon {
                    name: vm.prop_str("name"),
                    size: vm.prop_f64("size"),
                    color: vm.prop_str("color"),
                    first_line: vm.prop_bool("first_line"),
                    opacity: vm.prop_f64("opacity"),
                });
            }
            for c in &vm.children {
                icons(c, out);
            }
            if let Some(slot) = vm.slot.as_ref() {
                icons(&slot.content.get_cloned(), out);
            }
        }

        fn icons_of(vm: &ReactiveViewModel) -> Vec<Icon> {
            let mut out = Vec::new();
            icons(vm, &mut out);
            out
        }

        /// The bullet a stored block draws.
        fn block_icon() -> Icon {
            let expr = holon_api::render_dsl::parse_render_dsl(&block_template())
                .expect("the block template parses");
            let vm = services(None).interpret(
                &expr,
                &crate::RenderContext::for_row(block_row("block:ref-1591", PAGE, "Ref")),
            );
            let mut found = icons_of(&vm);
            assert_eq!(found.len(), 1, "a block draws one bullet icon: {found:?}");
            let icon = found.remove(0);
            assert_eq!(icon.name.as_deref(), Some("circle"));
            icon
        }

        fn same_glyph(a: &Icon, b: &Icon) -> bool {
            (&a.name, a.size, &a.color, a.first_line) == (&b.name, b.size, &b.color, b.first_line)
        }

        #[tokio::test]
        async fn creation_slot_bullet_is_the_block_bullet_and_no_chrome_bullet() {
            let reference = block_icon();
            let mut failures: Vec<String> = Vec::new();
            for path in [Path::Snapshot, Path::Streaming] {
                for parent in [Parent::JournalDayExplicit, Parent::PageFocusRootDerived] {
                    let s1 = render(path, parent, None, rows(parent, false)).await;
                    let slot_id = the_slot(&s1, "S1")
                        .row_id()
                        .expect("an S1 slot item carries its row id");
                    for caret in [Caret::S1Elsewhere, Caret::S2OnSlot] {
                        let case = format!("{path:?}/{parent:?}/{caret:?}");
                        let items = match caret {
                            Caret::S1Elsewhere => s1.clone(),
                            Caret::S2OnSlot => {
                                render(path, parent, Some(slot_id.clone()), rows(parent, false))
                                    .await
                            }
                        };
                        let slot = the_slot(&items, &case);
                        // An empty snapshot tree also renders one id-less
                        // item from the bare context (`shared_tree_build`).
                        let real_rows: Vec<_> = items
                            .iter()
                            .filter(|i| !is_slot(i) && i.row_id().is_some())
                            .collect();
                        assert_eq!(
                            real_rows.len(),
                            rows(parent, false).len(),
                            "{case}: every stored row renders"
                        );
                        for real in real_rows {
                            assert!(
                                !draws_chrome_bullet(real),
                                "{case}: the tree rules must reach the real rows, else P1 \
                                 judges nothing; row {:?} widget {:?} children {:?}",
                                real.row_id(),
                                real.widget_name(),
                                real.children
                                    .iter()
                                    .map(|c| c.widget_name())
                                    .collect::<Vec<_>>()
                            );
                            let icons = icons_of(real);
                            assert!(
                                icons.len() == 1 && same_glyph(&icons[0], &reference),
                                "{case}: a real row draws the block bullet: {icons:?}"
                            );
                        }
                        if draws_chrome_bullet(&slot) {
                            failures.push(format!(
                                "P1 {case}: the slot tree_item draws the chrome bullet \
                                 (show_bullet={:?})",
                                slot.prop_bool("show_bullet")
                            ));
                        }
                        let slot_icons = icons_of(&slot);
                        match caret {
                            Caret::S1Elsewhere => {
                                let shape = |i: &Icon| (i.name.clone(), i.size, i.first_line);
                                let ok = slot_icons.len() == 1
                                    && shape(&slot_icons[0]) == shape(&reference);
                                if !ok {
                                    failures.push(format!(
                                        "P2 {case}: want one block bullet {reference:?}, got \
                                         {slot_icons:?}"
                                    ));
                                }
                            }
                            Caret::S2OnSlot => {
                                let ok =
                                    slot_icons.len() == 1 && same_glyph(&slot_icons[0], &reference);
                                if !ok {
                                    failures.push(format!(
                                        "P3 {case}: want one block bullet {reference:?}, got \
                                         {slot_icons:?}"
                                    ));
                                }
                            }
                        }
                    }
                }
                let case = format!("{path:?}/PageFocusRootDerived/newborn");
                let items = render(
                    path,
                    Parent::PageFocusRootDerived,
                    None,
                    rows(Parent::PageFocusRootDerived, true),
                )
                .await;
                let newborn = items
                    .iter()
                    .position(|i| {
                        i.row_id()
                            .is_some_and(|id| id.as_str() == "block:newborn-1591")
                    })
                    .unwrap_or_else(|| panic!("{case}: the newborn renders"));
                let slot = items
                    .iter()
                    .position(|i| is_slot(i))
                    .unwrap_or_else(|| panic!("{case}: a slot renders"));
                let born = &items[newborn];
                let occurrence = born.children[0].occurrence.clone();
                if draws_chrome_bullet(born)
                    || occurrence != holon_api::Occurrence::Canonical
                    || slot < newborn
                {
                    failures.push(format!(
                        "P4 {case}: newborn show_bullet={:?} occurrence={occurrence:?} at \
                         {newborn}, slot at {slot}",
                        born.prop_bool("show_bullet"),
                    ));
                }
            }
            assert!(
                failures.is_empty(),
                "{} creation-slot bullet failures:\n{}",
                failures.len(),
                failures.join("\n")
            );
        }
    }

    /// Where the empty line stands, over drawn pages and query results.
    mod creation_slot_place {
        use holon_api::Change;
        use proptest::prelude::*;
        use proptest::test_runner::Config;
        use proptest::test_runner::TestCaseError;
        use proptest::test_runner::TestRunner;

        use super::creation_slot_bullet::Parent;
        use super::creation_slot_bullet::block_row;
        use super::creation_slot_bullet::collection_of;
        use super::creation_slot_bullet::services;
        use super::creation_slot_bullet::tree_dsl;
        use super::*;
        use crate::row_origin::RowOrigin;

        const QUERY_PANEL: &str = "block:query-panel";
        const NOT_SHOWN: &str = "block:not-shown";

        /// What a panel shows: a page with the lines below it, or whatever
        /// blocks a query finds.
        #[derive(Clone, Copy, Debug)]
        enum Panel {
            Page,
            Query,
        }

        /// Rows arrive in the order of their ids and show in the order of
        /// their keys, so the two are drawn apart. `parent` picks among the
        /// blocks that are there.
        #[derive(Clone, Debug)]
        struct NewLine {
            id: u32,
            key: u32,
            parent: usize,
        }

        #[derive(Clone, Debug)]
        enum Step {
            Add(NewLine),
            RemoveLeaf(usize),
            MoveToFirstLevel(usize),
        }

        /// The view is built when `rows_at_build` of the first rows are there.
        /// `page_row_last` holds back the page's own row until the others show.
        #[derive(Clone, Debug)]
        struct Case {
            page: u32,
            lines: Vec<NewLine>,
            rows_at_build: usize,
            page_row_last: bool,
            steps: Vec<Step>,
            found: Found,
        }

        /// What a query finds besides blocks of other pages.
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Found {
            Blocks,
            /// The query's own block stands below one of the found blocks.
            OwnBlockNested,
            /// Rows of an entity type that declares no empty line.
            OtherEntity,
        }

        fn new_line() -> impl Strategy<Value = NewLine> {
            (any::<u32>(), any::<u32>(), 0..64usize).prop_map(|(id, key, parent)| NewLine {
                id,
                key,
                parent,
            })
        }

        fn cases(found: Found) -> impl Strategy<Value = Case> {
            let step = prop_oneof![
                new_line().prop_map(Step::Add),
                (0..64usize).prop_map(Step::RemoveLeaf),
                (0..64usize).prop_map(Step::MoveToFirstLevel),
            ];
            (
                any::<u32>(),
                proptest::collection::vec(new_line(), 0..8),
                0..64usize,
                any::<bool>(),
                proptest::collection::vec(step, 0..6),
            )
                .prop_map(move |(page, lines, rows_at_build, page_row_last, steps)| {
                    Case {
                        found,
                        page,
                        lines,
                        rows_at_build,
                        page_row_last,
                        steps,
                    }
                })
        }

        #[derive(Clone, Debug)]
        struct Line {
            id: String,
            parent: String,
            key: String,
        }

        impl Line {
            fn row(&self) -> EnrichedRow {
                enriched((*block_row(&self.id, &self.parent, &self.key)).clone())
            }
        }

        struct Model {
            panel: Panel,
            container: String,
            lines: Vec<Line>,
            minted: usize,
            found: Found,
        }

        impl Model {
            fn new(panel: Panel, case: &Case) -> Self {
                let mut model = Self {
                    panel,
                    container: QUERY_PANEL.to_string(),
                    lines: Vec::new(),
                    minted: 0,
                    found: case.found,
                };
                if case.found == Found::OwnBlockNested {
                    let root = Line {
                        id: model.mint(case.page),
                        parent: NOT_SHOWN.to_string(),
                        key: String::new(),
                    };
                    let own = Line {
                        id: QUERY_PANEL.to_string(),
                        parent: root.id.clone(),
                        key: "0".to_string(),
                    };
                    model.lines.extend([root, own]);
                }
                if let Panel::Page = panel {
                    let page = Line {
                        id: model.mint(case.page),
                        parent: NOT_SHOWN.to_string(),
                        key: String::new(),
                    };
                    model.container = page.id.clone();
                    model.lines.push(page);
                }
                for line in &case.lines {
                    model.add(line);
                }
                model
            }

            fn mint(&mut self, drawn: u32) -> String {
                self.minted += 1;
                let entity = match self.found {
                    Found::OtherEntity => "person",
                    Found::Blocks | Found::OwnBlockNested => "block",
                };
                format!("{entity}:{drawn:08x}-{}", self.minted)
            }

            fn first_level(&self) -> Vec<String> {
                match self.panel {
                    Panel::Page => vec![self.container.clone()],
                    Panel::Query if self.found == Found::OwnBlockNested => vec![
                        NOT_SHOWN.to_string(),
                        EntityUri::no_parent().as_str().to_string(),
                    ],
                    Panel::Query => vec![
                        NOT_SHOWN.to_string(),
                        EntityUri::no_parent().as_str().to_string(),
                        self.container.clone(),
                    ],
                }
            }

            fn add(&mut self, line: &NewLine) -> Line {
                let mut parents = self.first_level();
                parents.extend(self.lines.iter().map(|l| l.id.clone()));
                let id = self.mint(line.id);
                let line = Line {
                    id,
                    parent: parents[line.parent % parents.len()].clone(),
                    key: format!("{:08x}-{}", line.key, self.minted),
                };
                self.lines.push(line.clone());
                line
            }

            /// The places in `lines` that a step may take, without the row of
            /// the page itself.
            fn pick(&self, among: impl Fn(&Line) -> bool, pick: usize) -> Option<usize> {
                let places: Vec<usize> = (0..self.lines.len())
                    .filter(|&at| self.lines[at].id != self.container && among(&self.lines[at]))
                    .collect();
                (!places.is_empty()).then(|| places[pick % places.len()])
            }

            fn apply(&mut self, step: &Step) -> Option<Change<EnrichedRow>> {
                let origin = remote_origin();
                match step {
                    Step::Add(line) => Some(Change::Created {
                        data: self.add(line).row(),
                        origin,
                    }),
                    Step::RemoveLeaf(pick) => {
                        let leaf = |l: &Line| self.lines.iter().all(|other| other.parent != l.id);
                        let at = self.pick(leaf, *pick)?;
                        Some(Change::Deleted {
                            id: self.lines.remove(at).id,
                            origin,
                        })
                    }
                    Step::MoveToFirstLevel(pick) => {
                        let at = self.pick(|_| true, *pick)?;
                        let parents = self.first_level();
                        self.lines[at].parent = parents[pick % parents.len()].clone();
                        Some(Change::Updated {
                            id: self.lines[at].id.clone(),
                            data: self.lines[at].row(),
                            origin,
                        })
                    }
                }
            }

            fn is_root(&self, line: &Line) -> bool {
                self.lines.iter().all(|other| other.id != line.parent)
            }

            /// The block that a new line goes under. The row of the page is
            /// what tells a page from a query that lists the lines of its own
            /// block: such a query may not show a new line.
            fn parent_of_the_empty_line(&self) -> Option<EntityUri> {
                let uri = |id: &str| EntityUri::parse(id).expect("a drawn id is a URI");
                let own_row = self.lines.iter().any(|l| l.id == self.container);
                if self.found == Found::OtherEntity {
                    return None;
                }
                if own_row && matches!(self.panel, Panel::Page) {
                    return Some(uri(&self.container));
                }
                if !own_row && self.lines.iter().any(|l| l.parent == self.container) {
                    return None;
                }
                let roots: Vec<&Line> = self.lines.iter().filter(|l| self.is_root(l)).collect();
                let top = EntityUri::no_parent();
                match roots.as_slice() {
                    [] => None,
                    [only] => Some(uri(&only.id)),
                    many => many.iter().any(|l| l.parent == top.as_str()).then_some(top),
                }
            }

            /// Each shown line with its level, in the order of the screen.
            fn shown(&self) -> Vec<(String, i64)> {
                let mut lines = self.lines.clone();
                lines.sort_by(|a, b| a.key.cmp(&b.key));
                lines.extend(self.parent_of_the_empty_line().map(|parent| Line {
                    id: RowOrigin::creation_placeholder_id(&parent),
                    parent: parent.as_str().to_string(),
                    key: String::new(),
                }));
                let mut shown = Vec::new();
                for root in lines.iter().filter(|l| self.is_root(l)) {
                    with_lines_below(root, 0, &lines, &mut shown);
                }
                shown
            }
        }

        fn with_lines_below(line: &Line, level: i64, all: &[Line], out: &mut Vec<(String, i64)>) {
            out.push((line.id.clone(), level));
            for below in all.iter().filter(|l| l.parent == line.id) {
                with_lines_below(below, level + 1, all, out);
            }
        }

        /// An empty static tree draws one item that has no id.
        fn on_screen(view: &ReactiveView) -> Vec<(String, i64)> {
            view.children_snapshot()
                .iter()
                .filter_map(|item| {
                    let level = item.prop_f64("depth").expect("a tree item has a depth");
                    Some((item.row_id()?.as_str().to_string(), level as i64))
                })
                .collect()
        }

        fn ids(shown: &[(String, i64)]) -> Vec<&str> {
            shown.iter().map(|(id, _)| id.as_str()).collect()
        }

        /// The live view reaches the rows of the model in the end; the static
        /// one, which has no levels for the empty line, shows them at once. A
        /// page looks the same in a static view that does not name it.
        async fn both_show(
            model: &Model,
            live: &ReactiveView,
            static_view: impl Fn(bool) -> Arc<ReactiveView>,
        ) -> Result<(), String> {
            let wanted = model.shown();
            let page = model.lines.iter().any(|l| l.id == model.container);
            for named in [Some(true), page.then_some(false)].into_iter().flatten() {
                let drawn = on_screen(&static_view(named));
                if ids(&drawn) != ids(&wanted) {
                    return Err(format!(
                        "static view, block named: {named}\n  wanted {wanted:?}\n  shown  {drawn:?}"
                    ));
                }
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let drawn = on_screen(live);
                if drawn == wanted {
                    return Ok(());
                }
                if std::time::Instant::now() > deadline {
                    return Err(format!(
                        "live view\n  wanted {wanted:?}\n  shown  {drawn:?}"
                    ));
                }
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        }

        async fn check(panel: Panel, case: &Case) -> Result<(), String> {
            crate::shadow_builders::register_render_dsl_widget_names();
            let expr =
                holon_api::render_dsl::parse_render_dsl(&tree_dsl(Parent::PageFocusRootDerived))
                    .expect("the shipped tree DSL parses");
            let services = services(None);
            let mut model = Model::new(panel, case);
            let container = model.container.clone();
            let held = match panel {
                Panel::Page if case.page_row_last => Some(model.lines.remove(0)),
                Panel::Page | Panel::Query => None,
            };
            let rows = Arc::new(ReactiveRowSet::new());
            let arrive = |lines: &[Line]| {
                for line in lines {
                    let created = Change::Created {
                        data: line.row(),
                        origin: remote_origin(),
                    };
                    rows.apply_change(created, 0);
                }
            };
            let context = |named: bool| {
                let context = crate::RenderContext::default().with_data_rows(rows.rows_snapshot());
                match named {
                    true => context.with_context_entity(container.clone()),
                    false => context,
                }
            };
            let static_view =
                |named: bool| collection_of(&services.interpret(&expr, &context(named)));

            let (early, late) = model
                .lines
                .split_at(case.rows_at_build % (model.lines.len() + 1));
            arrive(early);
            let mut live = context(true);
            live.data_source = Some(rows.clone());
            let view = collection_of(&services.interpret(&expr, &live));
            view.start(services.clone(), &tokio::runtime::Handle::current());
            arrive(late);

            let mut outcome = both_show(&model, &view, &static_view).await;
            if let Some(page_row) = held.filter(|_| outcome.is_ok()) {
                model.lines.push(page_row);
                arrive(&model.lines[model.lines.len() - 1..]);
                outcome = both_show(&model, &view, &static_view)
                    .await
                    .map_err(|e| format!("after the row of the page: {e}"));
            }
            for (at, step) in case.steps.iter().enumerate() {
                if outcome.is_err() {
                    break;
                }
                let Some(change) = model.apply(step) else {
                    continue;
                };
                rows.apply_change(change, 0);
                outcome = both_show(&model, &view, &static_view)
                    .await
                    .map_err(|e| format!("after step {at} ({step:?}): {e}"));
            }
            view.stop();
            outcome
        }

        /// The fixed cases go first, through the check of the drawn ones.
        fn holds(panel: Panel, fixed: &[Case]) {
            holds_for(panel, Found::Blocks, fixed);
        }

        fn holds_for(panel: Panel, found: Found, fixed: &[Case]) {
            let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
            let failures: Vec<String> = fixed
                .iter()
                .filter_map(|case| {
                    let why = runtime.block_on(check(panel, case)).err()?;
                    Some(format!("{case:?}: {why}"))
                })
                .collect();
            assert!(failures.is_empty(), "{}", failures.join("\n"));
            let config = Config {
                cases: 96,
                max_shrink_iters: 8,
                failure_persistence: None,
                ..Config::default()
            };
            TestRunner::new(config)
                .run(&cases(found), |case| {
                    runtime
                        .block_on(check(panel, &case))
                        .map_err(TestCaseError::fail)
                })
                .unwrap_or_else(|failure| panic!("{failure}"));
        }

        fn at_start(page: u32, lines: &[(u32, usize)], rows_at_build: usize) -> Case {
            Case {
                page,
                lines: lines
                    .iter()
                    .map(|&(id, parent)| NewLine {
                        id,
                        key: id,
                        parent,
                    })
                    .collect(),
                rows_at_build,
                page_row_last: false,
                steps: Vec::new(),
                found: Found::Blocks,
            }
        }

        #[test]
        fn the_empty_line_is_the_last_line_of_the_page_on_its_first_level() {
            holds(
                Panel::Page,
                &[
                    // The page has no line, and its own row comes after the
                    // view.
                    at_start(1, &[], 0),
                    // The first row by id is a line that has a line below it.
                    at_start(9, &[(1, 0), (5, 2), (6, 0)], 4),
                    Case {
                        page_row_last: true,
                        ..at_start(9, &[(1, 0), (5, 2)], 0)
                    },
                ],
            );
        }

        /// The blocks that the query finds say where a new line goes: nowhere
        /// when they are lines of the query's own block, else below the only
        /// root, else to the top level when one of the roots is there.
        #[test]
        fn a_query_offers_the_empty_line_where_its_blocks_allow_it() {
            holds(
                Panel::Query,
                &[
                    at_start(0, &[], 0),
                    at_start(0, &[(9, 0), (1, 3), (5, 3)], 3),
                    at_start(0, &[(1, 0), (2, 0)], 2),
                    at_start(0, &[(1, 0), (2, 1)], 2),
                    at_start(0, &[(1, 2)], 1),
                ],
            );
        }

        /// A query that finds its own block below another one still follows the
        /// top blocks.
        #[test]
        fn a_query_that_finds_its_own_block_follows_the_top_blocks() {
            holds_for(
                Panel::Query,
                Found::OwnBlockNested,
                &[Case {
                    found: Found::OwnBlockNested,
                    ..at_start(0, &[], 2)
                }],
            );
        }

        /// Rows of an entity type without an empty line get none, whatever the
        /// surrounding block is.
        #[test]
        fn a_query_over_another_entity_offers_no_empty_line() {
            holds_for(
                Panel::Query,
                Found::OtherEntity,
                &[Case {
                    found: Found::OtherEntity,
                    ..at_start(0, &[(1, 0)], 1)
                }],
            );
        }
    }

    /// A change of a view input makes again exactly what it changes: the
    /// panel, or the list whose row it is. Fixed cases first, then drawn ones,
    /// through one check.
    mod take_over {
        use std::sync::Arc;
        use std::time::Duration;

        use holon_api::Value;
        use holon_api::widget_spec::DataRow;
        use proptest::prelude::*;

        use crate::reactive::BuilderServices;
        use crate::reactive::StubBuilderServices;
        use crate::reactive::ViewportInfo;
        use crate::reactive_view_model::ReactiveViewModel;

        const VIEW_ROW: &str = "block:view-row";
        /// Id, content, sort key: the content order, the sort-key order and
        /// the reverse of each all differ.
        const ROWS: [(&str, &str, &str); 3] = [
            ("block:r1", "b", "x"),
            ("block:r2", "c", "z"),
            ("block:r3", "a", "y"),
        ];

        #[derive(Clone, Debug, PartialEq)]
        struct Panel {
            width: f32,
            descending: bool,
            rule: bool,
            /// The new-line block, under the block the panel shows.
            new_line: bool,
        }

        #[derive(Clone, Debug)]
        struct Case {
            old: Panel,
            new: Panel,
            /// Whether the old list answered the new size before the view is
            /// made again.
            settled: bool,
        }

        fn dsl(p: &Panel) -> String {
            let sort = if p.descending { "-content" } else { "content" };
            let rules = if p.rule {
                r#", rules: [#{when: eq("level", 0), override: #{sortkey: "-sort_key"}}]"#
            } else {
                ""
            };
            let new_line = if p.new_line {
                ", creation_slot: true"
            } else {
                ""
            };
            format!(
                r#"tree(#{{parent_id: col("parent_id"), sortkey: "{sort}", item_template: column(text(col("content")), if_space(550.0, text("narrow"), text("wide"))){rules}{new_line}}})"#
            )
        }

        fn viewport(width_px: f32) -> ViewportInfo {
            ViewportInfo {
                width_px,
                height_px: 800.0,
                scale_factor: 1.0,
            }
        }

        fn shown(tree: &ReactiveViewModel) -> String {
            format!("{:#?}", tree.snapshot())
        }

        /// The lines around the first line where `shown` and `fresh` differ.
        fn difference(shown: &str, fresh: &str) -> String {
            let (a, b): (Vec<&str>, Vec<&str>) = (shown.lines().collect(), fresh.lines().collect());
            let first = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
            let around = |lines: &[&str]| {
                lines[first.saturating_sub(12)..(first + 6).min(lines.len())].join("\n")
            };
            format!(
                "first difference at line {first}\nshown:\n{}\nfresh:\n{}",
                around(&a),
                around(&b)
            )
        }

        fn stop_all(tree: &ReactiveViewModel) {
            if let Some(view) = &tree.collection {
                view.stop();
            }
            crate::reactive_view::walk_children(tree, &|child| stop_all(child));
        }

        async fn settle() {
            // ALLOW(physical_time): the test runtime's clock is paused, so this
            // only lets the drivers run.
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        struct Harness {
            stub: Arc<StubBuilderServices>,
            services: Arc<dyn BuilderServices>,
            rows: Arc<dyn holon_api::ReactiveRowProvider>,
        }

        impl Harness {
            fn new(width: f32) -> Self {
                let stub = Arc::new(
                    StubBuilderServices::new()
                        .with_view_state()
                        .with_block_virtual_child(holon_api::entity_profile::VirtualChildConfig {
                            defaults: std::collections::HashMap::from([(
                                "content".to_string(),
                                Value::String(String::new()),
                            )]),
                        }),
                );
                stub.view_state().ui.set_viewport(viewport(width));
                let row_set = crate::reactive::ReactiveRowSet::new();
                row_set.set_generation(1);
                // The page itself is a row too, else it offers no new line;
                // the rule sorts the top rows, so there are two.
                let top = [(VIEW_ROW, "page", "a"), ("block:other", "query", "z")]
                    .map(|(id, content, sort_key)| (id, content, sort_key, "block:root-layout"));
                let lines = ROWS.map(|(id, content, sort_key)| (id, content, sort_key, VIEW_ROW));
                for (id, content, sort_key, parent) in top.into_iter().chain(lines) {
                    let mut row = super::make_row(id, content);
                    row.insert("parent_id".into(), Value::String(parent.into()));
                    row.insert("sort_key".into(), Value::String(sort_key.into()));
                    row_set.apply_change(
                        holon_api::Change::Created {
                            data: super::enriched(row),
                            origin: super::remote_origin(),
                        },
                        1,
                    );
                }
                Self {
                    services: stub.clone(),
                    stub,
                    rows: Arc::new(row_set),
                }
            }

            /// A making of `panel` at the current state; its drivers do not
            /// run yet.
            fn make(&self, panel: &Panel) -> ReactiveViewModel {
                let expr =
                    holon_api::render_dsl::parse_render_dsl(&dsl(panel)).expect("the panel parses");
                let mut row = DataRow::new();
                row.insert("id".into(), Value::String(VIEW_ROW.into()));
                let mut ctx = crate::RenderContext::for_row(Arc::new(row));
                ctx.data_source = Some(self.rows.clone());
                let ctx = ctx
                    .with_context_entity(VIEW_ROW)
                    .with_optional_space(self.services.viewport_snapshot());
                crate::reactive::reading_into(Default::default(), || {
                    self.services.interpret(&expr, &ctx)
                })
            }

            fn start(&self, tree: &ReactiveViewModel) {
                crate::reactive_view::start_reactive_views(
                    tree,
                    &self.services,
                    &tokio::runtime::Handle::current(),
                );
            }

            /// What a view of `panel` made new at the current state shows.
            async fn fresh(&self, panel: &Panel) -> String {
                let tree = self.make(panel);
                self.start(&tree);
                settle().await;
                let s = shown(&tree);
                stop_all(&tree);
                s
            }
        }

        async fn check(case: &Case) -> Result<(), String> {
            let h = Harness::new(case.old.width);
            let old = h.make(&case.old);
            h.start(&old);
            settle().await;
            if shown(&old) != h.fresh(&case.old).await {
                return Err("two makings of one state differ; the oracle needs them equal".into());
            }
            h.stub
                .view_state()
                .ui
                .set_viewport(viewport(case.new.width));
            if case.settled {
                settle().await;
            }
            let mut new = h.make(&case.new);
            crate::reactive_view::take_over_lists(&old, &mut new, &*h.services);
            drop(old);
            let rows = new.collection.as_ref().expect("the panel is a list");
            if rows.children_snapshot().is_empty() {
                return Err("the view made again shows 0 rows before its driver ran".into());
            }
            h.start(&new);
            settle().await;
            let fresh = h.fresh(&case.new).await;
            let after = shown(&new);
            stop_all(&new);
            if after != fresh {
                return Err(format!(
                    "the view made again differs from a view made new\n{}",
                    difference(&after, &fresh)
                ));
            }
            Ok(())
        }

        fn run(case: &Case) -> Result<(), String> {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .expect("a test runtime")
                .block_on(check(case))
        }

        fn panel() -> impl Strategy<Value = Panel> {
            (
                prop_oneof![Just(400.0f32), Just(1200.0f32)],
                any::<bool>(),
                any::<bool>(),
                any::<bool>(),
            )
                .prop_map(|(width, descending, rule, new_line)| Panel {
                    width,
                    descending,
                    rule,
                    new_line,
                })
        }

        fn case() -> impl Strategy<Value = Case> {
            (panel(), panel(), any::<bool>()).prop_map(|(old, new, settled)| Case {
                old,
                new,
                settled,
            })
        }

        /// One case per kind of change, each alone.
        fn fixed_cases() -> Vec<Case> {
            let base = Panel {
                width: 1200.0,
                descending: false,
                rule: false,
                new_line: true,
            };
            let with = |f: fn(&mut Panel)| {
                let mut p = base.clone();
                f(&mut p);
                p
            };
            [
                with(|_| {}),
                with(|p| p.width = 400.0),
                with(|p| p.descending = true),
                with(|p| p.rule = true),
                with(|p| p.new_line = false),
            ]
            .into_iter()
            .flat_map(|new| {
                [true, false].map(|settled| Case {
                    old: base.clone(),
                    new: new.clone(),
                    settled,
                })
            })
            .collect()
        }

        /// Every kind of change shows on screen, else the property could not
        /// see a list that missed it.
        #[test]
        fn each_drawn_change_shows() {
            crate::shadow_builders::register_render_dsl_widget_names();
            let shows = |case: &Case| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .start_paused(true)
                    .build()
                    .expect("a test runtime")
                    .block_on(async {
                        let h = Harness::new(case.old.width);
                        let old = h.fresh(&case.old).await;
                        h.stub
                            .view_state()
                            .ui
                            .set_viewport(viewport(case.new.width));
                        old != h.fresh(&case.new).await
                    })
            };
            let silent: Vec<_> = fixed_cases()
                .into_iter()
                .filter(|c| c.settled && c.old != c.new && !shows(c))
                .map(|c| c.new)
                .collect();
            assert!(silent.is_empty(), "changes that do not show: {silent:?}");
        }

        #[test]
        fn a_view_made_again_shows_what_a_view_made_new_shows() {
            crate::shadow_builders::register_render_dsl_widget_names();
            let mut failures: Vec<String> = fixed_cases()
                .iter()
                .filter_map(|case| run(case).err().map(|e| format!("fixed {case:?}: {e}")))
                .collect();
            let mut runner =
                proptest::test_runner::TestRunner::new(proptest::test_runner::Config {
                    cases: 32,
                    failure_persistence: None,
                    ..proptest::test_runner::Config::default()
                });
            if let Err(e) = runner.run(&case(), |case| run(&case).map_err(TestCaseError::fail)) {
                failures.push(format!("drawn: {e}"));
            }
            assert!(failures.is_empty(), "{}", failures.join("\n\n"));
        }
    }

    mod view_wakes {
        use std::collections::HashMap;
        use std::sync::Arc;
        use std::sync::Mutex;
        use std::time::Duration;

        use anyhow::Result;
        use futures::FutureExt;
        use futures::StreamExt;
        use futures_signals::signal::SignalExt;
        use holon_api::EntityUri;
        use holon_api::QueryLanguage;
        use holon_api::Value;
        use holon_api::render_types::RenderExpr;
        use holon_api::widget_spec::DataRow;
        use proptest::prelude::*;

        use crate::RenderContext;
        use crate::WidgetState;
        use crate::reactive::BuilderServices;
        use crate::reactive::ReactiveRowSet;
        use crate::reactive::ReadSink;
        use crate::reactive::StubBuilderServices;
        use crate::reactive::ViewChanges;
        use crate::reactive::ViewReads;
        use crate::reactive::ViewportInfo;
        use crate::reactive_view_model::ReactiveViewModel;
        use crate::render_interpreter::RenderInterpreter;

        const IF_SPACE_PX: f32 = 550.0;
        const SIDE: &str = "block:side";
        const VIEW_ROW: &str = "block:view-row";
        const ROWS: [&str; 2] = ["block:r1", "block:r2"];
        const MODES: usize = 3;

        /// What the lazy content of an `expand_toggle` reads.
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Content {
            Plain,
            Size,
            Drawer,
            /// The text of the row the toggle sits on.
            Row,
            /// A second toggle whose own content reads the size.
            Nested,
            /// The toggle's row through its profile, which shows the window
            /// width outside the space.
            Entity,
        }

        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Piece {
            Text,
            IfSpace,
            Drawer,
            Toggle(Content),
            ListOfToggles(Content),
            /// A list whose rows show the window width through their profile.
            Entities,
            /// The `view_mode_switcher` of a query block: the shipped tree,
            /// table and board modes.
            Switcher,
        }

        #[derive(Clone, Debug)]
        enum Change {
            Sidebar(bool),
            Size(f32),
            /// `None` folds the panel's own toggle, `Some(i)` the toggle of
            /// row `i`.
            Fold(Option<usize>, bool),
            /// The panel is made again, as for new data, and the change lands
            /// after the making read its inputs and before it ends.
            DuringMaking(Box<Change>),
            /// Another text of list row `i`.
            Edit(usize),
            /// Another text of the panel's own row; the panel is made again.
            ViewRow,
            /// A click on the mode at this place of the switcher's bar.
            Click(usize),
            /// The toggle opens, and the change lands while its content is
            /// made.
            OpenDuring(Option<usize>, Box<Change>),
            /// The holder makes the panel again with this width while the
            /// window keeps its size, as when a sidebar takes width.
            Holder(f32),
            /// The panel's render text changes: its rows show another column
            /// with the same reads.
            Restyle,
        }

        /// How a new making reaches what is shown.
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Way {
            /// A panel: the window's structural loop replaces the tree
            /// (reactive_shell.rs).
            Panel,
            /// A row: `RenderEntityView::set_content` merges it with
            /// `with_update`.
            Row,
        }

        #[derive(Clone, Debug)]
        struct Case {
            way: Way,
            pieces: Vec<Piece>,
            steps: Vec<Change>,
        }

        /// `source` with each `col("content")` read as `col("id")` and back.
        fn restyled(source: &str) -> String {
            let (from, to) = (r#"col("content")"#, r#"col("id")"#);
            match source.contains(from) {
                true => source.replace(from, to),
                false => source.replace(to, from),
            }
        }

        fn if_space(narrow: &str, wide: &str) -> String {
            format!(r#"if_space({IF_SPACE_PX:.1}, text("{narrow}"), text("{wide}"))"#)
        }

        fn content_dsl(content: Content) -> String {
            match content {
                Content::Plain => r#"text("body")"#.to_string(),
                Content::Size => if_space("narrow body", "wide body"),
                Content::Drawer => format!(r#"drawer("{SIDE}", text("drawer body"))"#),
                Content::Row => r#"text(col("content"))"#.to_string(),
                Content::Nested => format!(
                    r#"expand_toggle(#{{header: text("inner head"), content: {}}})"#,
                    if_space("narrow inner", "wide inner")
                ),
                Content::Entity => "render_entity()".to_string(),
            }
        }

        /// The profile of every row: a user profile may pick its variant by
        /// `viewport_width_px`, which is not the space.
        fn window_profile() -> holon_api::RenderProfile {
            let text = |s: &str| {
                holon_api::render_dsl::parse_render_dsl(&format!(r#"text("{s}")"#))
                    .expect("the variant parses")
            };
            holon_api::RenderProfile {
                name: "by window".into(),
                render: text("narrow window"),
                operations: vec![],
                variants: vec![holon_api::render_types::RenderVariant {
                    name: "wide window".into(),
                    render: text("wide window"),
                    operations: vec![],
                    condition: holon_api::Predicate::Gt {
                        field: "viewport_width_px".into(),
                        value: Value::Float(IF_SPACE_PX as f64),
                    },
                }],
            }
        }

        fn dsl(piece: Piece) -> String {
            match piece {
                Piece::Text => r#"text("plain")"#.to_string(),
                Piece::IfSpace => if_space("narrow", "wide"),
                Piece::Drawer => format!(r#"drawer("{SIDE}", text("side"))"#),
                Piece::Toggle(content) => format!(
                    r#"expand_toggle(#{{header: text("head"), content: {}}})"#,
                    content_dsl(content)
                ),
                Piece::ListOfToggles(content) => format!(
                    r#"list(#{{item_template: expand_toggle(#{{header: text(col("content")), content: {}}})}})"#,
                    content_dsl(content)
                ),
                Piece::Entities => r#"list(#{item_template: render_entity()})"#.to_string(),
                Piece::Switcher => {
                    let modes = shipped_modes();
                    let names: Vec<_> = modes
                        .iter()
                        .map(|(name, _)| serde_json::json!({"name": name, "icon": "list"}))
                        .collect();
                    let templates: Vec<_> = modes
                        .iter()
                        .map(|(name, render)| format!("mode_{name}: {render}"))
                        .collect();
                    format!(
                        r#"view_mode_switcher(#{{entity_uri: "{VIEW_ROW}", modes: {}, default_mode: "{}", {}}})"#,
                        serde_json::to_string(&serde_json::to_string(&names).unwrap()).unwrap(),
                        modes[0].0,
                        templates.join(", ")
                    )
                }
            }
        }

        /// The name and render text of each collection mode, the default first.
        fn shipped_modes() -> Vec<(String, String)> {
            let profile: serde_yaml::Value = serde_yaml::from_str(include_str!(
                "../../../assets/default/types/collection_profile.yaml"
            ))
            .expect("the collection profile parses");
            let modes: Vec<(String, String)> = profile["variants"]
                .as_sequence()
                .expect("the collection profile lists variants")
                .iter()
                .map(|v| {
                    (
                        v["name"]
                            .as_str()
                            .expect("a variant has a name")
                            .to_string(),
                        v["render"]
                            .as_str()
                            .expect("a variant has a render")
                            .to_string(),
                    )
                })
                .collect();
            assert_eq!(modes.len(), MODES, "the shipped switcher's modes");
            modes
        }

        /// A view row as the collection modes read it.
        fn row(id: &str, content: &str) -> DataRow {
            let mut row = super::make_row(id, content);
            row.insert("parent_id".into(), Value::String(VIEW_ROW.into()));
            row.insert("sort_key".into(), Value::String(id.into()));
            row.insert("task_state".into(), Value::String("TODO".into()));
            row
        }

        fn viewport(width_px: f32) -> ViewportInfo {
            ViewportInfo {
                width_px,
                height_px: 800.0,
                scale_factor: 1.0,
            }
        }

        /// Stores a change of the view state, as the window does.
        fn apply_view(stub: &StubBuilderServices, change: &Change) {
            match change {
                Change::Sidebar(open) => stub.set_widget_open(SIDE, *open),
                Change::Size(width) => stub.view_state().ui.set_viewport(viewport(*width)),
                Change::Fold(target, open) => {
                    stub.set_block_expanded_view(target.map_or(VIEW_ROW, |i| ROWS[i]), *open)
                }
                other => unreachable!("{other:?} is no change of the view state"),
            }
        }

        type Hook = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

        /// The stub's services, with a hook that runs once inside the next
        /// interpretation, after it read its inputs and before it ends.
        #[derive(Clone)]
        struct Hooked {
            stub: Arc<StubBuilderServices>,
            interpreter: Arc<RenderInterpreter<ReactiveViewModel>>,
            hook: Hook,
            /// Makings of an `expand_toggle`, that is of a row of a list of
            /// toggles, by the id of the row.
            toggles_made: Made,
        }

        type Made = Arc<Mutex<HashMap<String, usize>>>;

        impl BuilderServices for Hooked {
            fn interpret(&self, expr: &RenderExpr, ctx: &RenderContext) -> ReactiveViewModel {
                if matches!(expr, RenderExpr::FunctionCall { name, .. } if name == "expand_toggle")
                {
                    let id = match ctx.row().get("id") {
                        Some(Value::String(id)) => id.clone(),
                        _ => String::new(),
                    };
                    *self.toggles_made.lock().unwrap().entry(id).or_default() += 1;
                }
                let made = self.interpreter.interpret(expr, ctx, self);
                let hook = self.hook.lock().unwrap().take();
                if let Some(hook) = hook {
                    hook();
                }
                made
            }
            fn value_fn_lookup<'a>(
                &'a self,
                ctx: &'a RenderContext,
            ) -> Box<dyn holon_api::render_eval::ValueFnLookup + 'a> {
                self.interpreter.value_fn_lookup(self, ctx)
            }
            fn clone_arc(&self) -> Arc<dyn BuilderServices> {
                Arc::new(self.clone())
            }
            fn widget_state_explicit(&self, id: &str) -> Option<WidgetState> {
                self.stub.widget_state_explicit(id)
            }
            fn block_expanded_view(&self, target_id: &str) -> Option<bool> {
                self.stub.block_expanded_view(target_id)
            }
            fn set_block_expanded_view(&self, target_id: &str, expanded: bool) {
                self.stub.set_block_expanded_view(target_id, expanded)
            }
            fn viewport_snapshot(&self) -> Option<crate::render_context::AvailableSpace> {
                self.stub.viewport_snapshot()
            }
            fn ui_state(&self, block_id: &EntityUri) -> HashMap<String, Value> {
                self.stub.ui_state(block_id)
            }
            fn view_changes(&self) -> Option<ViewChanges> {
                self.stub.view_changes()
            }
            fn focused_block(&self) -> Option<EntityUri> {
                self.stub.focused_block()
            }
            fn virtual_child_config(
                &self,
                entity_name: &str,
            ) -> Option<holon_api::entity_profile::VirtualChildConfig> {
                self.stub.virtual_child_config(entity_name)
            }
            fn provider_cache(&self) -> Option<Arc<crate::provider_cache::ProviderCache>> {
                self.stub.provider_cache()
            }
            fn write_tier_admits(&self, subject: &EntityUri) -> bool {
                self.stub.write_tier_admits(subject)
            }
            fn get_block_data(&self, id: &EntityUri) -> (RenderExpr, Vec<Arc<DataRow>>) {
                self.stub.get_block_data(id)
            }
            fn link_classifier(&self) -> &holon_api::link_parser::LinkTargetClassifier {
                self.stub.link_classifier()
            }
            fn resolve_profile(&self, row: &DataRow) -> Option<holon_api::RenderProfile> {
                self.stub.resolve_profile(row)
            }
            fn entity_operations(
                &self,
                entity: &str,
            ) -> Vec<holon_api::render_types::OperationDescriptor> {
                self.stub.entity_operations(entity)
            }
            fn watch_query(
                &self,
                query: &str,
                lang: QueryLanguage,
                context: Option<crate::QueryContext>,
            ) -> Result<holon_api::EnrichedChangeStream> {
                self.stub.watch_query(query, lang, context)
            }
            fn widget_state(&self, id: &str) -> WidgetState {
                self.stub.widget_state(id)
            }
            fn set_widget_open(&self, id: &str, open: bool) {
                self.stub.set_widget_open(id, open)
            }
            fn set_widget_width(&self, id: &str, width: f32, done: bool) {
                self.stub.set_widget_width(id, width, done)
            }
            fn dispatch_intent(&self, intent: crate::operations::OperationIntent) {
                self.stub.dispatch_intent(intent)
            }
            fn dispatch_intent_awaitable(
                &self,
                intent: crate::operations::OperationIntent,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = Result<holon_core::Delivery>> + Send + 'static,
                >,
            > {
                self.stub.dispatch_intent_awaitable(intent)
            }
            fn present_op(
                &self,
                op: holon_api::render_types::OperationDescriptor,
                params: HashMap<String, Value>,
            ) {
                self.stub.present_op(op, params)
            }
            fn runtime_handle(&self) -> tokio::runtime::Handle {
                self.stub.runtime_handle()
            }
            fn search_link_candidates(
                &self,
                query: &str,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = Result<Vec<holon_api::LinkCandidate>>>
                        + Send
                        + 'static,
                >,
            > {
                self.stub.search_link_candidates(query)
            }
        }

        /// The lines around the first line where `shown` and `fresh` differ.
        fn difference(shown: &str, fresh: &str) -> String {
            let (a, b): (Vec<&str>, Vec<&str>) = (shown.lines().collect(), fresh.lines().collect());
            let first = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
            let around = |lines: &[&str]| {
                lines[first.saturating_sub(6)..(first + 6).min(lines.len())].join("\n")
            };
            format!(
                "first difference at line {first}\nshown:\n{}\nfresh:\n{}",
                around(&a),
                around(&b)
            )
        }

        /// A paint: the window snapshots the tree, which makes the content
        /// of every open toggle that has none.
        fn shown_state(tree: &ReactiveViewModel) -> String {
            let shown = serde_json::to_value(tree.snapshot()).expect("a snapshot serializes");
            serde_json::to_string_pretty(&sorted(shown)).expect("a JSON value prints")
        }

        /// The keys of a row are a `HashMap`, whose order differs between two
        /// makings of one row.
        fn sorted(value: serde_json::Value) -> serde_json::Value {
            match value {
                serde_json::Value::Object(map) => {
                    let mut entries: Vec<_> = map.into_iter().collect();
                    entries.sort_by(|a, b| a.0.cmp(&b.0));
                    serde_json::Value::Object(
                        entries.into_iter().map(|(k, v)| (k, sorted(v))).collect(),
                    )
                }
                serde_json::Value::Array(items) => {
                    serde_json::Value::Array(items.into_iter().map(sorted).collect())
                }
                other => other,
            }
        }

        /// Every node of `tree`, with the made content of its toggles.
        fn each_node(tree: &ReactiveViewModel, f: &mut dyn FnMut(&ReactiveViewModel)) {
            f(tree);
            let mut nodes: Vec<Arc<ReactiveViewModel>> = tree.children.clone();
            if let Some(view) = &tree.collection {
                nodes.extend(view.items.lock_ref().iter().cloned());
            }
            if let Some(slot) = &tree.slot {
                nodes.push(slot.content.get_cloned());
            }
            if let Some(content) = tree.lazy_slot.as_ref().and_then(|s| s.cache.get_cloned()) {
                nodes.push(content);
            }
            for node in &nodes {
                each_node(node, f);
            }
        }

        /// For each toggle, by its target and its place among the toggles of
        /// that target: whether it is open, and the content it holds.
        fn toggles(tree: &ReactiveViewModel) -> HashMap<(String, usize), (bool, Option<usize>)> {
            let mut seen = HashMap::new();
            each_node(tree, &mut |node| {
                if let Some(slot) = &node.lazy_slot {
                    let target = node.prop_str("target_id").unwrap_or_default();
                    let place = seen.keys().filter(|(t, _)| *t == target).count();
                    let content = slot.cache.get_cloned().map(|c| Arc::as_ptr(&c) as usize);
                    seen.insert((target, place), (slot.gate.get(), content));
                }
            });
            seen
        }

        fn stop_all(tree: &ReactiveViewModel) {
            if let Some(view) = &tree.collection {
                view.stop();
            }
            crate::reactive_view::walk_children(tree, &|child| stop_all(child));
        }

        async fn settle() {
            // ALLOW(physical_time): the test runtime's clock is paused, so this
            // only lets the drivers run.
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        struct Harness {
            stub: Arc<StubBuilderServices>,
            services: Arc<dyn BuilderServices>,
            hook: Hook,
            row_set: Arc<ReactiveRowSet>,
            row_texts: [String; 2],
            view_row_text: String,
            /// The place of the mode a person clicked, `None` before any click.
            mode: Option<usize>,
            expr: RenderExpr,
            source: String,
            reads: Arc<ViewReads>,
            wakes: std::pin::Pin<Box<dyn futures::Stream<Item = u64> + Send>>,
            way: Way,
            shown: ReactiveViewModel,
            toggles_made: Made,
            /// The first new making that showed a list without the rows it
            /// had before.
            emptied: Option<String>,
            /// Whether the panel's own toggle is open.
            open: bool,
            /// The width the holder gives the panel, when not the window's.
            holder: Option<f32>,
        }

        /// The number of rows each list of `tree` shows, in view order.
        fn list_lengths(tree: &ReactiveViewModel) -> Vec<usize> {
            let mut lengths = Vec::new();
            each_node(tree, &mut |node| {
                if let Some(view) = &node.collection {
                    lengths.push(view.items.lock_ref().len());
                }
            });
            lengths
        }

        impl Harness {
            fn ctx(&self) -> RenderContext {
                let mut row = DataRow::new();
                row.insert("id".into(), Value::String(VIEW_ROW.into()));
                row.insert("content".into(), Value::String(self.view_row_text.clone()));
                let mut ctx = RenderContext::for_row(Arc::new(row));
                ctx.data_source =
                    Some(self.row_set.clone() as Arc<dyn holon_api::ReactiveRowProvider>);
                let holder = self.holder;
                ctx.with_optional_space(self.services.viewport_snapshot().map(
                    |space| match holder {
                        Some(width_px) => crate::render_context::AvailableSpace {
                            width_px,
                            width_physical_px: width_px * space.scale_factor,
                            ..space
                        },
                        None => space,
                    },
                ))
            }

            fn edit(&mut self, i: usize) {
                self.row_texts[i] += " edited";
                self.row_set.apply_change(
                    holon_api::Change::Updated {
                        id: ROWS[i].to_string(),
                        data: super::enriched(row(ROWS[i], &self.row_texts[i])),
                        origin: super::remote_origin(),
                    },
                    1,
                );
            }

            /// What a click on the chevron does: the shown toggle's own handle
            /// and the store (gpui expand_toggle.rs).
            fn fold(&self, target: Option<usize>, open: bool) {
                let target = target.map_or(VIEW_ROW, |i| ROWS[i]);
                each_node(&self.shown, &mut |node| {
                    if node.lazy_slot.is_some()
                        && node.prop_str("target_id").as_deref() == Some(target)
                    {
                        if let Some(expanded) = &node.expanded {
                            expanded.set(open);
                        }
                    }
                });
                self.stub.set_block_expanded_view(target, open);
            }

            /// What a click on the bar does: the switcher's own handle
            /// switches the mode.
            fn click(&self, tree: &ReactiveViewModel) {
                let Some(place) = self.mode else { return };
                let mode = &shipped_modes()[place].0;
                each_node(tree, &mut |node| {
                    if node.widget_name().as_deref() == Some("view_mode_switcher") {
                        node.view_mode_switch().switch_mode(mode, &self.services);
                    }
                });
            }

            fn make(&self, during: Option<&Change>) -> ReactiveViewModel {
                self.reads.making(|| {
                    let tree = self.services.interpret(&self.expr, &self.ctx());
                    if let Some(change) = during {
                        apply_view(&self.stub, change);
                    }
                    tree
                })
            }

            fn start(&self, tree: &ReactiveViewModel) {
                crate::reactive_view::start_reactive_views(
                    tree,
                    &self.services,
                    &tokio::runtime::Handle::current(),
                );
            }

            /// What a making of the current state shows, with the mode the
            /// person clicked; its reads wake nothing.
            async fn fresh(&self) -> String {
                let ctx = self.ctx();
                let tree = crate::reactive::reading_into(Default::default(), || {
                    self.services.interpret(&self.expr, &ctx)
                });
                crate::reactive_view::start_reactive_views(
                    &tree,
                    &self.services,
                    &tokio::runtime::Handle::current(),
                );
                self.click(&tree);
                settle().await;
                let shown = shown_state(&tree);
                stop_all(&tree);
                shown
            }

            async fn remake(&mut self, during: Option<&Change>) {
                // Known gap: a clicked mode does not outlive a new making of
                // its panel.
                self.mode = None;
                let before = list_lengths(&self.shown);
                let mut fresh = self.make(during);
                match self.way {
                    Way::Panel => {
                        crate::reactive_view::take_over_lists(
                            &self.shown,
                            &mut fresh,
                            &*self.services,
                        );
                        self.start(&fresh);
                        self.shown = fresh;
                    }
                    Way::Row => {
                        crate::reactive_view::take_over_lists(
                            &self.shown,
                            &mut fresh,
                            &*self.services,
                        );
                        self.start(&fresh);
                        self.shown = self.shown.with_update(&fresh);
                    }
                }
                if self.emptied.is_none() {
                    let after = list_lengths(&self.shown);
                    if let Some(i) =
                        (0..before.len().min(after.len())).find(|&i| before[i] > 0 && after[i] == 0)
                    {
                        self.emptied = Some(format!(
                            "list {i} shows 0 rows after a new making; it showed {}",
                            before[i]
                        ));
                    }
                }
                settle().await;
            }

            fn woken(&mut self) -> bool {
                let mut woken = false;
                while let Some(Some(_)) = self.wakes.next().now_or_never() {
                    woken = true;
                }
                woken
            }

            /// Does the step; returns the view change to land in the next
            /// making of late content.
            async fn perform(&mut self, change: &Change) -> Option<Change> {
                match change {
                    Change::DuringMaking(inner) => {
                        if let Change::Fold(None, open) = **inner {
                            self.open = open;
                        }
                        self.remake(Some(&**inner)).await
                    }
                    Change::Edit(i) => self.edit(*i),
                    Change::ViewRow => {
                        self.view_row_text += " edited";
                        self.remake(None).await;
                    }
                    Change::Click(place) => {
                        self.mode = Some(*place);
                        self.click(&self.shown);
                    }
                    Change::OpenDuring(target, inner) => {
                        self.open |= target.is_none();
                        if let Change::Fold(None, open) = **inner {
                            self.open = open;
                        }
                        self.fold(*target, true);
                        return Some((**inner).clone());
                    }
                    Change::Fold(target, open) => {
                        if target.is_none() {
                            self.open = *open;
                        }
                        self.fold(*target, *open)
                    }
                    Change::Holder(width) => {
                        self.holder = Some(*width);
                        self.remake(None).await;
                    }
                    Change::Restyle => {
                        self.source = restyled(&self.source);
                        self.expr = holon_api::render_dsl::parse_render_dsl(&self.source)
                            .expect("the restyled panel parses");
                        self.remake(None).await;
                    }
                    plain => apply_view(&self.stub, plain),
                }
                None
            }
        }

        /// A drawer is a part of the window's layout, and no view puts it into
        /// a row. The text of a row reaches its view through the row's shared
        /// data cell, not through a new making. A click also sets the handle
        /// of the row; only a change from outside sets the store alone, and a
        /// row keeps its own handle then (known gap).
        fn fits_a_row(case: &Case) -> bool {
            !reads_drawer(&case.pieces, true)
                && !case
                    .steps
                    .iter()
                    .any(|c| matches!(c, Change::ViewRow) || sets_the_store_alone(c))
        }

        fn sets_the_store_alone(change: &Change) -> bool {
            matches!(change, Change::DuringMaking(inner) | Change::OpenDuring(_, inner)
                if matches!(**inner, Change::Fold(..)))
        }

        /// `open`: whether the panel's own toggle is open; a closed toggle's
        /// content reads nothing.
        fn reads_drawer(pieces: &[Piece], open: bool) -> bool {
            pieces.iter().any(|p| match p {
                Piece::Drawer | Piece::ListOfToggles(Content::Drawer) => true,
                Piece::Toggle(Content::Drawer) => open,
                _ => false,
            })
        }

        fn reads_size(pieces: &[Piece], open: bool) -> bool {
            pieces.iter().any(|p| match p {
                Piece::Text | Piece::Toggle(Content::Plain | Content::Row) => false,
                Piece::Toggle(_) => open,
                _ => true,
            })
        }

        /// Whether `change` must wake no panel made of `pieces`; `open` is the
        /// panel's own toggle after the change.
        fn wakes_no_panel(pieces: &[Piece], change: &Change, open: bool) -> bool {
            match change {
                Change::Sidebar(_) => !reads_drawer(pieces, open),
                Change::Size(_) => !reads_size(pieces, open),
                Change::Fold(Some(_), _) => true,
                Change::Fold(None, _) => !pieces.iter().any(|p| matches!(p, Piece::Toggle(_))),
                Change::DuringMaking(inner) => wakes_no_panel(pieces, inner, open),
                Change::Edit(_)
                | Change::ViewRow
                | Change::Click(_)
                | Change::Holder(_)
                | Change::Restyle => true,
                Change::OpenDuring(target, inner) => {
                    wakes_no_panel(pieces, &Change::Fold(*target, true), open)
                        && wakes_no_panel(pieces, inner, open)
                }
            }
        }

        /// A panel made of `source` over the list rows `rows` (id, text).
        fn harness(way: Way, source: &str, rows: &[(&str, &str)]) -> Harness {
            let stub = Arc::new(
                StubBuilderServices::new()
                    .with_view_state()
                    .with_profile(window_profile()),
            );
            stub.view_state().ui.set_viewport(viewport(1200.0));
            let hook: Hook = Arc::default();
            let toggles_made = Made::default();
            let services: Arc<dyn BuilderServices> = Arc::new(Hooked {
                stub: stub.clone(),
                interpreter: Arc::new(crate::shadow_builders::build_shadow_interpreter()),
                hook: hook.clone(),
                toggles_made: toggles_made.clone(),
            });
            let row_set = Arc::new(ReactiveRowSet::new());
            row_set.set_generation(1);
            for (id, content) in rows {
                row_set.apply_change(
                    holon_api::Change::Created {
                        data: super::enriched(row(id, content)),
                        origin: super::remote_origin(),
                    },
                    1,
                );
            }
            let expr = holon_api::render_dsl::parse_render_dsl(source).expect("the panel parses");
            let reads = ViewReads::new(
                services.view_changes().expect("the stub has a view state"),
                ReadSink::default(),
            );
            let mut wakes: std::pin::Pin<Box<dyn futures::Stream<Item = u64> + Send>> =
                Box::pin(reads.wakes().to_stream());
            assert_eq!(
                wakes.next().now_or_never(),
                Some(Some(0)),
                "no wake before a making"
            );
            Harness {
                stub,
                services,
                hook,
                row_set,
                row_texts: rows
                    .iter()
                    .take(2)
                    .map(|(_, text)| text.to_string())
                    .collect::<Vec<_>>()
                    .try_into()
                    .unwrap_or_default(),
                view_row_text: "the view".to_string(),
                mode: None,
                expr,
                source: source.to_string(),
                reads,
                wakes,
                way,
                shown: ReactiveViewModel::empty(),
                toggles_made,
                emptied: None,
                open: false,
                holder: None,
            }
        }

        async fn check(case: &Case) -> Result<(), String> {
            let source = format!(
                "column({})",
                case.pieces
                    .iter()
                    .map(|p| dsl(*p))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            let mut h = harness(case.way, &source, &[(ROWS[0], "one"), (ROWS[1], "two")]);
            h.shown = h.make(None);
            h.start(&h.shown);
            settle().await;
            let mut errors = Vec::new();
            each_node(&h.shown, &mut |node| {
                if node.is_error() {
                    errors.push(node.prop_str("message").unwrap_or_default());
                }
            });
            if !errors.is_empty() {
                return Err(format!("the panel holds error nodes: {errors:?}"));
            }
            let first = shown_state(&h.shown);
            let fresh = h.fresh().await;
            if first != fresh {
                return Err(format!(
                    "two makings of one state differ; the oracle needs them equal\n\
                     {}",
                    difference(&first, &fresh)
                ));
            }
            for (n, change) in case.steps.iter().enumerate() {
                let toggles_before = toggles(&h.shown);
                let mut during = h.perform(change).await;
                let mut woken = false;
                let mut paints = 0;
                let mut painted = false;
                // The window paints after each change and after each new
                // making; a change that lands while a paint makes late content
                // gets a paint of its own.
                loop {
                    settle().await;
                    if h.woken() {
                        if !woken && wakes_no_panel(&case.pieces, change, h.open) {
                            return Err(format!(
                                "step {n} {change:?}: woke a panel that reads nothing it changed"
                            ));
                        }
                        woken = true;
                        h.remake(None).await;
                    } else if painted {
                        break;
                    }
                    paints += 1;
                    if paints > 4 {
                        return Err(format!("step {n} {change:?}: woken again at each paint"));
                    }
                    painted = true;
                    if let Some(inner) = during.take() {
                        let stub = h.stub.clone();
                        *h.hook.lock().unwrap() = Some(Box::new(move || apply_view(&stub, &inner)));
                        let _ = shown_state(&h.shown);
                        if let Some(unfired) = h.hook.lock().unwrap().take() {
                            unfired();
                        }
                    } else {
                        let _ = shown_state(&h.shown);
                    }
                }
                if let Some(emptied) = h.emptied.take() {
                    return Err(format!("step {n} {change:?}: {emptied}"));
                }
                let after = shown_state(&h.shown);
                let fresh = h.fresh().await;
                if after != fresh {
                    return Err(format!(
                        "step {n} {change:?}: asleep (panel woken: {woken})\n{}",
                        difference(&after, &fresh)
                    ));
                }
                let toggles_after = toggles(&h.shown);
                for (key, (open, content)) in &toggles_after {
                    if let Some((false, before)) = toggles_before.get(key) {
                        if !open && content.is_some() && content != before {
                            return Err(format!(
                                "step {n} {change:?}: the closed toggle {key:?} made its content"
                            ));
                        }
                    }
                }
            }
            stop_all(&h.shown);
            Ok(())
        }

        fn run(case: &Case) -> Result<(), String> {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .expect("a test runtime")
                .block_on(check(case))
        }

        fn content() -> impl Strategy<Value = Content> {
            prop_oneof![
                Just(Content::Plain),
                Just(Content::Size),
                Just(Content::Drawer),
                Just(Content::Row),
                Just(Content::Nested),
                Just(Content::Entity),
            ]
        }

        fn piece() -> impl Strategy<Value = Piece> {
            prop_oneof![
                Just(Piece::Text),
                Just(Piece::IfSpace),
                Just(Piece::Drawer),
                content().prop_map(Piece::Toggle),
                content().prop_map(Piece::ListOfToggles),
                Just(Piece::Entities),
                Just(Piece::Switcher),
            ]
        }

        fn view_change() -> impl Strategy<Value = Change> {
            prop_oneof![
                any::<bool>().prop_map(Change::Sidebar),
                proptest::sample::select(vec![400.0f32, 700.0, 1200.0]).prop_map(Change::Size),
                (proptest::option::of(0..ROWS.len()), any::<bool>())
                    .prop_map(|(target, open)| Change::Fold(target, open)),
            ]
        }

        fn case() -> impl Strategy<Value = Case> {
            let target = proptest::option::of(0..ROWS.len());
            let change = prop_oneof![
                6 => view_change(),
                1 => view_change().prop_map(|c| Change::DuringMaking(Box::new(c))),
                1 => (0..ROWS.len()).prop_map(Change::Edit),
                1 => Just(Change::ViewRow),
                1 => (0..MODES).prop_map(Change::Click),
                1 => (target, view_change())
                    .prop_map(|(t, c)| Change::OpenDuring(t, Box::new(c))),
                1 => proptest::sample::select(vec![400.0f32, 700.0, 1200.0])
                    .prop_map(Change::Holder),
                1 => Just(Change::Restyle),
            ];
            (
                prop_oneof![Just(Way::Panel), Just(Way::Row)],
                proptest::collection::vec(piece(), 1..4),
                proptest::collection::vec(change, 1..7),
            )
                .prop_map(|(way, pieces, steps)| Case { way, pieces, steps })
                .prop_filter("a row holds no drawer and gets no new view row", |c| {
                    c.way == Way::Panel || fits_a_row(c)
                })
        }

        fn fixed_cases() -> Vec<Case> {
            use Change::*;
            let case = |pieces: Vec<Piece>, steps: Vec<Change>| Case {
                way: Way::Panel,
                pieces,
                steps,
            };
            let panels = vec![
                case(
                    vec![Piece::Text],
                    vec![Sidebar(false), Size(400.0), Fold(None, true)],
                ),
                case(
                    vec![Piece::Toggle(Content::Plain)],
                    vec![Fold(None, true), Size(400.0), Sidebar(false)],
                ),
                case(
                    vec![Piece::ListOfToggles(Content::Plain)],
                    vec![
                        Fold(Some(0), true),
                        Fold(Some(1), true),
                        Fold(Some(0), false),
                    ],
                ),
                case(vec![Piece::IfSpace], vec![Size(400.0), Size(1200.0)]),
                case(vec![Piece::Drawer], vec![Sidebar(false), Sidebar(true)]),
                case(
                    vec![Piece::IfSpace],
                    vec![DuringMaking(Box::new(Size(400.0)))],
                ),
                case(
                    vec![Piece::Drawer],
                    vec![DuringMaking(Box::new(Sidebar(false)))],
                ),
                case(
                    vec![Piece::Toggle(Content::Size)],
                    vec![Fold(None, true), Size(400.0)],
                ),
                case(
                    vec![Piece::Toggle(Content::Drawer)],
                    vec![Fold(None, true), Sidebar(false)],
                ),
                case(
                    vec![Piece::ListOfToggles(Content::Plain), Piece::Text],
                    vec![Fold(Some(0), true), Size(400.0)],
                ),
                case(vec![Piece::Switcher], vec![Click(1), Size(400.0)]),
                case(vec![Piece::Switcher], vec![Click(2), Size(400.0)]),
                case(vec![Piece::Switcher], vec![Click(1), ViewRow]),
                case(vec![Piece::Switcher], vec![Click(2), Edit(0)]),
                case(
                    vec![Piece::Switcher, Piece::Drawer],
                    vec![Click(1), Sidebar(false), Fold(Some(0), true)],
                ),
                case(
                    vec![Piece::ListOfToggles(Content::Row)],
                    vec![Fold(Some(0), true), Edit(0)],
                ),
                case(
                    vec![Piece::Toggle(Content::Row)],
                    vec![Fold(None, true), ViewRow],
                ),
                case(
                    vec![Piece::Toggle(Content::Size)],
                    vec![OpenDuring(None, Box::new(Size(400.0)))],
                ),
                case(
                    vec![Piece::Toggle(Content::Nested)],
                    vec![Fold(None, true), Size(400.0)],
                ),
                case(
                    vec![Piece::ListOfToggles(Content::Size)],
                    vec![Fold(Some(0), true), Size(400.0)],
                ),
                case(
                    vec![Piece::Toggle(Content::Size)],
                    vec![Fold(None, true), Fold(None, false), Size(400.0)],
                ),
                case(
                    vec![Piece::Toggle(Content::Size)],
                    vec![Fold(None, true), Holder(400.0)],
                ),
                case(
                    vec![Piece::Toggle(Content::Size)],
                    vec![
                        Fold(None, true),
                        Fold(None, false),
                        Holder(1200.0),
                        Size(400.0),
                    ],
                ),
                case(vec![Piece::ListOfToggles(Content::Plain)], vec![Restyle]),
                case(
                    vec![Piece::Toggle(Content::Row)],
                    vec![Fold(None, true), Restyle],
                ),
                case(
                    vec![Piece::ListOfToggles(Content::Size)],
                    vec![Fold(Some(0), true), Holder(400.0), Holder(1200.0)],
                ),
                case(
                    vec![Piece::ListOfToggles(Content::Plain)],
                    vec![Size(400.0), Fold(Some(0), true)],
                ),
                case(
                    vec![Piece::ListOfToggles(Content::Plain)],
                    vec![Fold(Some(0), true), Size(400.0), Size(1200.0)],
                ),
                case(
                    vec![Piece::Toggle(Content::Row)],
                    vec![DuringMaking(Box::new(Fold(None, true)))],
                ),
                case(
                    vec![
                        Piece::ListOfToggles(Content::Plain),
                        Piece::Toggle(Content::Plain),
                    ],
                    vec![OpenDuring(Some(0), Box::new(Fold(None, true)))],
                ),
                case(
                    vec![Piece::IfSpace, Piece::Entities],
                    vec![Holder(700.0), Size(400.0)],
                ),
                case(vec![Piece::Entities], vec![Size(400.0)]),
                case(vec![Piece::Entities], vec![Holder(700.0), Size(400.0)]),
                case(
                    vec![Piece::Toggle(Content::Entity)],
                    vec![Holder(700.0), Fold(None, true), Size(400.0)],
                ),
                case(
                    vec![Piece::Toggle(Content::Entity)],
                    vec![Holder(700.0), OpenDuring(None, Box::new(Size(400.0)))],
                ),
                case(
                    vec![Piece::Toggle(Content::Entity)],
                    vec![Fold(None, true), Holder(700.0), Size(400.0)],
                ),
                case(
                    vec![Piece::Toggle(Content::Size)],
                    vec![Holder(400.0), Fold(None, true)],
                ),
                case(
                    vec![Piece::Toggle(Content::Size)],
                    vec![Fold(None, true), DuringMaking(Box::new(Size(400.0)))],
                ),
                case(
                    vec![Piece::Toggle(Content::Nested)],
                    vec![
                        OpenDuring(None, Box::new(Sidebar(false))),
                        OpenDuring(None, Box::new(Size(400.0))),
                        Restyle,
                        Size(700.0),
                    ],
                ),
                case(
                    vec![Piece::Toggle(Content::Nested)],
                    vec![
                        OpenDuring(Some(0), Box::new(Fold(None, true))),
                        DuringMaking(Box::new(Size(400.0))),
                    ],
                ),
                case(
                    vec![Piece::Toggle(Content::Nested)],
                    vec![OpenDuring(Some(0), Box::new(Fold(None, true))), Size(400.0)],
                ),
                case(
                    vec![Piece::Toggle(Content::Entity)],
                    vec![Fold(None, true), Fold(None, false), Size(400.0)],
                ),
            ];
            let rows: Vec<Case> = panels
                .iter()
                .filter(|c| fits_a_row(c))
                .map(|c| Case {
                    way: Way::Row,
                    ..c.clone()
                })
                .collect();
            panels.into_iter().chain(rows).collect()
        }

        /// Paints and makes the panel again until nothing wakes it.
        async fn come_to_rest(h: &mut Harness) {
            loop {
                let _ = shown_state(&h.shown);
                settle().await;
                if !h.woken() {
                    return;
                }
                h.remake(None).await;
            }
        }

        /// The two collections whose drivers make their rows again for a size
        /// change: a flat list and a tree.
        const COLLECTIONS: [&str; 2] = ["list(#{", r#"tree(#{parent_id: col("parent_id"), "#];

        /// A `collection` of `n` toggles whose content reads the size, at rest.
        async fn list_of(n: usize, collection: &str) -> (Harness, Vec<String>) {
            let ids: Vec<String> = (0..n).map(|i| format!("block:n{i}")).collect();
            let rows: Vec<(&str, &str)> = ids.iter().map(|id| (id.as_str(), "line")).collect();
            let source = format!(
                r#"{collection}item_template: expand_toggle(#{{header: text(col("content")), content: {}}})}})"#,
                if_space("narrow body", "wide body")
            );
            let mut h = harness(Way::Panel, &source, &rows);
            h.shown = h.make(None);
            h.start(&h.shown);
            come_to_rest(&mut h).await;
            (h, ids)
        }

        fn set_open(h: &Harness, id: &str, open: bool) {
            each_node(&h.shown, &mut |node| {
                if node.prop_str("target_id").as_deref() == Some(id) {
                    if let Some(expanded) = &node.expanded {
                        expanded.set(open);
                    }
                }
            });
            h.stub.set_block_expanded_view(id, open);
        }

        /// The one list of `tree`.
        fn the_list(tree: &ReactiveViewModel) -> Arc<crate::reactive_view::ReactiveView> {
            let mut lists = Vec::new();
            each_node(tree, &mut |node| lists.extend(node.collection.clone()));
            assert_eq!(lists.len(), 1, "the panel holds one list");
            lists.remove(0)
        }

        /// The count is the rule itself (one open toggle, one size change),
        /// not a space of inputs: a size change makes each row at most once
        /// and reaches the list as at most one change, for any count of rows.
        async fn count_one_row(
            rows: usize,
            collection: &str,
            close_again: bool,
        ) -> Result<(), String> {
            use futures_signals::signal_vec::SignalVecExt;
            let (mut h, ids) = list_of(rows, collection).await;
            let opened = [true, false];
            for open in &opened[..if close_again { 2 } else { 1 }] {
                set_open(&h, &ids[0], *open);
                come_to_rest(&mut h).await;
            }
            let woken_before = h.woken();
            h.toggles_made.lock().unwrap().clear();
            let list = the_list(&h.shown);
            let mut changes = list.items.signal_vec_cloned().to_stream();
            while let Some(Some(_)) = changes.next().now_or_never() {}
            h.stub.view_state().ui.set_viewport(viewport(400.0));
            settle().await;
            let panel_woken = h.woken();
            if panel_woken {
                h.remake(None).await;
            }
            come_to_rest(&mut h).await;
            let mut list_changes = Vec::new();
            while let Some(Some(change)) = changes.next().now_or_never() {
                list_changes.push(match change {
                    futures_signals::signal_vec::VecDiff::Replace { .. } => "Replace",
                    futures_signals::signal_vec::VecDiff::UpdateAt { .. } => "UpdateAt",
                    _ => "other",
                });
            }
            if !Arc::ptr_eq(&list, &the_list(&h.shown)) {
                stop_all(&h.shown);
                return Err("the size change replaced the list".to_string());
            }
            if list_changes.len() > 1 {
                stop_all(&h.shown);
                return Err(format!(
                    "a size change reached the list of {rows} rows as {} changes: {:?}",
                    list_changes.len(),
                    list_changes
                        .iter()
                        .fold(std::collections::BTreeMap::new(), |mut m, k| {
                            *m.entry(*k).or_insert(0usize) += 1;
                            m
                        })
                ));
            }
            let made = h.toggles_made.lock().unwrap().clone();
            let fresh = h.fresh().await;
            let after = shown_state(&h.shown);
            stop_all(&h.shown);
            if after != fresh {
                return Err(format!(
                    "asleep after the size change\n{}",
                    difference(&after, &fresh)
                ));
            }
            let twice: Vec<_> = made.iter().filter(|(_, n)| **n > 1).collect();
            if woken_before || !twice.is_empty() {
                return Err(format!(
                    "a size change made {} rows, these more than once: {twice:?} \
                     (panel woken: {panel_woken})",
                    made.values().sum::<usize>()
                ));
            }
            Ok(())
        }

        #[test]
        fn a_size_change_makes_each_row_at_most_once() {
            crate::shadow_builders::register_render_dsl_widget_names();
            let mut failures: Vec<String> = Vec::new();
            for collection in COLLECTIONS {
                for rows in [20, 100] {
                    for close_again in [false, true] {
                        let verdict = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .start_paused(true)
                            .build()
                            .expect("a test runtime")
                            .block_on(count_one_row(rows, collection, close_again));
                        if let Err(e) = verdict {
                            failures.push(format!(
                                "{collection} {rows} rows, closed again: {close_again}: {e}"
                            ));
                        }
                    }
                }
            }
            assert!(failures.is_empty(), "{}", failures.join("\n\n"));
        }

        /// Typing in one row of the list while another row has an open toggle
        /// that reads the size; a fixed count, like the size change.
        async fn count_typing() -> Result<(), String> {
            let (mut h, ids) = list_of(100, COLLECTIONS[0]).await;
            set_open(&h, &ids[0], true);
            come_to_rest(&mut h).await;
            let woken_before = h.woken();
            h.toggles_made.lock().unwrap().clear();
            h.row_set.apply_change(
                holon_api::Change::Updated {
                    id: ids[5].clone(),
                    data: super::enriched(row(&ids[5], "line typed")),
                    origin: super::remote_origin(),
                },
                1,
            );
            settle().await;
            let panel_woken = h.woken();
            if panel_woken {
                h.remake(None).await;
            }
            come_to_rest(&mut h).await;
            let made = h.toggles_made.lock().unwrap().clone();
            let fresh = h.fresh().await;
            let after = shown_state(&h.shown);
            stop_all(&h.shown);
            if after != fresh {
                return Err(format!(
                    "the typed text is not shown\n{}",
                    difference(&after, &fresh)
                ));
            }
            let typed_once = HashMap::from([(ids[5].clone(), 1)]);
            if woken_before || made != typed_once {
                return Err(format!(
                    "typing in {} made these rows: {made:?} (panel woken: {panel_woken})",
                    ids[5]
                ));
            }
            Ok(())
        }

        #[test]
        fn typing_in_a_row_makes_that_row_once() {
            crate::shadow_builders::register_render_dsl_widget_names();
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .expect("a test runtime")
                .block_on(count_typing())
                .unwrap();
        }

        #[test]
        fn a_change_wakes_exactly_what_it_changes() {
            crate::shadow_builders::register_render_dsl_widget_names();
            let mut failures: Vec<String> = fixed_cases()
                .iter()
                .filter_map(|case| run(case).err().map(|e| format!("fixed {case:?}: {e}")))
                .collect();
            let mut runner =
                proptest::test_runner::TestRunner::new(proptest::test_runner::Config {
                    cases: 1100,
                    failure_persistence: None,
                    ..proptest::test_runner::Config::default()
                });
            if let Err(e) = runner.run(&case(), |case| run(&case).map_err(TestCaseError::fail)) {
                failures.push(format!("drawn: {e}"));
            }
            assert!(failures.is_empty(), "{}", failures.join("\n\n"));
        }
    }
}
