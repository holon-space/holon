//! Text on a tinted ground can be read in each theme.
//!
//! Judged on the colours a builder hands to the paint, against the ground after
//! the tint is mixed in. A widget with its own ground adds its colours here.
//!
//! @pbt covers board-card-text-contrast — title and muted text of a board card
//!   clear the body-text floor on the painted ground, in shipped and drawn
//! themes @pbt slips-if-removed a fixed or over-tinted ground makes card text
//!   unreadable while each colour alone is a valid theme colour

use std::cell::RefCell;
use std::collections::BTreeSet;

use gpui::App;
use gpui::Hsla;
use gpui::TestAppContext;
use gpui_component::theme::Theme;
use gpui_component::theme::ThemeColor;
use holon_api::theme_token::ThemeToken;
use holon_frontend::theme::BODY_TEXT_CONTRAST_FLOOR;
use holon_frontend::theme::Rgba8;
use holon_frontend::theme::ThemeRegistry;
use holon_frontend::theme::contrast_ratio;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use super::board::CardColours;
use super::board::card_colours;
use super::theme::PrimaryMuted;
use crate::geometry::hsla_to_rgba8;
use crate::rgba8_to_hsla;

/// Shipped themes whose own text is below the floor on their own page
/// background, so no card ground of that theme can carry it.
const TOO_PALE_BY_ITSELF: [(&str, &str); 1] = [("solarizedLight", "title")];

/// Lowest contrast of a card's ground or stripe against its lane.
const CARD_EDGE_FLOOR: f32 = 1.1;

const WHITE: Rgba8 = [255, 255, 255, 255];
const BLACK: Rgba8 = [0, 0, 0, 255];

/// The theme colours a board card can reach.
#[derive(Clone, Debug)]
struct Palette {
    background: Rgba8,
    lane: Rgba8,
    title: Rgba8,
    muted: Rgba8,
    primary: Rgba8,
    primary_muted: Rgba8,
    success: Rgba8,
    error: Rgba8,
    warning: Rgba8,
    info: Rgba8,
}

impl Palette {
    fn apply(&self, cx: &mut App) {
        let mut colors = ThemeColor::default();
        colors.background = rgba8_to_hsla(self.background);
        colors.sidebar = rgba8_to_hsla(self.lane);
        colors.foreground = rgba8_to_hsla(self.title);
        colors.muted_foreground = rgba8_to_hsla(self.muted);
        colors.primary = rgba8_to_hsla(self.primary);
        colors.accent = rgba8_to_hsla(self.primary);
        colors.success = rgba8_to_hsla(self.success);
        colors.danger = rgba8_to_hsla(self.error);
        colors.warning = rgba8_to_hsla(self.warning);
        colors.info = rgba8_to_hsla(self.info);
        cx.set_global(Theme::from(&colors));
        cx.set_global(PrimaryMuted(rgba8_to_hsla(self.primary_muted)));
    }
}

fn shipped() -> Vec<(String, bool, Palette)> {
    let registry = ThemeRegistry::load(None);
    registry
        .available()
        .into_iter()
        .map(|(name, _)| {
            let theme = registry.get(name).expect("a listed theme loads");
            let c = &theme.colors;
            let component = if theme.is_dark {
                ThemeColor::dark()
            } else {
                ThemeColor::light()
            };
            let palette = Palette {
                background: c.background,
                lane: c.sidebar_background,
                title: c.text_primary,
                muted: c.text_secondary,
                primary: c.primary,
                primary_muted: c.primary_muted,
                success: c.success,
                error: c.error,
                warning: c.warning,
                info: hsla_to_rgba8(component.info),
            };
            (name.to_string(), theme.is_dark, palette)
        })
        .collect()
}

fn toward(from: Rgba8, to: Rgba8, step: u32, steps: u32) -> Rgba8 {
    std::array::from_fn(|i| {
        let (a, b) = (from[i] as i32, to[i] as i32);
        (a + (b - a) * step as i32 / steps as i32) as u8
    })
}

