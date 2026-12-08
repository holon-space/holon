use std::collections::HashMap;
use std::path::Path;

pub type Rgba8 = [u8; 4];

#[derive(Clone, Debug)]
pub struct ThemeColors {
    pub primary: Rgba8,
    pub primary_dark: Rgba8,
    pub primary_light: Rgba8,
    /// The accent at low emphasis, for decoration that is not text.
    pub primary_muted: Rgba8,
    pub text_primary: Rgba8,
    pub text_secondary: Rgba8,
    pub text_tertiary: Rgba8,
    pub background: Rgba8,
    pub background_secondary: Rgba8,
    pub sidebar_background: Rgba8,
    pub border: Rgba8,
    pub border_focus: Rgba8,
    pub success: Rgba8,
    pub error: Rgba8,
    pub warning: Rgba8,
}

/// `primaryMuted` of a theme that does not set it: primary's RGB at alpha
/// 0x33 (20 %).
pub fn derive_primary_muted(primary: Rgba8) -> Rgba8 {
    [primary[0], primary[1], primary[2], 0x33]
}

/// Fill of the collapsed-parent disclosure halo in the tree/sidebar.
///
/// A non-text state indicator: it must clear a 3:1 contrast ratio against the
/// surface it sits on ([`ThemeColors::sidebar_background`]) in EVERY theme, or
/// it silently stops communicating "this row hides something" (dogfood F1,
/// 2026-07-30: the previous fill measured 1.05:1 and was invisible).
/// The GPUI builder reaches this same colour as `theme.muted_foreground`, which
/// `apply_holon_theme` maps from `text_secondary`.
pub fn collapsed_halo_fill(c: &ThemeColors) -> Rgba8 {
    c.text_secondary
}

/// The disclosure glyph knocked out of the halo. Sits ON the fill, so it must
/// clear the same floor against [`collapsed_halo_fill`], not against the page.
pub fn collapsed_halo_glyph(c: &ThemeColors) -> Rgba8 {
    c.background
}

/// Contrast floor for body text on a fill — WCAG 2.x AA.
pub const BODY_TEXT_CONTRAST_FLOOR: f32 = 4.5;

/// Secondary text painted ON a selection fill: the block-id subtitle under a
/// selected search hit, which is the only thing telling two hits with the same
/// label apart.
///
/// It is body text, so it must clear [`BODY_TEXT_CONTRAST_FLOOR`] against the
/// fill — but a selection fill is mid-luminance in most themes and leaves
/// little room, so the token starts at whichever pole (black or white) has more
/// contrast there and is mixed back toward the fill only as far as the floor
/// allows, keeping it visibly secondary to the row title.
pub fn muted_on_selection(fill: Rgba8) -> Rgba8 {
    let pole = contrast_pole(fill);

    let mut muted = pole;
    for step in 1..=10 {
        let candidate = mix(pole, fill, step as f32 * 0.05);
        if contrast_ratio(candidate, fill) < BODY_TEXT_CONTRAST_FLOOR + 0.15 {
            break;
        }
        muted = candidate;
    }
    muted
}

/// Status bar glyph colour: `Dark` glyphs for a light bar, `Light` glyphs
/// for a dark bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusBarIcons {
    Dark,
    Light,
}

/// The status bar glyphs that contrast with `background`, the colour behind
/// them.
pub fn status_bar_icons(background: Rgba8) -> StatusBarIcons {
    if contrast_pole(background) == BLACK {
        StatusBarIcons::Dark
    } else {
        StatusBarIcons::Light
    }
}

const WHITE: Rgba8 = [255, 255, 255, 255];
const BLACK: Rgba8 = [0, 0, 0, 255];

/// Black or white, whichever contrasts more with `fill`; a tie picks white.
fn contrast_pole(fill: Rgba8) -> Rgba8 {
    if contrast_ratio(WHITE, fill) >= contrast_ratio(BLACK, fill) {
        WHITE
    } else {
        BLACK
    }
}

fn mix(a: Rgba8, b: Rgba8, t: f32) -> Rgba8 {
    let ch = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round() as u8;
    [ch(a[0], b[0]), ch(a[1], b[1]), ch(a[2], b[2]), a[3]]
}

