use super::prelude::*;
use crate::render_interpreter::TreeInputs;
use crate::render_interpreter::shared_tree_build;
use crate::shadow_builders::tree::flat_tree_items;

holon_macros::widget_builder! {
    raw fn outline(ba: BA<'_>) -> ViewModel {
        // These two become typed `Expr` params when `outline` migrates off
        // `raw fn`; the helpers they feed no longer read the arg bag.
        let __template = ba.args.get_template("item_template")
            .or(ba.args.get_template("item"));
        let __parent_id = ba.args.get_template("parent_id");

        let __sort_key = match holon_api::render_eval::SortKey::from_args(ba.args) {
            Ok(sort_key) => sort_key.unwrap_or_else(holon_api::render_eval::SortKey::store_order),
            Err(msg) => return ViewModel::error("outline", msg),
        };
        let __layout = match CollectionVariant::parse("outline", "outline", &ba.args.named) {
            Ok(layout) => layout,
            Err(msg) => return ViewModel::error("outline", msg),
        };
        let __rules = match crate::row_pipeline::parse_rules_arg(ba.args.named.get("rules")) {
            Ok(rules) => rules,
            Err(msg) => return ViewModel::error("outline", msg),
        };
        let __root_sort_key = match crate::row_pipeline::extract_root_sort_key(&__rules) {
            Ok(root_sort_key) => root_sort_key,
            Err(msg) => return ViewModel::error("outline", msg),
        };

        let __parent_space = ba.ctx.available_space();
        match (__template, ba.ctx.data_source.clone()) {
            (Some(tmpl), Some(ds)) => {
                let virtual_child = match virtual_child_slot_from_arg(&ba) {
                    Ok(slot) => slot,
                    Err(msg) => return ViewModel::error("outline", msg),
                };
                let __context_root = crate::render_interpreter::collection_context_root_id(&ba);
                ViewModel::streaming_collection("outline", tmpl.clone(), ds, __layout.gap, __layout.flow, Some(__sort_key), __parent_space, None, virtual_child, __rules, __context_root, Default::default())
            }
            (Some(tmpl), None) => {
                let mut flat: Vec<(ViewModel, usize, std::collections::HashMap<String, Value>)> =
                    shared_tree_build(&ba, &TreeInputs::new(tmpl, __parent_id, &__sort_key, __root_sort_key.as_ref(), &__rules));
                if flat.is_empty() {
                    return ViewModel::error("outline", "no item_template");
                }
                let vc = match interpret_virtual_child(&ba, tmpl) {
                    Ok(vc) => vc,
                    Err(msg) => return ViewModel::error("outline", msg),
                };
                if let Some(vc) = vc {
                    flat.push((vc, 0, std::collections::HashMap::new()));
                }
                let items = weave_advice_into_items(&ba, flat_tree_items(flat));
                ViewModel::static_collection("outline", items, __layout.gap, __layout.flow, Default::default())
                    .below_sort_notice(&ba, [&__sort_key].into_iter().chain(&__root_sort_key))
            }
            (None, _) => ViewModel::error("outline", "no item_template"),
        }
    }
}
