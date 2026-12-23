pub(crate) use std::sync::Arc;

pub(crate) use holon_api::Value;

pub(crate) use crate::reactive_view_model::CollectionVariant;
pub(crate) use crate::reactive_view_model::ItemFlow;
pub(crate) use crate::reactive_view_model::ReactiveViewModel as ViewModel;
pub(crate) use crate::render_interpreter::BuilderArgs;
pub(crate) use crate::render_interpreter::WithEntity;

pub(crate) type BA<'a> = BuilderArgs<'a, crate::reactive_view_model::ReactiveViewModel>;

impl ViewModel {
    /// This snapshot of `ba`'s rows in the order of `sort_keys`, with a notice
    /// when the rows lack one of these columns.
    pub(crate) fn below_sort_notice<'a>(
        mut self,
        ba: &BA<'_>,
        sort_keys: impl IntoIterator<Item = &'a holon_api::render_eval::SortKey>,
    ) -> Self {
        let columns = holon_api::render_eval::SortColumns::new(
            sort_keys.into_iter().map(|key| key.column.clone()),
            ba.ctx.data_rows.to_vec(),
            ba.services.profile_signal().get_cloned(),
        );
        let widget = self.widget_name().expect("a sorted view is a widget");
        let notice = crate::sort_notice::sort_notice(&widget, &columns, None);
        match &self.collection {
            Some(view) => view.notice.set(notice),
            None => self.children.splice(0..0, notice).for_each(drop),
        }
        self
    }
}

/// Compute the `VirtualChildSlot` from a `virtual_parent` arg string or
/// context default — `None` for a collection that did not ask for a slot.
///
/// The trailing "type here to create" slot is OPT-IN: a collection declares it
/// with `creation_slot: true` (the `tree_view` variant of
/// `assets/default/types/collection_profile.yaml`). Read-only navigation trees
/// — the left sidebar's page list, the right sidebar's outline mirror — omit
/// the flag and get no slot AT ALL. Gating here rather than inside
/// `resolve_creation_parent` is what makes the omission mean something: the
/// `virtual_parent` fallbacks below derive the container FROM the rendered
/// rows, so the flat-shape test in `resolve_creation_parent` is satisfied by
/// construction and every later gate is unreachable (that is how a
/// `block:__virtual:<page>` phantom row reached Martin's sidebar, desyncing the
/// tree provider from its `row_map` on each disclosure toggle).
///
/// When `virtual_parent` is an explicit string arg (resolved from the
/// `Bool(true)` sentinel by `resolve_virtual_parent`), use it. Otherwise,
/// fall back to the context row's `id` column — which is the surrounding
/// entity when a tree collection is being built inside a `render_entity` or
/// `live_block` render. This default lets the PBT's explicit render-source
/// expressions (which have no sentinel resolution) still produce a slot.
pub(crate) fn virtual_child_slot_from_arg(
    ba: &BA<'_>,
) -> Result<Option<crate::reactive_view::VirtualChildSlot>, String> {
    // `creation_slot: true` ALSO gates the top-level "create a new root entity"
    // slot for a flat `no_parent` forest (BugFunnel #61 / #67), which
    // `resolve_creation_parent` reads as `allow_root_creation`.
    let creation_slot = ba.args.get_bool("creation_slot").unwrap_or(false);
    if !creation_slot {
        return Ok(None);
    }
    // An EXPLICIT `virtual_parent` (the DSL author naming the container) is the
    // only form allowed to afford a creation slot on an EMPTY collection — it
    // is the author's assertion of where a first child belongs. The two
    // fallbacks below derive the container from context and stay implicit.
    let explicit = ba.args.get_string("virtual_parent").map(|s| s.to_string());
    let Some(vp) = explicit
        .clone()
        // Streaming path: context row IS the parent block.
        .or_else(|| {
            holon_api::row_id_of(ba.ctx.row())
                .entity()
                .map(|uri| uri.as_str().to_string())
        })
        // Static/snapshot path: context rows are children; first
        // row's parent_id is the common parent.
        .or_else(|| {
            ba.ctx
                .data_rows
                .first()
                .and_then(|r| r.get("parent_id"))
                .and_then(|v| v.as_string())
                .map(|s| s.to_string())
        })
    else {
        return Ok(None);
    };
    let uri = crate::render_interpreter::render_spec_block_uri("virtual_parent", &vp)?;
    let entity_name = uri.scheme().to_string();
    let Some(config) = ba.services.virtual_child_config(&entity_name) else {
        return Ok(None);
    };
    Ok(Some(crate::reactive_view::VirtualChildSlot {
        defaults: config.defaults,
        parent_id: uri,
        allow_root_creation: creation_slot,
        parent_is_explicit: explicit.is_some(),
    }))
}