/// WCAG 2.x relative-luminance contrast ratio between two colours,
/// `1.0..=21.0`.
///
/// Alpha is ignored: every colour here is composited over an opaque surface
/// before it reaches a pixel, and the ratio is judged on that result.
pub fn contrast_ratio(a: Rgba8, b: Rgba8) -> f32 {
    fn channel(c: u8) -> f32 {
        let c = c as f32 / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }
    fn luminance(c: Rgba8) -> f32 {
        0.2126 * channel(c[0]) + 0.7152 * channel(c[1]) + 0.0722 * channel(c[2])
    }
    let (la, lb) = (luminance(a), luminance(b));
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

#[derive(Clone, Debug)]
pub struct ThemeDef {
    pub name: String,
    pub is_dark: bool,
    pub colors: ThemeColors,
}

const BUILTIN_THEME_FILES: [&str; 12] = [
    include_str!("../../../assets/themes/holon.yaml"),
    include_str!("../../../assets/themes/catppuccin.yaml"),
    include_str!("../../../assets/themes/dracula.yaml"),
    include_str!("../../../assets/themes/github.yaml"),
    include_str!("../../../assets/themes/gruvbox.yaml"),
    include_str!("../../../assets/themes/monokai.yaml"),
    include_str!("../../../assets/themes/nord.yaml"),
    include_str!("../../../assets/themes/onedark.yaml"),
    include_str!("../../../assets/themes/solarized.yaml"),
    include_str!("../../../assets/themes/tomorrow.yaml"),
    include_str!("../../../assets/themes/default.yaml"),
    include_str!("../../../assets/themes/kindle.yaml"),
];

#[derive(Clone)]
pub struct ThemeRegistry {
    themes: HashMap<String, ThemeDef>,
}

impl ThemeRegistry {
    pub fn load(user_themes_dir: Option<&Path>) -> Self {
        let mut themes = HashMap::new();

        for yaml in BUILTIN_THEME_FILES {
            parse_theme_yaml(yaml, &mut themes).expect("builtin theme asset must be valid");
        }

        if let Some(dir) = user_themes_dir {
            if dir.is_dir() {
                if let Ok(entries) = std::fs::read_dir(dir) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.extension().is_some_and(|e| e == "yaml" || e == "yml") {
                            if let Ok(content) = std::fs::read_to_string(&path) {
                                if let Err(e) = parse_theme_yaml(&content, &mut themes) {
                                    tracing::error!(
                                        "Skipping user theme file {}: {e}",
                                        path.display()
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        Self { themes }
    }

    pub fn get(&self, name: &str) -> Option<&ThemeDef> {
        self.themes.get(name)
    }

    pub fn available(&self) -> Vec<(&str, bool)> {
        let mut result: Vec<_> = self
            .themes
            .iter()
            .map(|(k, v)| (k.as_str(), v.is_dark))
            .collect();
        result.sort_by_key(|(name, _)| *name);
        result
    }
}

#[derive(serde::Deserialize)]
struct ThemeFile {
    themes: HashMap<String, ThemeEntry>,
}

#[derive(serde::Deserialize)]
struct ThemeEntry {
    name: String,
    #[serde(rename = "isDark")]
    is_dark: bool,
    colors: ColorEntries,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ColorEntries {
    primary: String,
    primary_dark: String,
    primary_light: String,
    primary_muted: Option<String>,
    text_primary: String,
    text_secondary: String,
    text_tertiary: String,
    background: String,
    background_secondary: String,
    sidebar_background: String,
    border: String,
    border_focus: String,
    success: String,
    error: String,
    warning: String,
}

fn parse_theme_yaml(yaml: &str, out: &mut HashMap<String, ThemeDef>) -> Result<(), String> {
    let file: ThemeFile =
        serde_yaml::from_str(yaml).map_err(|e| format!("failed to parse theme YAML: {e}"))?;

    for (key, entry) in file.themes {
        let hex = |name: &str, value: &str| -> Result<Rgba8, String> {
            parse_hex(value)
                .map_err(|e| format!("theme '{key}': invalid color {name}: '{value}': {e}"))
        };
        let c = &entry.colors;
        let colors = ThemeColors {
            primary: hex("primary", &c.primary)?,
            primary_dark: hex("primaryDark", &c.primary_dark)?,
            primary_light: hex("primaryLight", &c.primary_light)?,
            primary_muted: match &c.primary_muted {
                Some(value) => hex("primaryMuted", value)?,
                None => derive_primary_muted(hex("primary", &c.primary)?),
            },
            text_primary: hex("textPrimary", &c.text_primary)?,
            text_secondary: hex("textSecondary", &c.text_secondary)?,
            text_tertiary: hex("textTertiary", &c.text_tertiary)?,
            background: hex("background", &c.background)?,
            background_secondary: hex("backgroundSecondary", &c.background_secondary)?,
            sidebar_background: hex("sidebarBackground", &c.sidebar_background)?,
            border: hex("border", &c.border)?,
            border_focus: hex("borderFocus", &c.border_focus)?,
            success: hex("success", &c.success)?,
            error: hex("error", &c.error)?,
            warning: hex("warning", &c.warning)?,
        };

        out.insert(
            key,
            ThemeDef {
                name: entry.name,
                is_dark: entry.is_dark,
                colors,
            },
        );
    }
    Ok(())
}

/// Parse a `#RGB` / `#RGBA` / `#RRGGBB` / `#RRGGBBAA` hex color.
fn parse_hex(s: &str) -> Result<Rgba8, String> {
    let s = s.trim_start_matches('#');
    if !s.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("non-hex character".into());
    }
    let nibble = |i: usize| u8::from_str_radix(&s[i..i + 1], 16).expect("validated hex digit");
    let byte = |i: usize| u8::from_str_radix(&s[i..i + 2], 16).expect("validated hex digits");
    match s.len() {
        3 => Ok([nibble(0) * 17, nibble(1) * 17, nibble(2) * 17, 255]),
        4 => Ok([
            nibble(0) * 17,
            nibble(1) * 17,
            nibble(2) * 17,
            nibble(3) * 17,
        ]),
        6 => Ok([byte(0), byte(2), byte(4), 255]),
        8 => Ok([byte(0), byte(2), byte(4), byte(6)]),
        n => Err(format!("expected 3, 4, 6 or 8 hex digits, got {n}")),
    }
}

impl ThemeColors {
    #[cfg(feature = "blinc")]
    fn to_f32(c: Rgba8) -> [f32; 4] {
        [
            c[0] as f32 / 255.0,
            c[1] as f32 / 255.0,
            c[2] as f32 / 255.0,
            c[3] as f32 / 255.0,
        ]
    }

    #[cfg(feature = "blinc")]
    fn lighten(c: Rgba8, amount: f32) -> Rgba8 {
        [
            (c[0] as f32 + (255.0 - c[0] as f32) * amount) as u8,
            (c[1] as f32 + (255.0 - c[1] as f32) * amount) as u8,
            (c[2] as f32 + (255.0 - c[2] as f32) * amount) as u8,
            c[3],
        ]
    }

    #[cfg(feature = "blinc")]
    fn darken(c: Rgba8, amount: f32) -> Rgba8 {
        [
            (c[0] as f32 * (1.0 - amount)) as u8,
            (c[1] as f32 * (1.0 - amount)) as u8,
            (c[2] as f32 * (1.0 - amount)) as u8,
            c[3],
        ]
    }

    #[cfg(feature = "blinc")]
    fn tint_bg(color: Rgba8, bg: Rgba8) -> Rgba8 {
        let alpha = 0.10;
        [
            (bg[0] as f32 * (1.0 - alpha) + color[0] as f32 * alpha) as u8,
            (bg[1] as f32 * (1.0 - alpha) + color[1] as f32 * alpha) as u8,
            (bg[2] as f32 * (1.0 - alpha) + color[2] as f32 * alpha) as u8,
            255,
        ]
    }
}

#[cfg(feature = "blinc")]
impl ThemeColors {
    pub fn to_blinc_color(rgba: Rgba8) -> blinc_core::Color {
        let f = Self::to_f32(rgba);
        blinc_core::Color::rgba(f[0], f[1], f[2], f[3])
    }

    pub fn to_blinc_color_tokens(&self) -> blinc_theme::ColorTokens {
        let bg = self.background;
        blinc_theme::ColorTokens {
            primary: Self::to_blinc_color(self.primary),
            primary_hover: Self::to_blinc_color(Self::darken(self.primary, 0.1)),
            primary_active: Self::to_blinc_color(Self::darken(self.primary, 0.2)),
            secondary: Self::to_blinc_color(self.primary_dark),
            secondary_hover: Self::to_blinc_color(Self::darken(self.primary_dark, 0.1)),
            secondary_active: Self::to_blinc_color(Self::darken(self.primary_dark, 0.2)),
            success: Self::to_blinc_color(self.success),
            success_bg: Self::to_blinc_color(Self::tint_bg(self.success, bg)),
            warning: Self::to_blinc_color(self.warning),
            warning_bg: Self::to_blinc_color(Self::tint_bg(self.warning, bg)),
            error: Self::to_blinc_color(self.error),
            error_bg: Self::to_blinc_color(Self::tint_bg(self.error, bg)),
            info: Self::to_blinc_color(self.primary_light),
            info_bg: Self::to_blinc_color(Self::tint_bg(self.primary_light, bg)),
            background: Self::to_blinc_color(self.background),
            surface: Self::to_blinc_color(self.sidebar_background),
            surface_elevated: Self::to_blinc_color(Self::lighten(self.background_secondary, 0.05)),
            surface_overlay: Self::to_blinc_color(Self::darken(self.background_secondary, 0.05)),
            text_primary: Self::to_blinc_color(self.text_primary),
            text_secondary: Self::to_blinc_color(self.text_secondary),
            text_tertiary: Self::to_blinc_color(self.text_tertiary),
            text_inverse: Self::to_blinc_color(self.background),
            text_link: Self::to_blinc_color(self.primary),
            border: Self::to_blinc_color(self.border),
            border_secondary: Self::to_blinc_color(Self::lighten(self.border, 0.15)),
            border_hover: Self::to_blinc_color(Self::darken(self.border, 0.1)),
            border_focus: Self::to_blinc_color(self.border_focus),
            border_error: Self::to_blinc_color(self.error),
            input_bg: Self::to_blinc_color(self.background_secondary),
            input_bg_hover: Self::to_blinc_color(Self::lighten(self.background_secondary, 0.05)),
            input_bg_focus: Self::to_blinc_color(self.background),
            input_bg_disabled: Self::to_blinc_color(Self::darken(self.background_secondary, 0.1)),
            selection: Self::to_blinc_color(Self::lighten(self.primary, 0.6)),
            selection_text: Self::to_blinc_color(self.text_primary),
            accent: Self::to_blinc_color(self.primary),
            accent_subtle: Self::to_blinc_color(Self::tint_bg(self.primary, bg)),
            tooltip_bg: Self::to_blinc_color(self.text_primary),
            tooltip_text: Self::to_blinc_color(self.background),
        }
    }
}

impl ThemeColors {
    pub fn default_dark() -> Self {
        ThemeRegistry::load(None)
            .get("holonDark")
            .expect("holonDark builtin missing")
            .colors
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_hex_rgb() {
        assert_eq!(parse_hex("#FF0000"), Ok([255, 0, 0, 255]));
        assert_eq!(parse_hex("#00FF00"), Ok([0, 255, 0, 255]));
    }

    #[test]
    fn test_parse_hex_rgba() {
        assert_eq!(parse_hex("#FF0000E6"), Ok([255, 0, 0, 230]));
    }

    #[test]
    fn test_parse_hex_shorthand() {
        assert_eq!(parse_hex("#abc"), Ok([0xAA, 0xBB, 0xCC, 255]));
        assert_eq!(parse_hex("#abcd"), Ok([0xAA, 0xBB, 0xCC, 0xDD]));
    }

    #[test]
    fn test_parse_hex_invalid_is_err() {
        assert!(parse_hex("#zzzzzz").is_err()); // non-hex
        assert!(parse_hex("#abcde").is_err()); // bad length
        assert!(parse_hex("#ééé").is_err()); // multibyte, no panic
    }

    #[test]
    fn test_load_builtin_themes() {
        let registry = ThemeRegistry::load(None);
        assert!(registry.get("holonDark").is_some());
        assert!(registry.get("holonLight").is_some());
        assert!(registry.get("nordDark").is_some());
        let available = registry.available();
        assert!(available.len() >= 10);
    }

    /// Registry KEYS shipped in `assets/themes/*.yaml` — more than the
    /// files, because a file may declare a light and a dark variant.
    const BUILTIN_THEME_KEYS: usize = 19;

    #[test]
    fn selection_subtitle_clears_the_body_text_floor_in_every_theme() {
        let registry = ThemeRegistry::load(None);
        let mut checked = 0;

        for (name, _) in registry.available() {
            let fill = registry
                .get(name)
                .unwrap_or_else(|| panic!("theme {name} listed but not loadable"))
                .colors
                .primary;
            let ratio = contrast_ratio(muted_on_selection(fill), fill);
            assert!(
                ratio >= BODY_TEXT_CONTRAST_FLOOR,
                "theme {name}: the selected hit's subtitle is {ratio:.2}:1 against the selection \
                 fill, below the {BODY_TEXT_CONTRAST_FLOOR}:1 floor for body text — the block id \
                 that tells two same-label hits apart cannot be read"
            );
            checked += 1;
        }

        // Exact, not a lower bound: a theme added without clearing the floor
        // must fail here, and so must a registry regression that silently drops
        // themes. Bump this WITH the new theme's yaml.
        assert_eq!(
            checked, BUILTIN_THEME_KEYS,
            "the builtin registry loaded {checked} themes, not {BUILTIN_THEME_KEYS} — a theme was \
             added or dropped without revisiting the body-text contrast floor"
        );
    }

    /// Any colour: every 4-byte value, alpha included (a user theme may set
    /// any background).
    pub(crate) fn rgba8() -> impl proptest::strategy::Strategy<Value = Rgba8> {
        proptest::array::uniform4(proptest::num::u8::ANY)
    }

    /// WCAG relative luminance, written apart from `contrast_ratio` so the
    /// oracle does not repeat the implementation.
    fn wcag_luminance(c: Rgba8) -> f64 {
        let lin = |v: u8| {
            let v = v as f64 / 255.0;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(c[0]) + 0.7152 * lin(c[1]) + 0.0722 * lin(c[2])
    }

    /// Dark glyphs iff black contrasts strictly more than white, i.e. the
    /// luminance is above the crossover sqrt(1.05 * 0.05) - 0.05 (a tie gives
    /// light glyphs). The chosen glyph pole clears the body-text floor.
    fn judge_status_bar_icons(bg: Rgba8) -> Result<(), String> {
        let crossover = (1.05f64 * 0.05).sqrt() - 0.05;
        let lum = wcag_luminance(bg);
        let want = if lum > crossover {
            StatusBarIcons::Dark
        } else {
            StatusBarIcons::Light
        };
        let got = status_bar_icons(bg);
        if got != want {
            return Err(format!(
                "P1: background {bg:?} (luminance {lum:.5}, crossover {crossover:.5}) gives \
                 {got:?} glyphs, the contrast rule wants {want:?}"
            ));
        }
        let pole: Rgba8 = match got {
            StatusBarIcons::Dark => [0, 0, 0, 255],
            StatusBarIcons::Light => [255, 255, 255, 255],
        };
        let ratio = contrast_ratio(pole, bg);
        if ratio < BODY_TEXT_CONTRAST_FLOOR {
            return Err(format!(
                "P2: {got:?} glyphs on background {bg:?} reach {ratio:.2}:1, below \
                 {BODY_TEXT_CONTRAST_FLOOR}:1"
            ));
        }
        Ok(())
    }

    /// Static examples first: the background of every builtin theme, whose
    /// `isDark` label must agree with the contrast rule. Then any colour.
    #[test]
    fn status_bar_icons_contrast_with_the_background() {
        let registry = ThemeRegistry::load(None);
        let mut failures = Vec::new();
        let mut checked = 0;
        for (name, _) in registry.available() {
            let theme = registry
                .get(name)
                .unwrap_or_else(|| panic!("theme {name} listed but not loadable"));
            let bg = theme.colors.background;
            if let Err(e) = judge_status_bar_icons(bg) {
                failures.push(format!("theme {name}: {e}"));
            }
            let label = if theme.is_dark {
                StatusBarIcons::Light
            } else {
                StatusBarIcons::Dark
            };
            if status_bar_icons(bg) != label {
                failures.push(format!(
                    "theme {name}: is_dark={} wants {label:?} glyphs, background {bg:?} gives {:?}",
                    theme.is_dark,
                    status_bar_icons(bg)
                ));
            }
            checked += 1;
        }
        assert_eq!(
            checked, BUILTIN_THEME_KEYS,
            "the builtin registry loaded {checked} themes, not {BUILTIN_THEME_KEYS}"
        );
        assert!(
            failures.is_empty(),
            "{} builtin-theme failures:\n{}",
            failures.len(),
            failures.join("\n")
        );

        // The 8-bit colours whose luminance lies within 2e-7 of the
        // crossover: the f32 implementation and the f64 oracle must agree
        // there too. A random draw almost never hits them.
        const NEAR_CROSSOVER: [Rgba8; 14] = [
            [3, 137, 1, 255],
            [47, 114, 222, 255],
            [56, 134, 10, 255],
            [93, 96, 255, 255],
            [101, 98, 242, 255],
            [118, 108, 181, 255],
            [159, 107, 12, 255],
            [169, 89, 154, 255],
            [194, 83, 53, 255],
            [207, 13, 204, 255],
            [207, 57, 134, 255],
            [214, 11, 182, 255],
            [226, 14, 123, 255],
            [229, 33, 42, 255],
        ];
        for bg in NEAR_CROSSOVER {
            judge_status_bar_icons(bg).unwrap_or_else(|e| panic!("static example: {e}"));
        }

        let mut runner = proptest::test_runner::TestRunner::new(proptest::test_runner::Config {
            failure_persistence: None,
            cases: 2048,
            ..proptest::test_runner::Config::default()
        });
        runner
            .run(&rgba8(), |bg| {
                judge_status_bar_icons(bg).map_err(proptest::test_runner::TestCaseError::fail)
            })
            .unwrap_or_else(|e| panic!("{e}"));
    }

    #[test]
    fn test_theme_colors_correct() {
        let registry = ThemeRegistry::load(None);
        let dark = registry.get("holonDark").unwrap();
        assert!(dark.is_dark);
        assert_eq!(dark.colors.primary[0], 0x5D);
        assert_eq!(dark.colors.primary[1], 0xBD);
        assert_eq!(dark.colors.primary[2], 0xBD);
    }

    /// What a theme file says about `primaryMuted` for one theme.
    #[derive(Clone, Debug)]
    enum MutedKey {
        Absent,
        Valid(Rgba8),
        Unparsable(&'static str),
    }

    fn hex8(c: Rgba8) -> String {
        format!("#{:02X}{:02X}{:02X}{:02X}", c[0], c[1], c[2], c[3])
    }

    /// The rule, written apart from the parser: the key's value when present,
    /// else primary's RGB at alpha 0x33.
    fn want_muted(primary: Rgba8, key: Option<Rgba8>) -> Rgba8 {
        key.unwrap_or([primary[0], primary[1], primary[2], 0x33])
    }

    const COLOUR_KEYS: [&str; 13] = [
        "primaryDark",
        "primaryLight",
        "textPrimary",
        "textSecondary",
        "textTertiary",
        "background",
        "backgroundSecondary",
        "sidebarBackground",
        "border",
        "borderFocus",
        "success",
        "error",
        "warning",
    ];

    fn theme_yaml(primary: Rgba8, others: &[Rgba8; 13], muted: &MutedKey) -> String {
        let mut colors = format!("      primary: \"{}\"\n", hex8(primary));
        for (key, c) in COLOUR_KEYS.iter().zip(others) {
            colors.push_str(&format!("      {key}: \"{}\"\n", hex8(*c)));
        }
        match muted {
            MutedKey::Absent => {}
            MutedKey::Valid(c) => {
                colors.push_str(&format!("      primaryMuted: \"{}\"\n", hex8(*c)))
            }
            MutedKey::Unparsable(raw) => {
                colors.push_str(&format!("      primaryMuted: \"{raw}\"\n"))
            }
        }
        format!("themes:\n  drawn:\n    name: \"Drawn\"\n    isDark: false\n    colors:\n{colors}")
    }

    /// `primary_muted` is the `primaryMuted` key's value when the theme sets
    /// it, primary at alpha 0x33 when it does not, and a key that does not
    /// parse refuses the theme by name.
    /// Static examples first: every builtin theme as its file states it.
    #[test]
    fn primary_muted_is_the_key_or_primary_at_alpha_0x33() {
        use proptest::strategy::Strategy;
        let registry = ThemeRegistry::load(None);
        let mut checked = 0;
        let mut set_explicitly = 0;
        for file in BUILTIN_THEME_FILES {
            let raw: serde_yaml::Value = serde_yaml::from_str(file).expect("builtin theme YAML");
            for (key, entry) in raw["themes"].as_mapping().expect("a themes map") {
                let key = key.as_str().expect("a theme key");
                let colors = &entry["colors"];
                let primary = parse_hex(colors["primary"].as_str().expect("primary"))
                    .expect("builtin primary parses");
                let stated = colors
                    .get("primaryMuted")
                    .map(|v| parse_hex(v.as_str().expect("a string")).expect("builtin key parses"));
                set_explicitly += usize::from(stated.is_some());
                let got = registry
                    .get(key)
                    .expect("builtin theme loads")
                    .colors
                    .primary_muted;
                assert_eq!(
                    got,
                    want_muted(primary, stated),
                    "builtin theme {key}: primaryMuted stated {stated:?}, primary {primary:?}"
                );
                checked += 1;
            }
        }
        assert_eq!(
            checked, BUILTIN_THEME_KEYS,
            "vacuity: every builtin theme is judged"
        );
        assert_eq!(
            set_explicitly, 3,
            "vacuity: holonLight, holonDark and kindleLight set primaryMuted; the others derive it"
        );

        let muted = proptest::prop_oneof![
            proptest::strategy::Just(MutedKey::Absent),
            rgba8().prop_map(MutedKey::Valid),
            proptest::sample::select(vec!["#zz3333", "#12345", "teal", ""])
                .prop_map(MutedKey::Unparsable),
        ];
        let mut runner = proptest::test_runner::TestRunner::new(proptest::test_runner::Config {
            failure_persistence: None,
            cases: 512,
            ..proptest::test_runner::Config::default()
        });
        runner
            .run(
                &(rgba8(), proptest::array::uniform13(rgba8()), muted),
                |(primary, others, muted)| {
                    let yaml = theme_yaml(primary, &others, &muted);
                    let mut out = HashMap::new();
                    let parsed = parse_theme_yaml(&yaml, &mut out);
                    match muted {
                        MutedKey::Unparsable(raw) => {
                            let err = parsed.expect_err("an unparsable primaryMuted must refuse");
                            proptest::prop_assert!(
                                err.contains("primaryMuted") && err.contains(raw),
                                "the refusal must name the key and value: {err}"
                            );
                        }
                        MutedKey::Absent | MutedKey::Valid(_) => {
                            parsed.map_err(proptest::test_runner::TestCaseError::fail)?;
                            let key = match muted {
                                MutedKey::Valid(c) => Some(c),
                                _ => None,
                            };
                            proptest::prop_assert_eq!(
                                out["drawn"].colors.primary_muted,
                                want_muted(primary, key),
                                "{}",
                                yaml
                            );
                        }
                    }
                    Ok(())
                },
            )
            .unwrap_or_else(|e| panic!("{e}"));
    }
}
