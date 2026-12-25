use holon_frontend::reactive::BuilderServices;

/// Line height of a block's text, as text and in the editor: the one that
/// gpui-component's `Input` applies.
pub const BLOCK_TEXT_LINE_HEIGHT: gpui::Rems = gpui::Rems(1.25);

/// The logical width (px) of the window `services` lays out for; `None` before
/// there is one.
pub fn window_width(services: &dyn BuilderServices) -> Option<f32> {
    services.viewport_snapshot().map(|v| v.width_px)
}

/// Configurable layout and typography settings for the GPUI renderer.
/// All builders read from this struct instead of using hardcoded constants.
#[derive(Clone, Debug, PartialEq)]
pub struct LayoutStyle {
    // Tree items
    pub tree_indent_px: f32,
    pub tree_chevron_size: f32,
    pub tree_bullet_size: f32,
    pub tree_item_min_height: f32,
    pub tree_chevron_font_size: f32,

    // Text
    pub text_default_size: f32,
    pub text_line_height: f32,
    /// Padding above and below a block's text, as text and in the editor.
    pub block_text_py: f32,

    // Section headings
    pub section_title_size: f32,
    pub section_title_weight: gpui::FontWeight,
    pub section_gap: f32,
    pub section_padding_bottom: f32,

    // Badge/tags
    pub badge_font_size: f32,
    pub badge_padding_x: f32,
    pub badge_padding_y: f32,

    // Layout
    pub sidebar_width: f32,
    pub content_padding_x: f32,
    pub content_padding_y: f32,
    pub sidebar_padding_x: f32,
    pub sidebar_padding_y: f32,

    // Icons (used by state_toggle, icon, checkbox)
    pub icon_size: f32,
    pub icon_box_padding: f32,

    // Card
    pub card_border_radius: f32,
    pub card_padding_x: f32,
    pub card_padding_y: f32,
    pub card_gap: f32,
    pub card_border_width: f32,
}

impl Default for LayoutStyle {
    fn default() -> Self {
        Self {
            tree_indent_px: 20.0,
            tree_chevron_size: 20.0,
            tree_bullet_size: 7.0,
            tree_item_min_height: 32.0,
            tree_chevron_font_size: 10.0,

            text_default_size: 15.0,
            text_line_height: 26.0,
            block_text_py: 8.0,

            section_title_size: 28.0,
            section_title_weight: gpui::FontWeight::BOLD,
            section_gap: 8.0,
            section_padding_bottom: 8.0,

            badge_font_size: 11.0,
            badge_padding_x: 8.0,
            badge_padding_y: 2.0,

            sidebar_width: 260.0,
            content_padding_x: 40.0,
            content_padding_y: 12.0,
            sidebar_padding_x: 12.0,
            sidebar_padding_y: 8.0,

            icon_size: 16.0,
            icon_box_padding: 4.0,

            card_border_radius: 10.0,
            card_padding_x: 14.0,
            card_padding_y: 10.0,
            card_gap: 4.0,
            card_border_width: 4.0,
        }
    }
}

impl LayoutStyle {
    /// Top margin that puts the middle of a `glyph_height` box on the middle
    /// of a block's first text line, in a top-aligned row of a window whose
    /// rem is `rem_size` px.
    pub fn first_line_offset(&self, glyph_height: f32, rem_size: f32) -> f32 {
        self.block_text_py + (BLOCK_TEXT_LINE_HEIGHT.0 * rem_size - glyph_height) / 2.0
    }

    /// The style for the window `services` lays out for.
    pub fn for_window(services: &dyn BuilderServices) -> Self {
        // No window yet: desktop-first, as `if_space`.
        window_width(services).map_or_else(Self::default, Self::for_width)
    }

    /// The style for a window `width_px` logical px wide: the desktop default
    /// at and above the phone breakpoint, a compact outline below it.
    pub fn for_width(width_px: f32) -> Self {
        let default = Self::default();
        if !holon_api::perspective::is_phone_width(width_px) {
            return default;
        }
        // Budget 80 px text start at phone width: panel
        // padding 12 clears the 12 px drawer toggle, the chevron tap box stays
        // 20.
        Self {
            content_padding_x: 12.0,
            tree_indent_px: 12.0,
            block_text_py: 4.0,
            ..default
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::LayoutStyle;

    proptest! {
        #[test]
        fn for_width_is_default_on_desktop_and_compact_on_phone(
            width in prop_oneof![
                Just(599.0f32), Just(599.99), Just(600.0),
                f32::MIN_POSITIVE..600.0, 600.0f32..1.0e7,
            ]
        ) {
            let style = LayoutStyle::for_width(width);
            let default = LayoutStyle::default();
            if width >= holon_api::perspective::PHONE_WIDTH_BREAKPOINT_PX {
                prop_assert_eq!(&style, &default);
            } else {
                prop_assert!(style.content_padding_x < default.content_padding_x);
                prop_assert!(style.tree_indent_px < default.tree_indent_px);
                prop_assert!(style.block_text_py < default.block_text_py);
                prop_assert_eq!(style.tree_chevron_size, default.tree_chevron_size);
            }
            prop_assert!(style.tree_indent_px > 0.0);
            prop_assert!(style.tree_chevron_size > 0.0);
        }
    }

    fn first_line_offset_puts_the_glyph_middle_on_the_line_middle(
        width: f32,
        glyph_height: f32,
        rem_size: f32,
    ) -> Result<(), TestCaseError> {
        let style = LayoutStyle::for_width(width);
        let line = super::BLOCK_TEXT_LINE_HEIGHT.0 * rem_size;
        let glyph_middle = style.first_line_offset(glyph_height, rem_size) + glyph_height / 2.0;
        let line_middle = style.block_text_py + line / 2.0;
        prop_assert!(
            (glyph_middle - line_middle).abs() < 1e-3,
            "glyph middle {glyph_middle} != line middle {line_middle}"
        );
        Ok(())
    }

    #[test]
    fn first_line_offset_on_the_desktop_is_12_for_the_bullet_and_10_for_the_circle() {
        let style = LayoutStyle::default();
        assert_eq!(style.first_line_offset(12.0, 16.0), 12.0);
        assert_eq!(style.first_line_offset(style.icon_size, 16.0), 10.0);
        for (glyph, rem) in [(12.0, 16.0), (16.0, 16.0)] {
            first_line_offset_puts_the_glyph_middle_on_the_line_middle(1200.0, glyph, rem).unwrap();
        }
    }

    proptest! {
        #[test]
        fn first_line_offset_follows_the_rem_size_and_the_glyph(
            width in prop_oneof![Just(360.0f32), Just(1200.0f32), 1.0f32..3000.0],
            glyph_height in 1.0f32..40.0,
            rem_size in 8.0f32..32.0,
        ) {
            first_line_offset_puts_the_glyph_middle_on_the_line_middle(
                width, glyph_height, rem_size,
            )?;
        }
    }

    #[test]
    #[should_panic(expected = "finite and positive")]
    fn for_width_refuses_a_non_positive_width() {
        LayoutStyle::for_width(0.0);
    }
}