/// Build a virtual child DataRow from a `VirtualChildSlot`.
///
/// The synthetic id is `<parent_scheme>:__virtual:<parent_local>` so
/// `EntityUri::scheme()` returns the parent's entity type (e.g. `"block"`)
/// — keeping the profile resolver happy. The `__virtual` marker lives in the
/// **local** part of the URI, not the scheme, so it doesn't get parsed as an
/// entity type. `parse_virtual_id` (`view_event_handler.rs`) recognises this
/// shape and dispatches `<entity>.create` on submit.
///
/// The `defaults` HashMap from the
/// entity profile fills in the rest of the columns.
pub(crate) fn virtual_child_row(
    parent: &holon_api::EntityUri,
    defaults: &std::collections::HashMap<String, holon_api::Value>,
) -> Arc<holon_api::widget_spec::DataRow> {
    let virtual_key = crate::row_origin::RowOrigin::creation_placeholder_id(parent);
    // Defaults FIRST — see `creation_slot_keyed_row`: they carry the declared
    // schema, the structural columns below must win.
    let mut row: std::collections::HashMap<String, Value> = defaults.clone();
    row.insert("id".to_string(), Value::String(virtual_key));
    row.insert(
        "parent_id".to_string(),
        Value::String(parent.as_str().to_string()),
    );
    row.insert(
        "sort_key".to_string(),
        Value::String(holon_api::render_eval::AFTER_ALL_ROWS.to_string()),
    );
    Arc::new(row)
}

/// Interpret a virtual child row through a template and return the ViewModel.
///
/// Used by collection builders in the static/snapshot path (signal
/// re-interpretation) where items are eagerly interpreted from data rows.
/// An affordance is a rendered row, not a block, so it normally renders
/// through the read-only
/// [`creation_affordance_template`](crate::reactive_view::creation_affordance_template)
/// rather than the collection's `item_template`. The one exception — shared
/// with the streaming path — is a slot the caret is seated on: it renders
/// through `item_template` so the `editing` variant mounts an editor
/// ([`caret_is_on_row`](crate::reactive_view::caret_is_on_row)).
pub(crate) fn interpret_virtual_child(
    ba: &BA<'_>,
    template: &holon_api::render_types::RenderExpr,
) -> Result<Option<ViewModel>, String> {
    let Some(slot) = virtual_child_slot_from_arg(ba)? else {
        return Ok(None);
    };
    // Bug 2A: parent the creation slot at the query's focus root (resolved from
    // the rendered rows), not the static container `slot.parent_id`. `None`
    // (empty / not-yet-resolvable) → no slot rather than a silent mis-parent.
    let Some(parent) = crate::row_origin::offered_creation_parent(
        &ba.ctx.data_rows,
        &slot.parent_id,
        slot.allow_root_creation,
        slot.parent_is_explicit,
        ba.services,
    ) else {
        return Ok(None);
    };
    let row = virtual_child_row(&parent, &slot.defaults);
    let affordance = crate::reactive_view::creation_affordance_template();
    let template = if crate::reactive_view::caret_is_on_row(&row, ba.services) {
        template
    } else {
        &affordance
    };
    let row_ctx = ba.ctx.with_row(row, ba.services);
    Ok(Some((ba.interpret)(template, &row_ctx)))
}

