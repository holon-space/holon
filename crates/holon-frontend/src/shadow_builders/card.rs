use super::prelude::*;

holon_macros::widget_builder! {
    raw fn card(ba: BA<'_>) -> ViewModel {
        let accent = match ba
            .args
            .get_string("accent")
            .map(|s| s.to_string())
            .or_else(|| ba.args.get_positional_string(0))
        {
            Some(raw) if !raw.is_empty() => match theme_token_prop("card", "accent", &raw) {
                Ok(token) => token,
                Err(msg) => return ViewModel::error("card", msg),
            },
            _ => String::new(),
        };

        let children: Vec<ViewModel> = if ba.args.positional_exprs.is_empty() {
            vec![]
        } else {
            ba.args.positional_exprs.iter()
                .map(|expr| (ba.interpret)(expr, ba.ctx))
                .collect()
        };

        let mut __props = std::collections::HashMap::new();
        __props.insert("accent".to_string(), Value::String(accent));
        // A card stands for its row, so it carries the operations the row is
        // offered: a board drags a persisted card only with those.
        ViewModel {
            children: children.into_iter().map(Arc::new).collect(),
            operations: ba.ctx.operations.to_vec(),
            ..ViewModel::from_widget("card", __props)
        }
    }
}
