//! The one place a theme token becomes a pixel in this frontend.
//!
//! `theme_token_color` is exhaustive over [`ThemeToken`], so a token added to
//! the vocabulary fails to compile here rather than reaching a catch-all. Each
//! token maps to the `gpui_component` slot `apply_holon_theme`
//! (`frontends/gpui/src/lib.rs`) fills from holon's own theme, which is what
//! makes a layout colour follow the active theme in both modes.
//!
//! `theme_token_from_prop` is the paint-side entry: it takes a name that has
//! already been through [`holon_frontend::theme_arg`] and reports one that has
//! not, because a paint pass has no error widget to render.

use holon_api::theme_token::ThemeToken;
use holon_frontend::theme::BODY_TEXT_CONTRAST_FLOOR;
use holon_frontend::theme::contrast_ratio;

use super::prelude::*;
use crate::geometry::hsla_to_rgba8;

/// The active holon theme's `primaryMuted`. `gpui_component`'s theme has no
/// slot for it, so `apply_holon_theme` (`frontends/gpui/src/lib.rs`) sets it
/// here.
pub struct PrimaryMuted(pub Hsla);
impl gpui::Global for PrimaryMuted {}

/// Resolve `token` against the ACTIVE theme.
pub(crate) fn theme_token_color(ctx: &GpuiRenderContext, token: ThemeToken) -> Hsla {
    ctx.with_gpui(|_window, cx| token_color(cx, token))
}

/// [`theme_token_color`] for a paint callback, which holds only the app.
pub(crate) fn token_color(cx: &gpui::App, token: ThemeToken) -> Hsla {
    use gpui_component::theme::ActiveTheme;
    let t = &cx.theme().colors;
    match token {
        ThemeToken::Accent => t.accent,
        // `error` on purpose, not `danger`: a layout says what it MEANS,
        // and the theme decides which slot carries it.
        ThemeToken::Error => t.danger,
        ThemeToken::Foreground => t.foreground,
        ThemeToken::Info => t.info,
        ThemeToken::Muted | ThemeToken::Secondary => t.muted_foreground,
        ThemeToken::Primary => t.primary,
        ThemeToken::PrimaryMuted => match cx.try_global::<PrimaryMuted>() {
            Some(muted) => muted.0,
            // No holon theme applied (a render fixture): that theme has no
            // primaryMuted key, so the rule for theme files applies.
            None => crate::rgba8_to_hsla(holon_frontend::theme::derive_primary_muted(
                crate::geometry::hsla_to_rgba8(t.primary),
            )),
        },
        ThemeToken::Success => t.success,
        ThemeToken::Warning => t.warning,
    }
}

/// The token a colour prop names, disclosing one that reached paint
/// unvalidated.
///
/// A paint pass has no error widget, so the disclosure here is the log and the
/// body foreground. The conditions that cause it: a colour the layout doc
/// declared and the parse gate would have refused, or a row value the theme has
/// no slot for, as [`holon_frontend::theme_arg`] reports it.
pub(crate) fn theme_token_from_prop(name: &str) -> ThemeToken {
    match holon_frontend::theme_arg::resolve_colour_arg(name) {
        Ok(token) => token,
        Err(e) => {
            tracing::error!("{e}; painting the body foreground instead");
            ThemeToken::Foreground
        }
    }
}

/// The colour a `color` prop names, or `None` when the prop is absent.
///
/// An EMPTY value means "unset", not a colour: `icon` defaults its colour
/// parameter to `""` and a `card` without an accent is legal.
pub(crate) fn optional_colour_prop(ctx: &GpuiRenderContext, name: Option<&str>) -> Option<Hsla> {
    let name = name?;
    if name.is_empty() {
        return None;
    }
    Some(theme_token_color(ctx, theme_token_from_prop(name)))
}

/// Strongest share of an accent in a tinted ground, in percent.
const MAX_TINT_PERCENT: u32 = 15;

/// `base` made opaque, with the strongest tint of `accent` on which each of
/// `texts` still clears [`BODY_TEXT_CONTRAST_FLOOR`]. No tint when a text
/// misses the floor on `base` itself.
pub(crate) fn readable_tint(base: Hsla, accent: Hsla, texts: [Hsla; 2]) -> Hsla {
    let base = base.alpha(1.0);
    (1..=MAX_TINT_PERCENT)
        .rev()
        .map(|percent| base.blend(accent.opacity(percent as f32 / 100.0)))
        // The screen holds 8 bits per channel, and a translucent text is
        // blended over those.
        .map(|ground| crate::rgba8_to_hsla(hsla_to_rgba8(ground)))
        .find(|ground| {
            texts.iter().all(|text| {
                let [text, ground] = [ground.blend(*text), *ground].map(hsla_to_rgba8);
                contrast_ratio(text, ground) >= BODY_TEXT_CONTRAST_FLOOR
            })
        })
        .unwrap_or(base)
}

/// Text that clears the body-text floor on `fill`, whatever theme colour that
/// is.
pub(crate) fn text_on(fill: Hsla) -> Hsla {
    crate::rgba8_to_hsla(holon_frontend::theme::muted_on_selection(hsla_to_rgba8(
        fill,
    )))
}

/// The packed `0xRRGGBBAA` form the tint blender of `card` operates on.
///
/// One packing helper rather than the three copies that each kept their own
/// rounding and their own hardcoded default.
pub(crate) fn packed(colour: Hsla) -> u32 {
    u32::from_be_bytes(crate::geometry::hsla_to_rgba8(colour))
}
