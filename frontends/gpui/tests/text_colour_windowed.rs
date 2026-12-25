//! A layout colour must reach the paint as the theme colour its token names.
//!
//! The GPUI frontend had five colour resolvers, each with its own string match
//! and its own catch-all. `text`'s knew `muted` / `warning` / `success` and
//! painted `foreground` for everything else, so the shipped
//! `icon(..., #{color: "primary"})` and `card(#{accent: "primary"})` in
//! `assets/default/types/block_profile.yaml` painted body foreground and an
//! unrelated grey: the author got a colour they never asked for and nothing
//! said so.
//!
//! A geometry-only assertion cannot see this. The rows are present, sized,
//! and readable; only the pixel is wrong. So this rung reads the colour the
//! paint actually landed on (`ElementInfo::painted_fg`, recorded by the GPUI
//! `text` builder through `with_painted_colors`) and compares it against the
//! ACTIVE theme.
//!
//! Two properties, both theme-relative:
//!
//! 1. Each token paints the `gpui_component` theme slot it names. The expected
//!    mapping is written out here rather than shared with the renderer, so a
//!    change on either side fails: the contract is "token X means slot Y", and
//!    a test that imported the renderer's own match would assert nothing.
//! 2. Distinct tokens paint distinct colours in ONE frame. `primary` against
//!    `foreground` is the pair the old catch-all conflated, so this is the
//!    assertion that goes red on the defect rather than on a theme change.
//!
//! A board card resolves its colours in a paint callback of its own, over cards
//! it keeps between frames; the last test judges that it follows a theme
//! change.
//!
//! Run: `cargo nextest run -p holon-gpui --features pbt --test
//! main text_colour_windowed:: -- --test-threads=1`
//! ⚠ `--test-threads=1` mandatory (gpui `HeadlessAppContext` is not
//! parallel-safe).
//!
//! @pbt kind windowed
//! @pbt covers theme-token-colour-reaches-the-paint — a `text(#{color: token})`
//!   paints the theme slot the token names, and two tokens paint two colours in
//!   one frame
//! @pbt slips-if-removed every resolver keeps its own catch-all, so
//!   `color: "primary"` paints body foreground while every headless rung and
//!   every geometry invariant stays green

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;

use futures_signals::signal::Mutable;
use gpui::AppContext as _;
use gpui::Bounds;
use gpui::Hsla;
use gpui::Point;
use gpui::TestAppContext;
use gpui::WindowBounds;
use gpui::WindowOptions;
use gpui::px;
use gpui::size;
use gpui_component::theme::Theme;
use gpui_component::theme::ThemeMode;
use holon_api::Value;
use holon_api::theme_token::ThemeToken;
use holon_frontend::reactive_view_model::ReactiveViewModel;
use holon_frontend::theme::Rgba8;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::geometry::hsla_to_rgba8;
use support::BlockTreeRegistry;
use support::BoundsSnapshot;
use support::ReactiveFixtureView;
use support::TestServices;
use support::render_fixture_sized;

use crate::support;

/// One row-bound `text` carrying `token` as its colour.
///
/// Row-bound (an `id` plus a `field`) because that is what makes the widget
/// track itself into `BoundsRegistry` — a static label paints correctly but
/// records nothing, and this rung has nothing to read.
fn text_row(name: &str, token: ThemeToken) -> ReactiveViewModel {
    let mut props = HashMap::new();
    props.insert("content".to_string(), Value::String(name.to_string()));
    props.insert("field".to_string(), Value::String("content".to_string()));
    props.insert(
        "color".to_string(),
        Value::String(token.as_str().to_string()),
    );

    let mut vm = ReactiveViewModel::from_widget("text", props);
    let mut data = HashMap::new();
    data.insert("id".to_string(), Value::String(format!("block:{name}")));
    data.insert("content".to_string(), Value::String(name.to_string()));
    vm.data = Mutable::new(Arc::new(data)).read_only();
    vm
}

/// The element id the `text` builder mints for a tracked row of this name.
fn el_id(name: &str) -> String {
    format!("text-block:{name}-content")
}

