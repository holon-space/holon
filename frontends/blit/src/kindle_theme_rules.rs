//! The e-ink theme rules over the parsed Kindle theme. The panel shows 16
//! grey levels; any other grey, and any alpha, shows as dither dots, and its
//! colour layer is too coarse for anything but small accents.
//!
//! The rule check on the shipped theme is one example, not a PBT: the theme
//! is fixed data with no input space. The plantings below are a PBT over
//! every field and every kind of break, so the check is shown to catch each.

use holon_frontend::theme::Rgba8;
use holon_frontend::theme::ThemeColors;
use holon_frontend::theme::ThemeDef;
use holon_frontend::theme::ThemeRegistry;
use proptest::prelude::*;

const KINDLE_THEME: &str = "kindleLight";

/// Fields that may carry colour; every other field is a panel grey.
const ACCENTS: [&str; 6] = [
    "primary",
    "primaryDark",
    "primaryLight",
    "success",
    "error",
    "warning",
];

fn fields(c: &ThemeColors) -> [(&'static str, Rgba8); 15] {
    let ThemeColors {
        primary,
        primary_dark,
        primary_light,
        primary_muted,
        text_primary,
        text_secondary,
        text_tertiary,
        background,
        background_secondary,
        sidebar_background,
        border,
        border_focus,
        success,
        error,
        warning,
    } = *c;
    [
        ("primary", primary),
        ("primaryDark", primary_dark),
        ("primaryLight", primary_light),
        ("primaryMuted", primary_muted),
        ("textPrimary", text_primary),
        ("textSecondary", text_secondary),
        ("textTertiary", text_tertiary),
        ("background", background),
        ("backgroundSecondary", background_secondary),
        ("sidebarBackground", sidebar_background),
        ("border", border),
        ("borderFocus", border_focus),
        ("success", success),
        ("error", error),
        ("warning", warning),
    ]
}

fn field_mut<'a>(c: &'a mut ThemeColors, name: &str) -> &'a mut Rgba8 {
    match name {
        "primary" => &mut c.primary,
        "primaryDark" => &mut c.primary_dark,
        "primaryLight" => &mut c.primary_light,
        "primaryMuted" => &mut c.primary_muted,
        "textPrimary" => &mut c.text_primary,
        "textSecondary" => &mut c.text_secondary,
        "textTertiary" => &mut c.text_tertiary,
        "background" => &mut c.background,
        "backgroundSecondary" => &mut c.background_secondary,
        "sidebarBackground" => &mut c.sidebar_background,
        "border" => &mut c.border,
        "borderFocus" => &mut c.border_focus,
        "success" => &mut c.success,
        "error" => &mut c.error,
        "warning" => &mut c.warning,
        other => panic!("no theme colour field {other}"),
    }
}

/// Each broken rule as (field, reason); empty when the theme fits the panel.
fn eink_violations(theme: &ThemeDef) -> Vec<(&'static str, String)> {
    let mut found = Vec::new();
    if theme.is_dark {
        found.push(("isDark", "an e-ink theme is light only".to_string()));
    }
    for (name, [r, g, b, a]) in fields(&theme.colors) {
        if a != 0xFF {
            found.push((
                name,
                format!("alpha {a:#04x}: the panel dithers translucency"),
            ));
        }
        let grey = r == g && g == b;
        if grey && r % 0x11 != 0 {
            found.push((
                name,
                format!("grey {r:#04x} is between the panel's 16 levels"),
            ));
        }
        if !grey && !ACCENTS.contains(&name) {
            found.push((
                name,
                format!("colour #{r:02x}{g:02x}{b:02x} outside the accents {ACCENTS:?}"),
            ));
        }
    }
    found
}

fn kindle_theme() -> ThemeDef {
    let registry = ThemeRegistry::load(None);
    registry
        .get(KINDLE_THEME)
        .unwrap_or_else(|| {
            panic!(
                "the builtin registry has no {KINDLE_THEME} theme (assets/themes/kindle.yaml in \
                 BUILTIN_THEME_FILES); themes: {:?}",
                registry.available()
            )
        })
        .clone()
}

#[test]
fn the_kindle_theme_fits_the_e_ink_panel() {
    let theme = kindle_theme();
    let found = eink_violations(&theme);
    assert!(
        found.is_empty(),
        "{KINDLE_THEME} breaks the e-ink rules: {found:#?}"
    );
}

/// A way to break the rules in one field.
#[derive(Clone, Debug)]
enum Break {
    OffLevelGrey(u8),
    Alpha(u8),
    Colour([u8; 3]),
}

fn off_level_grey() -> impl Strategy<Value = u8> {
    (0u8..=14, 1u8..=16).prop_map(|(level, off)| level * 0x11 + off)
}

/// A colour that is no grey: blue is moved off red when all three match.
fn colour() -> impl Strategy<Value = [u8; 3]> {
    any::<[u8; 3]>().prop_map(|[r, g, b]| {
        if r == g && g == b {
            [r, g, b.wrapping_add(1)]
        } else {
            [r, g, b]
        }
    })
}

fn planting() -> impl Strategy<Value = (&'static str, Break)> {
    let names: Vec<&'static str> = fields(&ThemeColors::default_dark())
        .iter()
        .map(|(name, _)| *name)
        .collect();
    (
        prop::sample::select(names),
        prop_oneof![
            off_level_grey().prop_map(Break::OffLevelGrey),
            (0u8..=0xFE).prop_map(Break::Alpha),
            colour().prop_map(Break::Colour),
        ],
    )
}

proptest! {
    #![proptest_config(ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// A planted off-level grey, alpha, or colour outside the accents in any
    /// field of the Kindle theme is found and named.
    #[test]
    fn a_planted_break_is_named((field, planted) in planting()) {
        let mut theme = kindle_theme();
        let slot = field_mut(&mut theme.colors, field);
        let expect_found = match planted {
            Break::OffLevelGrey(v) => {
                *slot = [v, v, v, 0xFF];
                true
            }
            Break::Alpha(a) => {
                slot[3] = a;
                true
            }
            Break::Colour([r, g, b]) => {
                *slot = [r, g, b, 0xFF];
                !ACCENTS.contains(&field)
            }
        };
        let found = eink_violations(&theme);
        let named = found.iter().any(|(name, _)| *name == field);
        prop_assert_eq!(named, expect_found, "planted {:?} in {}: {:?}", planted, field, found);
    }
}

/// The light-only rule; an example because the flag has one other value.
#[test]
fn a_dark_kindle_theme_is_refused() {
    let mut theme = kindle_theme();
    theme.is_dark = true;
    let found = eink_violations(&theme);
    assert!(found.iter().any(|(name, _)| *name == "isDark"), "{found:?}");
}
