use super::prelude::*;

holon_macros::widget_builder! {
    fn icon(
        #[default = "circle"] name: String,
        #[default = 16.0] size: f32,
        #[default = ""] color: String,
        #[default = false] first_line: bool,
        #[default = 1.0] opacity: f32,
    ) {
        // The props below are exactly what the macro's `resolve_props_from_args`
        // produces for these typed params, so this full build and a
        // props-only fast-path recompute write the same map. The colour is the
        // one prop that differs: it is validated here instead of being carried
        // through verbatim.
        let color = if color.is_empty() {
            String::new()
        } else {
            match theme_token_prop("icon", "color", &color) {
                Ok(token) => token,
                Err(msg) => return ViewModel::error("icon", msg),
            }
        };
        let mut __props = std::collections::HashMap::new();
        __props.insert("name".to_string(), Value::String(name));
        __props.insert("size".to_string(), Value::Float(size as f64));
        __props.insert("color".to_string(), Value::String(color));
        __props.insert("first_line".to_string(), Value::Boolean(first_line));
        __props.insert("opacity".to_string(), Value::Float(opacity as f64));
        // The row lets a renderer name the bullet after its block
        // (`block_bullet_id_for`).
        ViewModel {
            data: ba.ctx.data_mutable(),
            ..ViewModel::from_widget("icon", __props)
        }
    }
}