fn frame(tokens: &[ThemeToken]) -> Arc<ReactiveViewModel> {
    let mut column = ReactiveViewModel::from_widget("column", HashMap::new());
    column.children = tokens
        .iter()
        .map(|token| Arc::new(text_row(token.as_str(), *token)))
        .collect();
    Arc::new(column)
}

/// The theme slot each token means. THE CONTRACT, spelled out. `None` for a
/// token whose painted colour is not judged in the UI.
fn expected_slot(cx: &mut TestAppContext, token: ThemeToken) -> Option<Hsla> {
    cx.update(|cx| {
        use gpui_component::theme::ActiveTheme;
        let t = &cx.theme().colors;
        Some(match token {
            ThemeToken::PrimaryMuted => return None,
            ThemeToken::Accent => t.accent,
            ThemeToken::Error => t.danger,
            ThemeToken::Foreground => t.foreground,
            ThemeToken::Info => t.info,
            ThemeToken::Muted | ThemeToken::Secondary => t.muted_foreground,
            ThemeToken::Primary => t.primary,
            ThemeToken::Success => t.success,
            ThemeToken::Warning => t.warning,
        })
    })
}

fn painted_fg(snap: &BoundsSnapshot, name: &str) -> Rgba8 {
    snap.entries
        .iter()
        .find(|(id, _)| id == &el_id(name))
        .map(|(_, info)| info)
        .unwrap_or_else(|| {
            panic!(
                "no tracked element for {name} (expected `{}`). Tracked: {:?}\n{}",
                el_id(name),
                snap.entries.iter().map(|(id, _)| id).collect::<Vec<_>>(),
                snap.dump()
            )
        })
        .painted_fg
        .unwrap_or_else(|| {
            panic!(
                "{name} recorded no painted foreground, so this rung cannot judge its colour. \
                 The `text` builder must declare what it paints via `with_painted_colors`."
            )
        })
}

/// Every token paints its own theme slot, in one frame.
#[gpui::test]
fn a_token_paints_the_theme_slot_it_names(cx: &mut TestAppContext) {
    let tokens = ThemeToken::ALL;
    let snap = render_fixture_sized(cx, frame(&tokens), size(px(900.0), px(600.0)));

    for token in tokens {
        let got = painted_fg(&snap, token.as_str());
        let Some(want) = expected_slot(cx, token) else {
            continue;
        };
        let want = hsla_to_rgba8(want);
        assert_eq!(
            got,
            want,
            "`text(#{{color: {:?}}})` painted {got:?}, but that token means the theme's {:?} slot \
             ({want:?}). A resolver with a catch-all paints one colour for every name it does not \
             know, which is how `color: \"primary\"` came to paint body foreground.",
            token.as_str(),
            token,
        );
    }
}

/// The pair the old catch-all conflated, asserted against each other in a
/// single frame so a theme swap cannot make this pass or fail on its own.
#[gpui::test]
fn distinct_tokens_paint_distinct_colours_in_one_frame(cx: &mut TestAppContext) {
    let tokens = [
        ThemeToken::Primary,
        ThemeToken::Foreground,
        ThemeToken::Muted,
    ];
    let snap = render_fixture_sized(cx, frame(&tokens), size(px(900.0), px(600.0)));

    let primary = painted_fg(&snap, "primary");
    let foreground = painted_fg(&snap, "foreground");
    let muted = painted_fg(&snap, "muted");

    assert_ne!(
        primary, foreground,
        "`color: \"primary\"` and `color: \"foreground\"` painted the same colour ({primary:?}). \
         They are different theme slots, so one of them is being resolved by a catch-all."
    );
    assert_ne!(
        muted, foreground,
        "`color: \"muted\"` and `color: \"foreground\"` painted the same colour ({muted:?})."
    );
    assert_ne!(
        primary, muted,
        "`color: \"primary\"` and `color: \"muted\"` painted the same colour ({primary:?})."
    );
}

