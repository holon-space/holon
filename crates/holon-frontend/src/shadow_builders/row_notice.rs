use super::prelude::*;

// Words about the row's block that no column carries, as a badge that is
// nothing at all while there are none. They stay out of the props: an update
// copies the props of a fresh node, which can hold older words.
holon_macros::widget_builder! {
    raw fn row_notice(ba: BA<'_>) -> ViewModel {
        let Some(id) = holon_api::row_id_of(ba.ctx.row()).entity() else {
            return ViewModel::empty();
        };
        let props = std::collections::HashMap::from([(
            "block_id".to_string(),
            Value::String(id.to_string()),
        )]);
        ViewModel {
            notice: Some(ba.services.row_notices().listen(id.as_str())),
            ..ViewModel::from_widget("badge", props)
        }
    }
}