/// `drawn`, moved to black or white only as far as `floor` against `ground`
/// asks. Black or white itself reaches 4.58 on any ground, so this ends.
fn pushed_off(drawn: Rgba8, ground: Rgba8, floor: f32) -> Rgba8 {
    let pole = if contrast_ratio(WHITE, ground) >= contrast_ratio(BLACK, ground) {
        WHITE
    } else {
        BLACK
    };
    (0..=32)
        .map(|step| toward(drawn, pole, step, 32))
        .find(|c| contrast_ratio(painted(*c, ground), ground) >= floor)
        .expect("black or white clears the floor on any ground")
}

/// `top` as the eye sees it on the opaque `ground`.
fn painted(top: Rgba8, ground: Rgba8) -> Rgba8 {
    let alpha = top[3] as f32 / 255.0;
    std::array::from_fn(|i| match i {
        3 => 255,
        _ => (top[i] as f32 * alpha + ground[i] as f32 * (1.0 - alpha)).round() as u8,
    })
}

/// A theme whose title and muted text are readable on its own page background:
/// a light page, a dark page, or a page of any colour.
fn palette() -> impl Strategy<Value = Palette> {
    let colour = || proptest::array::uniform4(any::<u8>());
    let opaque = || proptest::array::uniform3(any::<u8>()).prop_map(|[r, g, b]| [r, g, b, 255]);
    let page = prop_oneof![
        proptest::array::uniform4(200u8..=255),
        proptest::array::uniform4(0u8..=60),
        colour(),
    ];
    (
        page,
        (opaque(), colour(), colour()),
        proptest::array::uniform5(opaque()),
        any::<u8>(),
    )
        .prop_map(|(background, (lane, title, muted), accents, low)| {
            let [primary, success, error, warning, info] = accents;
            Palette {
                background,
                lane: pushed_off(lane, background, 1.25),
                title: pushed_off(title, background, BODY_TEXT_CONTRAST_FLOOR),
                muted: pushed_off(muted, background, BODY_TEXT_CONTRAST_FLOOR),
                primary,
                primary_muted: [primary[0], primary[1], primary[2], low],
                success,
                error,
                warning,
                info,
            }
        })
}

fn accent() -> impl Strategy<Value = Option<ThemeToken>> {
    proptest::option::weighted(0.9, proptest::sample::select(ThemeToken::ALL.to_vec()))
}

fn rgba(colour: Hsla) -> Rgba8 {
    hsla_to_rgba8(colour)
}