/// `accent` and `primary` read two DIFFERENT theme slots, and this pins that
/// they stay that way.
///
/// They can still paint the same pixel, and in production they do: the windowed
/// fixture runs on `gpui_component`'s default theme, while production calls
/// `apply_holon_theme` (`frontends/gpui/src/lib.rs`), which fills the `accent`
/// slot from holon's `primary` because that slot also colours the component
/// library's own chrome. Two names resolving to one pixel is therefore a
/// property of the THEME, not of the mapping: what this rung guards is that the
/// mapping keeps reading the two slots apart, so a theme that separates them
/// separates them here too.
#[gpui::test]
fn accent_and_primary_read_two_different_slots(cx: &mut TestAppContext) {
    let tokens = [ThemeToken::Accent, ThemeToken::Primary];
    let snap = render_fixture_sized(cx, frame(&tokens), size(px(900.0), px(600.0)));

    assert_ne!(
        painted_fg(&snap, "accent"),
        painted_fg(&snap, "primary"),
        "`accent` and `primary` painted one colour, so one of them is reading the other's slot. \
         In this theme the two slots differ; a mapping that conflates them is the defect this \
         rung exists to catch."
    );
}

/// A board with one card per accent a card can name, and one without.
fn board_of_accents() -> Arc<ReactiveViewModel> {
    let cards = std::iter::once("")
        .chain(ThemeToken::ALL.map(ThemeToken::as_str))
        .map(|accent| {
            let props = HashMap::from([("accent".to_string(), Value::String(accent.to_string()))]);
            ReactiveViewModel::from_widget("card", props)
                .with_children(vec![ReactiveViewModel::text(format!("accent {accent:?}"))])
        })
        .collect();
    let lane = ReactiveViewModel::from_widget(
        "board_lane",
        HashMap::from([("title".to_string(), Value::String("Todo".to_string()))]),
    )
    .with_children(cards);
    Arc::new(
        ReactiveViewModel::from_widget(
            "board",
            HashMap::from([("gap".to_string(), Value::Float(16.0))]),
        )
        .with_children(vec![lane]),
    )
}

/// Opens a window with the board under the theme that is active now.
fn open_board(cx: &mut TestAppContext) -> BoundsRegistry {
    let bounds = BoundsRegistry::new();
    let window_size = size(px(900.0), px(1200.0));
    let view = ReactiveFixtureView::with_services_and_bounds(
        board_of_accents(),
        TestServices::with_registry_quiescent(Arc::new(BlockTreeRegistry::new())),
        window_size,
        bounds.clone(),
    );
    cx.update(|cx| {
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: window_size,
                })),
                ..Default::default()
            },
            |_window, cx| cx.new(|_cx| view),
        )
        .expect("open_window failed");
    });
    cx.run_until_parked();
    bounds
}

/// Text colour and ground of each painted card, by the card's text.
fn painted_cards(bounds: &BoundsRegistry) -> BTreeMap<String, (Rgba8, Rgba8)> {
    bounds.flush();
    let cards: BTreeMap<_, _> = holon_layout_testing::snapshot::snapshot_from_provider(bounds)
        .of_type("board_card")
        .map(|info| {
            (
                info.displayed_text
                    .as_ref()
                    .expect("a card shows its text")
                    .to_string(),
                (
                    info.painted_fg.expect("a card declares its text colour"),
                    info.painted_bg.expect("a card declares its ground"),
                ),
            )
        })
        .collect();
    assert_eq!(cards.len(), ThemeToken::ALL.len() + 1, "{cards:?}");
    cards
}

/// An open board repaints its cards in the new theme, each as a board that is
/// opened under that theme paints it.
///
/// Not a drawn property: every accent and both directions of the change are
/// enumerated, and drawn themes are judged on the same colours in
/// `render/builders/contrast_tests.rs`.
#[gpui::test]
fn an_open_board_follows_a_change_of_the_theme(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    for (before, after) in [
        (ThemeMode::Light, ThemeMode::Dark),
        (ThemeMode::Dark, ThemeMode::Light),
    ] {
        cx.update(|cx| Theme::change(before, None, cx));
        let open = open_board(cx);
        let old = painted_cards(&open);

        cx.update(|cx| {
            Theme::change(after, None, cx);
            cx.refresh_windows();
        });
        cx.run_until_parked();
        let followed = painted_cards(&open);
        let fresh = painted_cards(&open_board(cx));

        assert_eq!(
            followed, fresh,
            "open board against fresh board, {before:?} to {after:?}"
        );
        for (card, colours) in &followed {
            assert_ne!(
                colours, &old[card],
                "{card} kept its colours, {before:?} to {after:?}"
            );
        }
    }
}
