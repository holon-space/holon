//! The app-layout render block the worker seeds, built from the app's one
//! phone breakpoint.

use holon_api::perspective::PHONE_WIDTH_BREAKPOINT_PX;

const AFTER_PHONE_BREAKPOINT: &str = r#",
  columns(#{gap: 4, sort_key: col("sequence"), item_template: if_col("content", "Main Panel", live_block(), spacer(0))}),
  if_space(1024.0,
    columns(#{gap: 4, sort_key: col("sequence"), item_template: if_col("content", "Left Sidebar", spacer(0), if_col("collapse_to", "drawer", drawer(col("id"), live_block()), live_block()))}),
    columns(#{gap: 4, sort_key: col("sequence"), item_template: if_col("collapse_to", "drawer", drawer(col("id"), live_block()), live_block())})))"#;

/// Render DSL of `block:holon-app-layout::render::0`.
pub(crate) fn app_layout_render_dsl() -> String {
    format!("if_space({PHONE_WIDTH_BREAKPOINT_PX:?}{AFTER_PHONE_BREAKPOINT}")
}

#[cfg(test)]
mod tests {
    /// The seeded text before the breakpoint came from the shared constant: a
    /// browser vault seeded either way holds the same layout block.
    #[test]
    fn app_layout_render_dsl_is_the_seeded_text() {
        let seeded = r#"if_space(600.0,
  columns(#{gap: 4, sort_key: col("sequence"), item_template: if_col("content", "Main Panel", live_block(), spacer(0))}),
  if_space(1024.0,
    columns(#{gap: 4, sort_key: col("sequence"), item_template: if_col("content", "Left Sidebar", spacer(0), if_col("collapse_to", "drawer", drawer(col("id"), live_block()), live_block()))}),
    columns(#{gap: 4, sort_key: col("sequence"), item_template: if_col("collapse_to", "drawer", drawer(col("id"), live_block()), live_block())})))"#;
        assert_eq!(super::app_layout_render_dsl(), seeded);
    }
}