/// Contrast of each text of the card with the ground below it.
fn text_contrasts(card: CardColours) -> [(&'static str, f32); 2] {
    let ground = rgba(card.ground);
    [("title", card.text), ("muted", card.muted_text)]
        .map(|(kind, text)| (kind, contrast_ratio(painted(rgba(text), ground), ground)))
}

fn painted_stripe(card: CardColours) -> Rgba8 {
    painted(rgba(card.stripe), rgba(card.ground))
}

fn channel_distance(a: Rgba8, b: Rgba8) -> u8 {
    (0..3).map(|i| a[i].abs_diff(b[i])).max().unwrap()
}

fn judge_edge(card: CardColours, lane: Rgba8) -> Result<(), String> {
    if rgba(card.ground)[3] != 255 {
        return Err(format!(
            "the ground {:?} lets the lane through",
            rgba(card.ground)
        ));
    }
    let best =
        contrast_ratio(rgba(card.ground), lane).max(contrast_ratio(painted_stripe(card), lane));
    if best < CARD_EDGE_FLOOR {
        return Err(format!("card and lane differ by {best:.2}:1 only"));
    }
    Ok(())
}

/// Two accents that the theme paints in two colours give two stripes.
fn judge_stripes(cx: &App) -> Result<(), String> {
    let opaque: Vec<_> = ThemeToken::ALL
        .into_iter()
        .filter(|token| *token != ThemeToken::PrimaryMuted)
        .map(|token| {
            let theme_colour = rgba(super::theme::token_color(cx, token));
            (
                token,
                theme_colour,
                painted_stripe(card_colours(cx, Some(token))),
            )
        })
        .filter(|(_, theme_colour, _)| theme_colour[3] == 255)
        .collect();
    for (a, theme_a, stripe_a) in &opaque {
        for (b, theme_b, stripe_b) in &opaque {
            if channel_distance(*stripe_a, *stripe_b) < channel_distance(*theme_a, *theme_b) {
                return Err(format!(
                    "the stripes of {a} and {b} are nearer than their colours"
                ));
            }
        }
    }
    Ok(())
}

#[test]
fn contrast_ratio_has_the_wcag_end_points() {
    assert!((contrast_ratio(BLACK, WHITE) - 21.0).abs() < 1e-3);
    assert!((contrast_ratio(WHITE, BLACK) - 21.0).abs() < 1e-3);
    for same in [BLACK, WHITE, [42, 42, 39, 255]] {
        assert_eq!(contrast_ratio(same, same), 1.0);
    }
}

/// Each shipped theme with each accent, then drawn themes.
#[gpui::test]
fn board_card_text_is_readable_in_each_theme(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let accents: Vec<Option<ThemeToken>> = std::iter::once(None)
            .chain(ThemeToken::ALL.map(Some))
            .collect();
        let themes = shipped();
        let light = themes.iter().filter(|(_, dark, _)| !dark).count();
        assert!(
            light > 0 && light < themes.len(),
            "{light} of {} are light",
            themes.len()
        );

        let mut below = BTreeSet::new();
        let mut failures = Vec::new();
        for (name, is_dark, palette) in &themes {
            palette.apply(cx);
            let mut worst = [("", f32::MAX); 2];
            for accent in &accents {
                let card = card_colours(cx, *accent);
                for (slot, (kind, ratio)) in worst.iter_mut().zip(text_contrasts(card)) {
                    if ratio < slot.1 {
                        *slot = (kind, ratio);
                    }
                }
                if let Err(e) = judge_edge(card, palette.lane) {
                    failures.push(format!("{name}, accent {accent:?}: {e}"));
                }
            }
            if let Err(e) = judge_stripes(cx) {
                failures.push(format!("{name}: {e}"));
            }
            println!(
                "{name:16} {} title {:5.2} muted {:5.2}",
                if *is_dark { "dark " } else { "light" },
                worst[0].1,
                worst[1].1
            );
            for ((kind, ratio), own) in worst.into_iter().zip([palette.title, palette.muted]) {
                if ratio >= BODY_TEXT_CONTRAST_FLOOR {
                    continue;
                }
                below.insert((name.as_str(), kind));
                let own = contrast_ratio(own, palette.background);
                if ratio < own.min(BODY_TEXT_CONTRAST_FLOOR) - 0.01 {
                    failures.push(format!(
                        "{name}: {kind} text is {ratio:.2}:1 on a card, {own:.2}:1 on the page"
                    ));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
        assert_eq!(
            below,
            BTreeSet::from(TOO_PALE_BY_ITSELF),
            "themes and texts below {BODY_TEXT_CONTRAST_FLOOR}:1 on a card"
        );

        let counts = RefCell::new((0, 0, 0));
        let cx = RefCell::new(cx);
        let mut runner = TestRunner::new(Config {
            failure_persistence: None,
            cases: 2048,
            ..Config::default()
        });
        runner
            .run(&(palette(), accent()), |(palette, accent)| {
                let mut cx = cx.borrow_mut();
                palette.apply(&mut cx);
                let card = card_colours(&cx, accent);
                let mut counts = counts.borrow_mut();
                counts.0 += (contrast_ratio(BLACK, palette.background)
                    > contrast_ratio(WHITE, palette.background)) as u32;
                counts.1 += accent.is_some() as u32;
                for (kind, ratio) in text_contrasts(card) {
                    counts.2 += (kind == "muted") as u32;
                    prop_assert!(
                        ratio >= BODY_TEXT_CONTRAST_FLOOR,
                        "{kind} text is {ratio:.2}:1 on the ground {:?}",
                        rgba(card.ground)
                    );
                }
                judge_edge(card, palette.lane).map_err(TestCaseError::fail)?;
                judge_stripes(&cx).map_err(TestCaseError::fail)
            })
            .unwrap_or_else(|e| panic!("{e}"));
        let (light, with_accent, muted) = counts.into_inner();
        println!(
            "drawn: {light} light pages, {with_accent} cards with an accent, {muted} muted texts"
        );
        assert!(light > 0 && with_accent > 0 && muted > 0);
    });
}
