use super::prelude::*;
use crate::render_interpreter::TreeInputs;
use crate::render_interpreter::shared_tree_build;

holon_macros::widget_builder! {
    raw fn tree(ba: BA<'_>) -> ViewModel {
        tracing::debug!("[VIRTUAL_CHILD] tree::build dispatched! creation_slot={:?} virtual_parent={:?}",
            ba.args.get_bool("creation_slot"),
            ba.args.get_string("virtual_parent"));
        // These two become typed `Expr` params when `tree` migrates off
        // `raw fn`; the helpers they feed no longer read the arg bag.
        let __template = ba.args.get_template("item_template")
            .or(ba.args.get_template("item"));
        let __parent_id = ba.args.get_template("parent_id");

        let __sort_key = match holon_api::render_eval::SortKey::from_args(ba.args) {
            Ok(sort_key) => sort_key.unwrap_or_else(holon_api::render_eval::SortKey::store_order),
            Err(msg) => return ViewModel::error("tree", msg),
        };
        let __layout = match CollectionVariant::parse("tree", "tree", &ba.args.named) {
            Ok(layout) => layout,
            Err(msg) => return ViewModel::error("tree", msg),
        };
        let __rules = match crate::row_pipeline::parse_rules_arg(ba.args.named.get("rules")) {
            Ok(rules) => rules,
            Err(msg) => return ViewModel::error("tree", msg),
        };
        let __root_sort_key = match crate::row_pipeline::extract_root_sort_key(&__rules) {
            Ok(root_sort_key) => root_sort_key,
            Err(msg) => return ViewModel::error("tree", msg),
        };

        let __parent_space = ba.ctx.available_space();
        match (__template, ba.ctx.data_source.clone()) {
            (Some(tmpl), Some(ds)) => {
                // Streaming path: the creation placeholder is injected as a
                // REACTIVE virtual row via `AppendedRowsProvider::creation_slot`
                // (wired in the collection driver from `virtual_child`), NOT as a
                // ViewModel snapshot. A snapshot is interpreted once (unfocused →
                // read-only `rendered_text`) and never re-resolves on focus; as a
                // real row it re-resolves `rendered_text` → `editable_text` on
                // focus exactly like the other rows.
                let virtual_child = match virtual_child_slot_from_arg(&ba) {
                    Ok(slot) => slot,
                    Err(msg) => return ViewModel::error("tree", msg),
                };
                let __context_root = crate::render_interpreter::collection_context_root_id(&ba);
                ViewModel::streaming_collection("tree", tmpl.clone(), ds, __layout.gap, __layout.flow, Some(__sort_key), __parent_space, None, virtual_child, __rules, __context_root, Default::default())
            }
            (Some(tmpl), None) => {
                let mut flat: Vec<(ViewModel, usize, std::collections::HashMap<String, Value>)> =
                    shared_tree_build(&ba, &TreeInputs::new(tmpl, __parent_id, &__sort_key, __root_sort_key.as_ref(), &__rules));
                // Push the creation slot BEFORE the empty check so it renders even
                // for empty collections — the user needs to create the first child
                // via the slot. Static/snapshot path only (live-query / MCP / PBT);
                // the streaming path above injects it as a reactive row instead.
                let vc = match interpret_virtual_child(&ba, tmpl) {
                    Ok(vc) => vc,
                    Err(msg) => return ViewModel::error("tree", msg),
                };
                if let Some(vc) = vc {
                    flat.push((vc, 0, crate::reactive_view::creation_slot_chrome()));
                }
                if flat.is_empty() {
                    return ViewModel::leaf("text", Value::String("[tree: no item_template]".into()));
                }
                let items = weave_advice_into_items(&ba, flat_tree_items(flat));
                ViewModel::static_collection("tree", items, __layout.gap, __layout.flow, Default::default())
                    .below_sort_notice(&ba, [&__sort_key].into_iter().chain(&__root_sort_key))
            }
            (None, _) => {
                ViewModel::leaf("text", Value::String("[tree: no item_template]".into()))
            }
        }
    }
}

/// Convert a flat depth-first `(node, depth, overrides)` list into flat
/// `TreeItem` wrappers. Each item carries its depth for indentation and a
/// `has_children` flag for the collapse chevron; `has_children` is true
/// when the next item has a greater depth. The per-row override map (from
/// tree builder rules: evaluation) is merged into the resulting tree_item's
/// props alongside `depth` / `has_children`, so chrome-affecting keys like
/// `show_bullet` and `show_chevron` reach the frontend's tree_item builder.
pub fn flat_tree_items(
    flat: Vec<(ViewModel, usize, std::collections::HashMap<String, Value>)>,
) -> Vec<ViewModel> {
    let len = flat.len();
    let depths: Vec<usize> = flat.iter().map(|(_, d, _)| *d).collect();
    flat.into_iter()
        .enumerate()
        .map(|(i, (node, depth, overrides))| {
            let has_children = i + 1 < len && depths[i + 1] > depth;
            let entity = node.entity();
            let vm = ViewModel::tree_item(node, depth, has_children);
            if !overrides.is_empty() {
                let mut p = vm.props.lock_mut();
                for (k, v) in overrides {
                    p.insert(k, v);
                }
            }
            vm.with_entity(entity)
        })
        .collect()
}