/// Weave the session-level advice sidecar (ADR 0022) into a static collection's
/// items on the PURE/snapshot path — the read side of the sidecar the reactive
/// weaver / composed settle populate (`crate::advice_weaver`).
///
/// For each item whose id is an anchor with woven advice, the advice rows are
/// interpreted through the READ-ONLY advice template (never the editable
/// `item_template`) and appended as DIRECT children of the anchor item, each
/// stamped with its `Occurrence::Placed(for_placement(lesson, anchor))`
/// coordinate. Appending under the anchor item (not as flat siblings) is what
/// makes the woven rows show up under `node.children` where the keystone
/// snapshot invariant (`inv-advice-rows-woven`) reads them. A byte-for-byte
/// no-op when the sidecar has no entry for the anchor (the common case).
pub(crate) fn weave_advice_into_items(ba: &BA<'_>, items: Vec<ViewModel>) -> Vec<ViewModel> {
    items
        .into_iter()
        .map(|item| weave_advice_into_item(ba, item))
        .collect()
}

fn weave_advice_into_item(ba: &BA<'_>, mut item: ViewModel) -> ViewModel {
    let Some(anchor) = item.row_id() else {
        return item;
    };
    let advice_rows = ba.services.advice_children(&anchor);
    if advice_rows.is_empty() {
        return item;
    }
    let template = crate::reactive_view::advice_readonly_template();
    for row in advice_rows {
        let occurrence = crate::advice_weaver::advice_row_occurrence(&row);
        let row_ctx = ba.ctx.with_row(row, ba.services);
        let mut vm = (ba.interpret)(&template, &row_ctx);
        vm.occurrence = occurrence;
        item.children.push(Arc::new(vm));
    }
    item
}

/// Re-derive a leaf widget's `content` prop from one column of a CDC row.
///
/// `None` means the row does not carry `field` at all — a pre-first-batch
/// empty row, or a `col()` name outside the projection. The caller keeps its
/// build-time snapshot instead of blanking the widget.
///
/// A present value is stringified deliberately (`to_display_string`), the same
/// coercion the build-time snapshot applies via
/// `ResolvedArgs::get_positional_string`: an INTEGER column renders its digits
/// and only SQL NULL renders empty.
pub(crate) fn content_from_row(
    row: &holon_api::widget_spec::DataRow,
    field: &str,
) -> Option<String> {
    row.get(field).map(|v| v.to_display_string())
}

/// Parse a colour prop against the shared theme vocabulary, or name the fault.
///
/// An unknown name becomes an error widget when the layout doc is built, the
/// same moment a bad `live_query(source: ...)` is refused and the same moment
/// `inv-frontend-no-error-widgets` can see it. The vocabulary itself lives in
/// [`crate::theme_arg`], so every frontend answers "is this a colour?" the same
/// way.
///
/// An EMPTY value means "unset" and is not a colour: `card` and `icon` default
/// their colour parameter to `""`, so refusing it would break every call site
/// that never asked for a colour.
pub(crate) fn theme_token_prop(builder: &str, prop: &str, raw: &str) -> Result<String, String> {
    crate::theme_arg::resolve_colour_arg(raw)
        .map(|token| token.as_str().to_string())
        .map_err(|e| format!("{builder}(#{{{prop}: {raw:?}}}): {e}"))
}

/// The row operation named `op`, bound as the widget's one operation, when the
/// row is offered it; no operation otherwise. Reads `ctx.operations`, which the
/// write tier has already filtered, so a widget that offers what it binds never
/// offers a write the dispatcher refuses.
pub(crate) fn offered_operation(
    ctx: &crate::RenderContext,
    op: &str,
) -> Vec<holon_api::render_types::OperationWiring> {
    ctx.operations
        .iter()
        .filter(|w| w.descriptor.name == op)
        .take(1)
        .cloned()
        .collect()
}
