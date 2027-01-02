//! @c4 container
//! @c4 layer UI
//! Pattern: MVVM View
//!
//! GPUI desktop frontend (primary; mobile via gpui-mobile feature) — the MVVM
//! **View** layer; its render functions build native GPUI widgets from
//! holon-frontend's `ReactiveViewModel`.

#![recursion_limit = "1024"]

#[cfg(test)]
#[path = "../tests/support/watchdog.rs"]
mod watchdog;

/// Arms the hang watchdog before libtest runs this process's one test.
#[cfg(test)]
#[ctor::ctor]
fn arm_hang_watchdog() {
    watchdog::arm();
}

pub mod boot_error_view;
pub mod breadcrumb;
#[cfg(feature = "pbt")]
pub mod bridge_hold;
pub mod clipboard;
pub mod di;
pub mod entity_view_registry;
pub mod geometry;
#[cfg(debug_assertions)]
pub mod inspector;
#[cfg(feature = "mobile")]
pub mod mobile;
pub mod navigation_state;
#[cfg(debug_assertions)]
pub mod oracles_ui;
mod pairing_ui;
#[cfg(feature = "pbt")]
pub mod prewarm_seam;
pub mod reactive_vm_poc;
pub mod render;
pub mod reset;
pub mod running_session;
pub mod search_ui;
pub mod share_ui;
pub mod soft_keyboard;
pub mod start_view;
pub mod tab_strip;
pub mod text_field;

pub mod user_driver;
pub mod views;
pub mod window_state;

/// A right click on a row that paints no editor. The editor menu is opened by
/// the editor's own right mouse down, so the click arms the menu, focuses the
/// row, and the row's editor replays the click when it renders. The first focus
/// value other than that row drops it.
pub mod editor_menu {
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;

    use gpui::*;
    use holon_api::EntityUri;
    use holon_frontend::reactive::BuilderServices;

    #[derive(Default)]
    struct Pending(Option<Armed>);

    struct Armed {
        row: EntityUri,
        at: Point<Pixels>,
        arm: u64,
    }

    impl Global for Pending {}

    static NEXT_ARM: AtomicU64 = AtomicU64::new(0);

    /// The row whose right click waits for that row's editor to render.
    pub fn pending_row(cx: &App) -> Option<EntityUri> {
        cx.try_global::<Pending>()
            .and_then(|p| p.0.as_ref().map(|m| m.row.clone()))
    }

    /// A right mouse down at `at` on `row`, which paints no editor.
    pub(crate) fn arm(
        row: EntityUri,
        at: Point<Pixels>,
        services: &dyn BuilderServices,
        cx: &mut App,
    ) {
        let Some(focus) = services.focused_block_mutable() else {
            tracing::error!(
                target: "editor.menu",
                %row,
                "a right click on a row without an editor: no focus authority, so no editor \
                 renders and no menu opens"
            );
            return;
        };
        services.set_focus(Some(row.clone()));
        let arm = NEXT_ARM.fetch_add(1, Ordering::Relaxed);
        cx.set_global(Pending(Some(Armed {
            row: row.clone(),
            at,
            arm,
        })));
        cx.spawn(async move |cx| {
            use futures::StreamExt;
            use futures_signals::signal::SignalExt;
            let mut focus = focus.signal_cloned().to_stream();
            while let Some(f) = focus.next().await {
                if f.as_ref() != Some(&row) {
                    break;
                }
            }
            cx.update(|cx| {
                let pending = cx.default_global::<Pending>();
                if pending.0.as_ref().is_some_and(|m| m.arm == arm) {
                    pending.0 = None;
                }
            });
        })
        .detach();
    }

    /// The render of `row`'s editor: replays the right click armed for `row`,
    /// deferred past this draw so that the hit test finds the editor.
    pub(crate) fn replay_for(row: &EntityUri, window: &mut Window, cx: &mut App) {
        let pending = cx.default_global::<Pending>();
        if !pending.0.as_ref().is_some_and(|m| &m.row == row) {
            return;
        }
        let at = pending
            .0
            .take()
            .expect("the armed row was checked above")
            .at;
        window.defer(cx, move |window, cx| {
            window.dispatch_event(
                PlatformInput::MouseDown(MouseDownEvent {
                    button: MouseButton::Right,
                    position: at,
                    modifiers: Modifiers::default(),
                    click_count: 1,
                    first_mouse: false,
                }),
                cx,
            );
            window.dispatch_event(
                PlatformInput::MouseUp(MouseUpEvent {
                    button: MouseButton::Right,
                    position: at,
                    modifiers: Modifiers::default(),
                    click_count: 1,
                }),
                cx,
            );
        });
    }
}

use std::sync::Arc;

use entity_view_registry::LocalEntityScope;
use geometry::BoundsRegistry;
use gpui::prelude::*;
use gpui::*;
use holon_api::EntityName;
use holon_frontend::FrontendSession;
use holon_frontend::ReactiveViewModel;
use holon_frontend::RenderContext;
use holon_frontend::input::InputAction;
use holon_frontend::input::WidgetInput;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive::ReactiveEngine;
// Re-export the shared interpret function for DI wiring
pub use holon_frontend::reactive::make_interpret_fn;
use holon_frontend::theme::ThemeRegistry;
use holon_frontend::view_model::DrawerMode;
use holon_frontend::view_model::ViewModel;
use navigation_state::NavigationState;
use render::builders::GpuiRenderContext;

/// Half-spread (in HSLA lightness, 0.0–1.0) of the subtle root-background
/// gradient painted in `render`. The top of the window is lightened by this
/// amount and the bottom darkened by it, both derived from the active theme's
/// `background` token so the fade tracks light/dark themes automatically.
/// Keep it small — this is a hint of depth, not a visible band. Raise it for a
/// more pronounced fade; set it to `0.0` to restore a flat fill.
const BG_GRADIENT_LIGHTNESS_SPREAD: f32 = 0.035;

// ── Android icon-glyph substitutes ──────────────────────────────────────────
//
// UI-chrome icons that are *monochrome* Unicode symbols DejaVu Sans covers
// (☰ ◧ ⚙, chevrons, checkboxes, arrows, …) render on Android via the DejaVu
// Sans coverage font we embed and register in
// `mobile::register_android_icon_fonts` — cosmic-text's per-glyph resolution
// picks up their glyphs from it.
//
// Two other classes render as tofu on Android and need a substitute:
//   • color emoji (🎨 🔗 🔍 🔎 ⛔ 🗑) — Android's on-device NotoColorEmoji uses
//     COLR v1 outlines that gpui-mobile's swash rasteriser cannot render, and
//     no CBDT emoji font ships in the APK; DejaVu has no astral-plane emoji.
//   • monochrome symbols DejaVu simply lacks (⧉ U+29C9) — same mechanism.
// On Android each is swapped for a DejaVu-covered symbol; mac/iOS use their own
// system text systems and keep the original glyph.
//
// INVARIANT (enforced by the icon-font coverage tests in this crate — see
// `icon_font_tests` here and the co-located sweeps in `render::builders::
// op_button` and `render::builders::icon`): every substitute here is present in
// the embedded DejaVu Sans cmap, and every source glyph is genuinely absent
// from it. When you add an icon glyph the DejaVu font can't render, add a row
// here (and route the glyph through `icon()`), or it will tofu on Android.
// Referenced by the Android `icon()`/`substitute_glyph` and by the tests; on
// desktop non-test builds those paths don't compile, so it reads as dead there.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) const ICON_SUBSTITUTES: &[(&str, &str)] = &[
    ("🎨", "▦"), // widget gallery  → square with crosshatch (grid/gallery)
    ("🔗", "⚭"), // accept ticket   → interlocked rings (link)
    ("🔍", "⚲"), // inspector       → magnifier-like symbol
    ("🔎", "⚲"), // search field    → magnifier-like symbol
    ("⛔", "⊘"), // degraded banner → circled slash (blocked)
    ("🔑", "⚷"), // secrets/recovery → Chiron, the key-shaped astrological sign
    ("🎟", "▭"),  // share ticket    → an empty rectangle (a ticket stub)
    ("🗑", "⌦"),  // delete op       → erase-to-the-right (delete)
    ("⧉", "❐"),  // embed op        → shadowed square (overlay/embed)
];

/// Monochrome glyphs the embedded DejaVu Sans genuinely cannot render on
/// Android for which no acceptable DejaVu substitute exists — DejaVu ships no
/// padlock glyph at all. These are only reachable if a layout names the `lock`
/// / `unlock` semantic icon (`render::builders::icon`); no current layout does
/// (the widget gallery uses lucide SVG names that fall through to `•`). Listed
/// here so the coverage tests record the gap loudly instead of it re-escaping
/// silently. If one becomes reachable, ship an SVG icon or a lock-capable
/// coverage font rather than a misleading substitute.
#[allow(dead_code)] // read only by the icon-font coverage tests
pub(crate) const KNOWN_ANDROID_GLYPH_GAPS: &[&str] = &["🔒", "🔓"];

/// Every non-ASCII icon glyph rendered from an *inline literal* (not from a
/// name→glyph table like `op_button`/`icon`). Kept here as the single place the
/// coverage test sweeps inline literals — the hand-maintained list that missing
/// an entry is the one drift risk, so each entry names its source site.
#[allow(dead_code)] // read only by the icon-font coverage tests
pub(crate) const INLINE_UI_GLYPHS: &[&str] = &[
    "☰",  // lib.rs left-sidebar toggle
    "◧",  // lib.rs right-sidebar toggle
    "⚙",  // lib.rs settings gear
    "🎨", // lib.rs widget-gallery toggle
    "🔗", // lib.rs accept-ticket toggle
    "🔎", // lib.rs search field
    "🔍", // inspector.rs
    "✕",  // lib.rs / share_ui.rs / oracles_ui.rs close/dismiss
    "▸",  // collapsible.rs collapsed chevron
    "▾",  // collapsible.rs expanded chevron
    "▼",  // expand_toggle.rs / reactive_vm_poc.rs expanded
    "▶",  // expand_toggle.rs / reactive_vm_poc.rs collapsed
    "◉",  // checkbox.rs checked
    "○",  // checkbox.rs unchecked
];

/// Apply the Android icon substitution table to a glyph (see
/// [`ICON_SUBSTITUTES`]). Non-`cfg`-gated so the host-side coverage tests can
/// exercise the exact mapping the Android `icon()` uses.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn substitute_glyph(glyph: &'static str) -> &'static str {
    let mut i = 0;
    while i < ICON_SUBSTITUTES.len() {
        if ICON_SUBSTITUTES[i].0 == glyph {
            return ICON_SUBSTITUTES[i].1;
        }
        i += 1;
    }
    glyph
}

/// Map a UI-chrome icon glyph to a platform-renderable form.
///
/// On Android, glyphs DejaVu can't render are swapped for DejaVu-covered
/// substitutes (see [`ICON_SUBSTITUTES`]); everything else passes through. On
/// every other platform this is the identity.
#[cfg(target_os = "android")]
pub(crate) fn icon(glyph: &'static str) -> &'static str {
    substitute_glyph(glyph)
}

/// See the Android variant. Identity on non-Android platforms.
#[cfg(not(target_os = "android"))]
pub(crate) fn icon(glyph: &'static str) -> &'static str {
    glyph
}

/// Shared host-side coverage helper for the icon-font tests. Asserts that
/// `glyph`, after the Android substitution, is renderable by the embedded
/// DejaVu Sans font — i.e. every non-ASCII char resolves to a glyph — OR that
/// it is a documented [`KNOWN_ANDROID_GLYPH_GAPS`] entry. `source` names the
/// call site for a legible failure.
#[cfg(test)]
pub(crate) fn assert_icon_renderable_on_android(glyph: &'static str, source: &str) {
    const DEJAVU_SANS: &[u8] = include_bytes!("../../../assets/fonts/DejaVuSans.ttf");
    let face = ttf_parser::Face::parse(DEJAVU_SANS, 0).expect("embedded DejaVu Sans must parse");
    if KNOWN_ANDROID_GLYPH_GAPS.contains(&glyph) {
        return;
    }
    let effective = substitute_glyph(glyph);
    for ch in effective.chars() {
        assert!(
            ch.is_ascii() || face.glyph_index(ch).is_some(),
            "{source}: icon {glyph:?} → Android-effective {effective:?} has char U+{:04X} that \
             DejaVu Sans cannot render and no substitute covers (add a row to ICON_SUBSTITUTES \
             or KNOWN_ANDROID_GLYPH_GAPS)",
            ch as u32
        );
    }
}

// ── Global undo/redo actions ────────────────────────────────────────────────
//
// `gpui_component::input::{Undo, Redo}` (bound to cmd-z / cmd-shift-z inside
// `InputState`, see gpui-component's `input/state.rs`) are scoped to the
// "Input" key context, so they never resolve at all while no editor is
// focused — that's the dogfooded "No handler matched the key chord" bug.
// These two actions are bound with `context: None` below (`launch_holon_
// window_impl`) so cmd-z/cmd-shift-z always resolves to *something*
// dispatchable, regardless of focus. The page-level capture_action handlers
// in `HolonApp::render` intercept both these and the `Input` actions (in the
// capture phase, before `InputState`'s own bubble-phase text-undo can run)
// and route both to the engine-level `FrontendSession::undo`/`redo`.
actions!(holon_gpui, [TriggerUndo, TriggerRedo, OpenSearch]);

// Open-blocks tab navigation (Increment 2). Cycle next/prev through the open
// MAIN tabs (cmd/ctrl-] / cmd/ctrl-[) and jump to the Nth open tab
// (cmd/ctrl-1..9). Unit actions, bound globally (context None) like undo/redo
// so they resolve regardless of which element holds focus; the app-level
// `cx.on_action` handlers dispatch `navigation.activate` for the target tab.
// Nine unit jump actions (the GPUI `actions!` macro emits unit structs; there
// is no action payload here), one per digit.
actions!(
    holon_gpui,
    [
        CycleTabNext,
        CycleTabPrev,
        JumpToTab1,
        JumpToTab2,
        JumpToTab3,
        JumpToTab4,
        JumpToTab5,
        JumpToTab6,
        JumpToTab7,
        JumpToTab8,
        JumpToTab9,
    ]
);

// "Turn into page" (engine-synthetic `convert_block_to_page`, Option B) as an
// editor keybinding, sitting beside indent/outdent (`IndentInline`/
// `OutdentInline`) which are likewise editor-context actions intercepted by
// `EditorView`'s capture handlers. Bound in the "Input" context so it fires
// only while a block editor is focused; `EditorView::render` supplies the
// per-row `capture_action` that dispatches the op for the focused block.
actions!(holon_gpui, [TurnIntoPage]);

/// One window-level chord: the keymap registration plus the metadata an agent
/// needs to read it back out of `list_keybindings`.
pub struct WindowChordRow {
    pub action: &'static str,
    pub chord: String,
    pub context: Option<&'static str>,
    pub binding: KeyBinding,
}

fn window_chord(
    action: &'static str,
    chord: String,
    context: Option<&'static str>,
    make: impl FnOnce(&str) -> KeyBinding,
) -> WindowChordRow {
    let binding = make(&chord);
    WindowChordRow {
        action,
        chord,
        context,
        binding,
    }
}

/// Every chord this frontend registers with the platform keymap, as the ONE
/// source for both `cx.bind_keys` and the `list_keybindings` snapshot.
///
/// Two registries used to exist — the structural one in `ReactiveEngine` and
/// this keymap — and only the first was introspectable, so an agent obeying
/// "read a shortcut before you send it" concluded undo was unbound (dogfood
/// 2026-08-07). A chord added here is registered AND reported; it cannot go
/// missing from one side.
pub fn window_key_bindings() -> Vec<WindowChordRow> {
    #[cfg(target_os = "macos")]
    let (m, redo_chord) = ("cmd", "cmd-shift-z".to_string());
    #[cfg(not(target_os = "macos"))]
    let (m, redo_chord) = ("ctrl", "ctrl-y".to_string());

    let mut rows = vec![
        // Context-free undo/redo — see the `actions!(holon_gpui, ...)` comment
        // above for why `gpui_component::input::{Undo, Redo}` alone (context
        // "Input") can't cover the no-editor-focused case.
        window_chord("undo", format!("{m}-z"), None, |c| {
            KeyBinding::new(c, TriggerUndo, None)
        }),
        window_chord("redo", redo_chord, None, |c| {
            KeyBinding::new(c, TriggerRedo, None)
        }),
        // Quick-open / search — cmd-K (free chord; cmd-P is unbound too but
        // cmd-K matches the VS Code / Linear / Slack command-palette idiom).
        window_chord("open_search", format!("{m}-k"), None, |c| {
            KeyBinding::new(c, OpenSearch, None)
        }),
        // Open-blocks tab navigation (Increment 2).
        window_chord("cycle_tab_next", format!("{m}-]"), None, |c| {
            KeyBinding::new(c, CycleTabNext, None)
        }),
        window_chord("cycle_tab_prev", format!("{m}-["), None, |c| {
            KeyBinding::new(c, CycleTabPrev, None)
        }),
        window_chord("jump_to_tab_1", format!("{m}-1"), None, |c| {
            KeyBinding::new(c, JumpToTab1, None)
        }),
        window_chord("jump_to_tab_2", format!("{m}-2"), None, |c| {
            KeyBinding::new(c, JumpToTab2, None)
        }),
        window_chord("jump_to_tab_3", format!("{m}-3"), None, |c| {
            KeyBinding::new(c, JumpToTab3, None)
        }),
        window_chord("jump_to_tab_4", format!("{m}-4"), None, |c| {
            KeyBinding::new(c, JumpToTab4, None)
        }),
        window_chord("jump_to_tab_5", format!("{m}-5"), None, |c| {
            KeyBinding::new(c, JumpToTab5, None)
        }),
        window_chord("jump_to_tab_6", format!("{m}-6"), None, |c| {
            KeyBinding::new(c, JumpToTab6, None)
        }),
        window_chord("jump_to_tab_7", format!("{m}-7"), None, |c| {
            KeyBinding::new(c, JumpToTab7, None)
        }),
        window_chord("jump_to_tab_8", format!("{m}-8"), None, |c| {
            KeyBinding::new(c, JumpToTab8, None)
        }),
        window_chord("jump_to_tab_9", format!("{m}-9"), None, |c| {
            KeyBinding::new(c, JumpToTab9, None)
        }),
    ];
    // "Turn into page" — bound in the editor's "Input" context (same context
    // gpui_component binds Tab/Shift-Tab -> IndentInline/OutdentInline in), so
    // it only fires while a block editor is focused. `EditorView`'s per-row
    // `capture_action(&TurnIntoPage)` handles it for the focused block.
    rows.push(window_chord(
        "turn_into_page",
        format!("{m}-shift-p"),
        Some("Input"),
        |c| KeyBinding::new(c, TurnIntoPage, Some("Input")),
    ));
    rows
}

/// Publish the keymap registry into `DebugServices` so `list_keybindings` can
/// union it with the structural one. Chord strings are translated into the
/// `holon_api::Key` wire vocabulary here so a reported chord can be handed
/// straight back to `send_key_chord`; a segment that does not parse is a
/// programming error in [`window_key_bindings`], not user input.
fn publish_window_key_bindings(
    rows: &[WindowChordRow],
    debug: &Arc<holon_mcp::server::DebugServices>,
) {
    let bindings: Vec<holon_mcp::server::WindowKeyBinding> = rows
        .iter()
        .map(|row| {
            let keys: Vec<String> = row
                .chord
                .split('-')
                .map(|seg| {
                    seg.parse::<holon_api::Key>()
                        .unwrap_or_else(|e| {
                            panic!(
                                "window_key_bindings: chord {:?} for action {:?} has segment \
                                 {seg:?} outside the holon_api::Key vocabulary ({e}) — an agent \
                                 could not send it back",
                                row.chord, row.action
                            )
                        })
                        .to_string()
                })
                .collect();
            holon_mcp::server::WindowKeyBinding {
                action: row.action.to_string(),
                keys,
                context: row.context.map(str::to_string),
            }
        })
        .collect();
    debug.window_key_bindings.set(bindings).ok(); // ALLOW(ok): a second window reuses the first's identical registry
}

// ── AppModel: Entity-based reactive state ──────────────────────────────────

/// Reactive model backed by `ReactiveEngine`.
///
/// The root layout is watched via `engine.watch(root_uri)`. Sub-blocks
/// (block- and query-backed ReactiveShells) each have their own independent
/// streams. `rebuild()` is only called for the root — sub-blocks update
/// independently.
/// The toolbar gear's bounds id — the Settings modal's only entry point, so a
/// windowed test locates it by this name.
pub const SETTINGS_GEAR_ID: &str = "settings-gear";

/// The bounds id of the crash history's Copy button in the Settings modal.
pub const CRASH_HISTORY_COPY_ID: &str = "crash-history-copy";

/// The ceiling a `ModalHeight::FillAvailable` panel never grows past, so a
/// modal does not become a full-screen column on a tall display.
const MODAL_FILL_MAX_H: f32 = 900.0;

struct AppModel {
    session: Arc<FrontendSession>,
    engine: Arc<ReactiveEngine>,
    rt_handle: tokio::runtime::Handle,
    nav: NavigationState,
    bounds_registry: BoundsRegistry,
    /// The reactive root tree. LiveBlock nodes are placeholders.
    /// Wrapped in Arc so it can be shared with the InputRouter.
    root_vm: Arc<ReactiveViewModel>,
    /// The drawers of the resolved layout, read again when the layout changes:
    /// a drawing must not walk the rows of the page.
    drawers: Vec<(String, DrawerMode)>,
    shadow_ctx: RenderContext,
    show_settings: bool,
    /// The Settings section a remedy opened the modal at; drawn first.
    settings_section: Option<holon_conditions::SettingsSection>,
    show_widget_gallery: bool,
    /// Per-window share/accept UI state (modals, toasts, quarantines).
    share_ui: Entity<share_ui::ShareUiState>,
    /// Root-level ReactiveShell entities (sidebars, main panel), keyed by
    /// block_id.
    root_live_blocks: std::collections::HashMap<String, Entity<views::ReactiveShell>>,
    /// Handle to the root layout's ReactiveView, extracted from `root_vm` each
    /// time it's rebuilt. Used by the viewport observer to push container-query
    /// space updates into the root on window resize / keyboard toggle without
    /// triggering a full tree rebuild. Present iff the current root is a
    /// Reactive variant (i.e. a streaming container like `columns`).
    root_view: Option<Arc<holon_frontend::ReactiveView>>,
}

/// Extract the root `ReactiveView` from a `ReactiveViewModel`, if its top
/// node is a `Reactive` variant. Used to plumb viewport updates into the
/// root's `space` Mutable.
fn root_reactive_view(rvm: &ReactiveViewModel) -> Option<Arc<holon_frontend::ReactiveView>> {
    rvm.collection.clone()
}

/// Convert GPUI window dimensions into the frontend's `ViewportInfo`.
/// `size` is logical pixels; `scale` is the device pixel ratio.
fn viewport_info_from_window(
    size: gpui::Size<gpui::Pixels>,
    scale: f32,
) -> holon_frontend::reactive::ViewportInfo {
    holon_frontend::reactive::ViewportInfo {
        width_px: f32::from(size.width),
        height_px: f32::from(size.height),
        scale_factor: scale,
    }
}

/// Convert a `ViewportInfo` to the `AvailableSpace` the root ReactiveView
/// uses to kick off its container-query cascade.
fn viewport_to_available_space(
    info: holon_frontend::reactive::ViewportInfo,
) -> holon_frontend::AvailableSpace {
    holon_frontend::AvailableSpace {
        width_px: info.width_px,
        height_px: info.height_px,
        width_physical_px: info.width_px * info.scale_factor,
        height_physical_px: info.height_px * info.scale_factor,
        scale_factor: info.scale_factor,
    }
}

impl AppModel {
    /// Re-read the root layout's current state and reconcile Entity instances.
    fn rebuild(&mut self, cx: &mut gpui::Context<Self>) {
        let root_uri = holon_api::root_layout_block_uri();
        self.root_vm = Arc::new(self.engine.snapshot_reactive(&root_uri));
        self.shadow_ctx = RenderContext::default();

        self.root_view = root_reactive_view(&self.root_vm);
        // Re-seed the root's container-query allocation from the current
        // viewport. On first call this is a no-op (viewport is None); on
        // subsequent rebuilds (e.g. after a data-driven root signal fire)
        // this keeps the new root in sync with the user's current window.
        if let (Some(view), Some(vp)) = (&self.root_view, self.engine.ui_state().viewport()) {
            view.set_space(Some(viewport_to_available_space(vp)));
        }

        self.reconcile_root_live_blocks(cx);

        self.drawers = resolved_view_model(&self.root_vm, &self.engine, &self.root_live_blocks, cx)
            .collect_drawers();
        self.nav.set_root(self.root_vm.clone());
    }

    /// Close every OPEN overlay-mode drawer (the phone left/right sidebars).
    /// Shrink-mode (desktop) sidebars are left alone — keeping them open after
    /// navigation is the correct desktop UX. Gated on [`DrawerMode::Overlay`],
    /// NOT `cfg(feature = "mobile")`, so a narrow desktop window (which also
    /// gets overlay drawers via `if_space`) behaves identically. Returns true
    /// iff at least one drawer was closed.
    fn close_overlay_drawers(&mut self) -> bool {
        let mut closed = false;
        for (bid, mode) in &self.drawers {
            if matches!(mode, DrawerMode::Overlay) && self.session.drawer_open(bid, *mode) {
                self.session.set_widget_open(bid, false);
                closed = true;
            }
        }
        closed
    }

    /// Re-point this window's root view at a *different* SUT — a fresh
    /// `session` + `engine` — without re-opening the GPUI window. Used by the
    /// windowed capture-minimizer (`RebindHandle`) to reuse one live window
    /// across many ddmin candidates instead of one process per candidate.
    ///
    /// Drops the per-block `ReactiveShell` entities (their `watch_live`
    /// subscriptions are bound to the *old* engine) and rebuilds the whole root
    /// from the new engine via [`AppModel::rebuild`], which recreates them
    /// against `engine`'s `watch_live` and re-resolves the view model. The
    /// caller must `apply_viewport` + `cx.notify` afterwards (it holds the
    /// `Window`); see [`RebindHandle::rebind`].
    fn rebind(
        &mut self,
        session: Arc<FrontendSession>,
        engine: Arc<ReactiveEngine>,
        viewport: holon_frontend::reactive::ViewportInfo,
        cx: &mut gpui::Context<Self>,
    ) {
        self.session = session;
        self.engine = engine;
        // Seed the new engine's viewport *before* the snapshot so the root
        // `if_space(...)` picks the correct breakpoint on the first rebuilt
        // frame — otherwise the first paint lands on the narrow (overlay)
        // branch and the sidebar overlaps the main panel until the next fire.
        self.engine.ui_state().set_viewport(viewport);
        // Entities (LiveBlockView/ReactiveShell) carry subscriptions to the old
        // engine — drop them so `rebuild` re-creates them against the new one.
        self.root_live_blocks.clear();
        self.rebuild(cx);
    }

    /// Push a fresh viewport into `UiState` and the root ReactiveView.
    ///
    /// This is the single entry point for all viewport-change events:
    /// window resize on desktop, keyboard show/hide on mobile, orientation
    /// change, split-screen. It does NOT trigger a tree rebuild — instead
    /// it pushes new values into reactive signals, and the flat driver's
    /// space-reactive subscription rebuilds only the subtrees whose
    /// computed space actually changed.
    fn apply_viewport(&self, info: holon_frontend::reactive::ViewportInfo) {
        self.engine.ui_state().set_viewport(info);
        if let Some(view) = &self.root_view {
            view.set_space(Some(viewport_to_available_space(info)));
        }
    }

    /// Walk the root reactive tree to find LiveBlock nodes and create/GC their
    /// entities.
    fn reconcile_root_live_blocks(&mut self, cx: &mut gpui::Context<Self>) {
        let mut needed = std::collections::HashSet::new();
        collect_root_live_blocks(&self.root_vm, &mut needed);

        for block_id in &needed {
            if !self.root_live_blocks.contains_key(block_id) {
                // block_id string from LiveBlock nodes in the root ViewModel
                // tree ALLOW(entity_uri_from_raw): block_id from LiveBlock
                // nodes (boundary)
                let uri = holon_api::EntityUri::from_raw(block_id);
                let services: Arc<dyn BuilderServices> = self.engine.clone();
                let live_block = services.watch_live(&uri, services.clone());
                let render_ctx = RenderContext::default();
                let nav = self.nav.clone();
                let b = self.bounds_registry.clone();
                let bid = block_id.clone();
                let ancestors = entity_view_registry::LiveBlockAncestors::new();
                let entity = cx.new(|cx| {
                    views::ReactiveShell::new_for_block(
                        bid,
                        render_ctx,
                        services,
                        live_block,
                        nav,
                        b,
                        ancestors,
                        // Root-layout live_blocks ARE the panels — `columns`
                        // hands each one a definite-height slot.
                        views::reactive_shell::ShellPlacement::Panel,
                        cx,
                    )
                });
                self.root_live_blocks.insert(block_id.clone(), entity);
            }
        }

        let stale: Vec<String> = self
            .root_live_blocks
            .keys()
            .filter(|k| !needed.contains(k.as_str()))
            .cloned()
            .collect();
        for k in &stale {
            self.root_live_blocks.remove(k);
        }
    }
}

/// Resolve the root reactive tree into a static ViewModel, bottom-up.
///
/// Each LiveBlock is resolved by reading its LiveBlockView entity's current
/// reactive tree and resolving it recursively. Falls back to get_block_data
/// for blocks whose view hasn't rendered yet.
fn resolved_view_model(
    root_vm: &ReactiveViewModel,
    engine: &ReactiveEngine,
    root_live_blocks: &std::collections::HashMap<String, Entity<views::ReactiveShell>>,
    cx: &App,
) -> ViewModel {
    let services: &dyn BuilderServices = engine;
    root_vm.snapshot_resolved(&|block_id| resolve_block(block_id, root_live_blocks, services, cx))
}

/// Resolve a single live_block by reading its LiveBlockView's reactive tree.
/// Recurses for nested live_blocks via snapshot_resolved.
fn resolve_block(
    block_id: &holon_api::EntityUri,
    root_live_blocks: &std::collections::HashMap<String, Entity<views::ReactiveShell>>,
    services: &dyn BuilderServices,
    cx: &App,
) -> ViewModel {
    let key = block_id.to_string();
    if let Some(entity) = root_live_blocks.get(&key) {
        return entity.read(cx).resolve_snapshot(cx);
    }
    let (render_expr, data_rows) = services.get_block_data(block_id);
    holon_frontend::interpret_pure(&render_expr, &data_rows, services).snapshot()
}

/// Walk a reactive tree to collect all LiveBlock block_ids at any depth.
/// Stops at LiveBlock nodes (they manage their own subtrees).
fn collect_root_live_blocks(node: &ReactiveViewModel, ids: &mut std::collections::HashSet<String>) {
    if node.widget_name().as_deref() == Some("live_block") {
        if let Some(block_id) = node.prop_str("block_id") {
            ids.insert(block_id.to_string());
        }
    } else {
        views::reactive_shell::for_each_child(node, |child| collect_root_live_blocks(child, ids));
    }
}

/// The window's page container: the flex column that stacks the single chrome
/// row (the title row) above the content wrapper.
///
/// `.flex()` is load-bearing. gpui defaults `display` to `Block` and
/// `flex_col()` sets only the direction, so without it the bars and the
/// content wrapper stack as block boxes: the wrapper's `flex_1` goes inert
/// while its `size_full` still claims the FULL window height, starting below
/// the chrome. Every panel's scroll viewport is then taller than the space it
/// occupies and its last rows sit permanently below the window edge —
/// bugfunnel `2026-08-18-left-sidebar-tail-unreachable-at-scroll-max`.
///
/// Windowed fixtures build their page through this same function
/// (`ReactiveFixtureView::with_page_chrome`), so a regression here is visible
/// to them instead of being modelled — and re-modelled wrongly — per test.
pub fn page_container() -> gpui::Div {
    div().size_full().flex().flex_col()
}

/// Height of the window's single chrome row, in logical px. The whole top
/// chrome — hamburger, page trail, tab count, toolbar — lives in this one row,
/// and the tab list anchors just below it.
pub const TITLE_ROW_HEIGHT: f32 = 38.0;

/// Bounds-tracked id of that row, so a window test can assert what does and
/// does not sit on top of it.
pub const TITLE_ROW_ID: &str = "title-row";

/// Side of a title-row control on a phone: a thumb-sized target. The phone
/// row is one target tall and has no padding or gaps, so the page trail gets
/// every px the controls leave.
pub const PHONE_TOUCH_TARGET_PX: f32 = 40.0;

/// Bounds-tracked id of the page trail in the title row.
pub const TITLE_BREADCRUMB_ID: &str = "title-breadcrumb";

/// Bounds-tracked id of the "⋯" button that holds the title row's rarer
/// controls on a phone.
pub const TITLE_OVERFLOW_ID: &str = "title-overflow";

// ── Layers over the page ───────────────────────────────────────────────────

/// Puts a layer, such as Settings or search, over the whole page. No touch,
/// click or wheel of its area reaches what is behind it. `bottom` keeps its
/// fields above an open keyboard.
fn over_page(layer: AnyElement, bottom: f32) -> Div {
    div()
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .occlude()
        // A layer is placed absolutely, so it does not see a padding here.
        .child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .w_full()
                .bottom(px(bottom))
                .child(layer),
        )
}

/// What can lie over the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Layer {
    /// A sidebar that floats over the page, by the id of its block.
    Sidebar(String),
    TitleMenu,
    TabList,
    Settings,
    Gallery,
    Search,
    Share,
    AcceptTicket,
    Quarantine,
}

// The focused element gets it when a layer comes over it.
actions!(holon_gpui, [CloseLinePopup]);

/// An open layer, and who gets the focus when it is gone. `below` is `None`
/// when nothing had the focus, or when the layer left the focus where it was.
struct Cover {
    layer: Layer,
    below: Option<WeakFocusHandle>,
    /// What in the layer takes the focus.
    inside: Option<WeakFocusHandle>,
}

/// The open layers of a window, in the order in which they came.
#[derive(Default)]
struct Covers {
    layers: Vec<Cover>,
    /// How often a covered line had to give the focus back.
    given_back: usize,
}

#[derive(Default)]
struct CoversOfWindows(std::collections::HashMap<WindowId, Covers>);

impl Global for CoversOfWindows {}

fn covers<'a>(window: &Window, cx: &'a mut App) -> &'a mut Covers {
    let id = window.window_handle().window_id();
    cx.default_global::<CoversOfWindows>()
        .0
        .entry(id)
        .or_default()
}

/// Remembers the focus before `layer` takes it, and closes the popup of the
/// line. A layer that moves the focus before its first frame calls this first.
pub(crate) fn cover(layer: Layer, window: &mut Window, cx: &mut App) {
    if covers(window, cx).layers.iter().any(|c| c.layer == layer) {
        return;
    }
    let below = window.focused(cx).map(|focused| focused.downgrade());
    if below.is_some() {
        window.dispatch_action(Box::new(CloseLinePopup), cx);
    }
    covers(window, cx).layers.push(Cover {
        layer,
        below,
        inside: None,
    });
}

/// Focuses the editor of the line with the cursor, and gives it the focus again
/// when what lies over it is gone: the page can make the line anew at any time.
/// Under a sidebar it has the focus at once, because the line can stand in the
/// sidebar itself; under any other layer it waits.
pub(crate) fn focus_line_editor(editor: &FocusHandle, window: &mut Window, cx: &mut App) {
    for cover in &mut covers(window, cx).layers {
        cover.below = Some(editor.downgrade());
        if !matches!(cover.layer, Layer::Sidebar(_)) {
            return;
        }
    }
    if !editor.is_focused(window) {
        window.focus(editor, cx);
    }
}

/// A line is painted with the focus, whoever gave it. Under a layer other than
/// a sidebar it waits, and the layer on top takes the focus: a key is only
/// dispatched after the paint, so no letter reaches a covered line.
pub(crate) fn line_has_focus(editor: &FocusHandle, window: &mut Window, cx: &mut App) {
    let covers = covers(window, cx);
    let Some(lowest) = covers
        .layers
        .iter_mut()
        .find(|c| !matches!(c.layer, Layer::Sidebar(_)))
    else {
        return;
    };
    lowest.below = Some(editor.downgrade());
    covers.given_back += 1;
    let inside = covers
        .layers
        .iter()
        .rev()
        .find_map(|c| c.inside.as_ref()?.upgrade());
    match inside {
        Some(inside) => window.focus(&inside, cx),
        None => window.blur(cx),
    }
    window.defer(cx, |window, _| window.refresh());
}

/// Moves the focus with the layers that opened and closed since the last frame.
/// `open` names each open layer and what in it takes the focus.
fn follow_layers(open: Vec<(Layer, Option<FocusHandle>)>, window: &mut Window, cx: &mut App) {
    loop {
        let covers = &mut covers(window, cx).layers;
        let gone = |c: &Cover| !open.iter().any(|(layer, _)| *layer == c.layer);
        let Some(at) = covers.iter().position(gone) else {
            break;
        };
        let gone = covers.remove(at);
        match covers.get_mut(at) {
            Some(above) => above.below = gone.below,
            None => give_focus_back(gone, window, cx),
        }
    }
    for (layer, inside) in open {
        let covers_now = &covers(window, cx).layers;
        if !covers_now.iter().any(|c| c.layer == layer) {
            let over_a_layer = covers_now
                .iter()
                .any(|c| !matches!(c.layer, Layer::Sidebar(_)));
            match &inside {
                Some(inside) => {
                    cover(layer.clone(), window, cx);
                    window.focus(inside, cx);
                }
                None if over_a_layer => covers(window, cx).layers.push(Cover {
                    layer: layer.clone(),
                    below: None,
                    inside: None,
                }),
                None => {
                    cover(layer.clone(), window, cx);
                    window.blur(cx);
                }
            }
        }
        let covers = &mut covers(window, cx).layers;
        let cover = covers.iter_mut().find(|c| c.layer == layer);
        cover.expect("an open layer is in the list").inside = inside.map(|i| i.downgrade());
    }
}

fn give_focus_back(gone: Cover, window: &mut Window, cx: &mut App) {
    let Some(below) = gone.below else {
        // A hidden field keeps the focus, and with it the keyboard.
        if gone
            .inside
            .and_then(|inside| inside.upgrade())
            .is_some_and(|inside| inside.contains_focused(window, cx))
        {
            window.blur(cx);
        }
        return;
    };
    match below.upgrade() {
        Some(below) => window.focus(&below, cx),
        None => {
            tracing::info!("what had the focus under the closed layer is gone: nothing gets it");
            window.blur(cx);
        }
    }
}

// ── Modal overlay helpers ──────────────────────────────────────────────────

fn interpret_and_render(
    render_expr: &holon_api::render_types::RenderExpr,
    rows: Vec<std::sync::Arc<std::collections::HashMap<String, holon_api::Value>>>,
    gpui_ctx: &GpuiRenderContext,
) -> impl IntoElement {
    let ctx = gpui_ctx.ctx.with_data_rows(rows);
    let rvm = gpui_ctx.services().interpret(render_expr, &ctx);
    let inner_ctx = gpui_ctx.with_gpui(|window, cx| {
        GpuiRenderContext::new(
            ctx,
            gpui_ctx.services.clone(),
            gpui_ctx.bounds_registry.clone(),
            // The CALLER's scope, not a fresh one: a `live_query` inside this
            // expression caches its `ReactiveShell` here, and a scope built per
            // render would rebuild that shell — and its watch — every frame, so
            // nothing it later learns could ever reach the screen.
            gpui_ctx.local.clone(),
            gpui_ctx.nav.clone(),
            window,
            cx,
        )
        .with_shell_placement(gpui_ctx.placement)
    });
    render::builders::render(&rvm, &inner_ctx)
}

/// How tall a modal's panel may become.
///
/// The Settings modal stacks two lists that grow independently — the
/// preferences form, then the integrations table — and the panel scrolls
/// (`settings_integrations_last_row_toggle_windowed` pins that the wheel
/// reaches the bottom rows). A fixed cap therefore does not make the lower
/// list unreachable; it decides how much of it is there on the FIRST paint,
/// which is the state a reader opens the modal into and the one the windowed
/// rungs judge. At 720px the panel's lower edge fell at y=810 in a 900px
/// window, room for the preferences form, the section's heading and its
/// next-launch notice, and about one table row — so the ICS connector's one
/// added preference field (`holon-frontend/src/preferences.rs`, the
/// `ics.calendar_url` field) left the integrations table with a single row's
/// top sliver above the fold, and every rung that needs two rows or a click on
/// the second one went red with no fault reported anywhere.
///
/// A surface whose content length is fixed takes `Capped`: it must not stretch
/// over a tall desktop window merely because the window is tall.
#[derive(Clone, Copy)]
enum ModalHeight {
    /// As tall as the window allows, up to a comfortable ceiling.
    FillAvailable,
    /// No taller than this many pixels.
    Capped(f32),
}

#[allow(clippy::too_many_arguments)]
fn modal_overlay(
    id: &str,
    title: &str,
    content: impl IntoElement,
    height: ModalHeight,
    panel_bg: Hsla,
    border_color: Hsla,
    model: Entity<AppModel>,
    field: fn(&mut AppModel) -> &mut bool,
) -> Stateful<Div> {
    let overlay_bg = gpui::rgba(0x00000088);
    div()
        .id(SharedString::from(format!("{id}-overlay")))
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .bg(overlay_bg)
        .flex()
        .items_center()
        .justify_center()
        // Inset so the panel keeps a margin on narrow (phone) viewports; the
        // panel is `w_full` capped at 640px, so this padding is what stops it
        // from touching the screen edges on mobile.
        .p(px(16.0))
        .child({
            let panel = div()
                .id(SharedString::from(format!("{id}-panel")))
                .w_full()
                .max_w(px(640.0));
            match height {
                ModalHeight::FillAvailable => panel.h_full().max_h(px(MODAL_FILL_MAX_H)),
                ModalHeight::Capped(h) => panel.max_h(px(h)),
            }
            .overflow_y_scroll()
            .bg(panel_bg)
            .rounded(px(12.0))
            .border_1()
            .border_color(border_color)
            .shadow_lg()
            .p(px(24.0))
            .flex_col()
            .gap_1()
            .on_mouse_down_out({
                let model = model.clone();
                move |_, _window, cx| {
                    model.update(cx, |m, cx| {
                        *field(m) = false;
                        cx.notify();
                    });
                }
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .pb_3()
                    .mb_2()
                    .border_b_1()
                    .border_color(border_color)
                    .child(
                        div()
                            .text_size(px(18.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(title.to_string()),
                    )
                    .child({
                        let model = model.clone();
                        div()
                            .id(SharedString::from(format!("{id}-close")))
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .rounded(px(4.0))
                            .hover(|s| s.bg(gpui::rgba(0xffffff18)))
                            .child("✕")
                            .on_click(move |_, _, cx| {
                                model.update(cx, |m, cx| {
                                    *field(m) = false;
                                    cx.notify();
                                });
                            })
                    }),
            )
            .child(content)
        })
}

// ── Vault load: what the window shows before the layout seed lands ────────

/// Where the boot's default-layout seed stands, read from the boot ledger.
/// The seed runs after the org initial scan, so until it ends there is no
/// `block:root-layout` to render.
#[derive(Debug, Clone, PartialEq, Eq)]
enum VaultLoad {
    Loading,
    Failed(String),
    Loaded,
}

impl VaultLoad {
    fn of(session: &FrontendSession) -> Self {
        use holon_frontend::platform::BootStep;
        let report = session.boot_report();
        if report
            .in_background()
            .contains(&BootStep::SeedDefaultLayout)
        {
            return Self::Loading;
        }
        match report
            .failed()
            .into_iter()
            .find(|(step, _)| *step == BootStep::SeedDefaultLayout)
        {
            Some((_, why)) => Self::Failed(why),
            None => Self::Loaded,
        }
    }
}

const VAULT_LOAD_ID: &str = "vault-load-status";

/// Stands in for the root layout until the seed lands, or says why it never
/// will.
fn render_vault_load(load: &VaultLoad, bounds: &BoundsRegistry, cx: &App) -> impl IntoElement {
    use gpui_component::theme::ActiveTheme;
    let colors = cx.theme().colors;
    let (widget_type, message, color) = match load {
        VaultLoad::Loading => (
            "vault_loading",
            "Loading vault…".to_string(),
            colors.muted_foreground,
        ),
        VaultLoad::Failed(why) => (
            "vault_load_failed",
            format!("The vault could not be loaded: {why}"),
            colors.danger,
        ),
        VaultLoad::Loaded => unreachable!("a loaded vault renders its layout"),
    };
    crate::geometry::TransparentTracker::new(
        VAULT_LOAD_ID.to_string(),
        widget_type,
        bounds.clone(),
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .p_4()
            .text_color(color)
            .child(message.clone())
            .into_any_element(),
    )
    .with_displayed_text(message)
}

/// Repaint the window each time a background boot step ends, so the vault-load
/// placeholder gives way to the layout, or to the error, without user input.
fn spawn_boot_report_pump(
    app_model: Entity<AppModel>,
    session: Arc<FrontendSession>,
    wh: AnyWindowHandle,
    cx: &mut App,
) {
    let ended = session.boot_report().background_step_ended();
    cx.spawn(async move |cx| {
        use futures_signals::signal::SignalExt;
        ended
            .for_each(move |_| {
                let _ = cx.update_window(wh, |_, _, cx| {
                    app_model.update(cx, |m, cx| {
                        // Stale pumps (prior rebinds) no-op once the window
                        // is bound to a different session.
                        if !Arc::ptr_eq(&m.session, &session) {
                            return;
                        }
                        cx.notify();
                    });
                });
                async {}
            })
            .await;
    })
    .detach();
}

// ── HolonApp: GPUI view ────────────────────────────────────────────────────

/// Publishes the UI watermark; in debug builds also draws a frame that shows
/// it.
///
/// The frame is only for windowed tests that settle on the render epoch. It
/// notifies the root view, which re-renders the whole window on every engine
/// seq, so release builds leave it out.
///
/// A bridge for data up to the sampled seq was woken before the sample, but
/// may still be queued behind this task, or re-queued after a poll it was in:
/// one yield lets every such bridge apply its diff first.
fn spawn_epoch_relay(
    watermark: Arc<holon_frontend::render_epoch::UiWatermark>,
    cx: &mut Context<HolonApp>,
) {
    cx.spawn(async move |this, cx| {
        loop {
            let changed = watermark.changed();
            let reached = watermark
                .sample()
                .expect("the query engine reports its routed seq");
            if watermark.publish(reached)
                && cfg!(debug_assertions)
                && this.update(cx, |_, cx| cx.notify()).is_err()
            {
                return;
            }
            changed.await;
        }
    })
    .detach();
}

pub struct HolonApp {
    pub session: Arc<FrontendSession>,
    pub rt_handle: tokio::runtime::Handle,
    app_model: Entity<AppModel>,
    nav: NavigationState,
    pub bounds_registry: BoundsRegistry,
    /// Sampled at the start of each render pass: the engine seq the pass shows.
    ui_watermark: Arc<holon_frontend::render_epoch::UiWatermark>,
    /// Persistent entity cache for the root render (survives across frames).
    entity_cache: entity_view_registry::EntityCache,
    /// Top safe area inset in logical pixels (status bar on mobile, 0 on
    /// desktop).
    pub safe_area_top: f32,
    /// Bottom safe area inset in logical pixels (home indicator on mobile, 0 on
    /// desktop). This is the TOTAL unusable bottom strip — nav bar and gesture
    /// area included, and on Android the open IME too — which is what the page
    /// container must pad by.
    pub safe_area_bottom: f32,
    /// Height of the soft keyboard alone, in logical pixels; `0.0` when it is
    /// down. Separate from `safe_area_bottom` because that is never zero on a
    /// real phone, so it cannot answer "is the keyboard up".
    pub keyboard_height: f32,
    /// Share/accept UI state. Shared with `AppModel.share_ui` — lives here too
    /// so the render pass can build overlays without a double-read through
    /// `app_model.read(cx).share_ui.read(cx)`.
    pub share_ui: Entity<share_ui::ShareUiState>,
    /// User-facing search modal (quick-open + full-text content), cmd-K.
    pub search_ui: Entity<search_ui::SearchUiState>,
    /// The Settings modal's Devices section; kept while the modal is closed so
    /// a live offer's invite survives a reopen.
    pairing_ui: Entity<pairing_ui::PairingUiState>,
    /// Page-ancestor breadcrumb for the current view.
    pub breadcrumb: Entity<breadcrumb::BreadcrumbState>,
    /// Focus + main-VIEW generation the breadcrumb was resolved for; a change
    /// in either re-resolves it. The view generation, not the nav one: a tab
    /// switch or Back moves the view root without a page change, and the bar
    /// must follow it. The outer `None` means NEVER RESOLVED, which is not the
    /// same state as `Some((None, _))` — resolved while nothing was focused.
    /// Collapsing the two makes the first frame (no focus yet, latch empty)
    /// compare equal, so the bar never resolves at all.
    /// The third element is the user-placement counter, which is what tells a
    /// click on the already-seated row (same id, same view) from the seating
    /// that put the caret there.
    last_breadcrumb_key: Option<(Option<holon_api::EntityUri>, u64, u64)>,
    /// Open tabs for the MAIN region: the title row's count button and the
    /// list it opens.
    pub tab_strip: Entity<tab_strip::TabStripState>,
    /// Focus + main-VIEW generation the open tabs were resolved for; a change
    /// in either re-resolves them. The generation half carries `activate`,
    /// `close` and `new_tab`, which move no focus.
    ///
    /// Same never-resolved-vs-resolved-to-nothing distinction as
    /// [`Self::last_breadcrumb_key`]: without it a restart with tabs already
    /// open draws no count until the user's first click.
    last_tab_strip_focus: Option<(Option<holon_api::EntityUri>, u64)>,
    /// Live-oracle violations (debug builds): mirrors the global
    /// `holon_oracles` status; rendered as an impossible-to-miss top banner.
    #[cfg(debug_assertions)]
    pub oracle_ui: Entity<oracles_ui::OracleUiState>,
    /// Name of the theme currently applied to the `gpui_component` global.
    /// Compared against the session's selected theme on every render so a
    /// theme change (settings dropdown, or any other path) re-applies live.
    applied_theme: String,
    /// Last-observed `UiState::main_nav_generation`. When it advances, a page
    /// navigation landed in the main region — the main panel's scroll is reset
    /// to the top so the new page opens above the fold (LogSeq parity, dogfood
    /// #5 row 146). Same-page block clicks move `focused_block` but NOT this
    /// counter, so they leave the scroll position untouched.
    last_main_nav_gen: u64,
    /// Whether the phone title row's "⋯" menu is open.
    title_overflow_open: bool,
}

impl Render for HolonApp {
    #[tracing::instrument(
        level = "debug",
        skip_all,
        name = "frontend.render",
        fields(component = "root")
    )]
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.bounds_registry.begin_pass(self.ui_watermark.current());
        #[cfg(any(target_os = "ios", target_os = "android"))]
        {
            self.safe_area_top = crate::mobile::safe_area_top_px();
            self.safe_area_bottom = crate::mobile::safe_area_bottom_px();
            self.keyboard_height = crate::mobile::keyboard_height_px();
        }
        // Republished rather than read from the platform inside the dock, so a
        // windowed test can drive the bar through the same field.
        cx.set_global(crate::render::builders::KeyboardHeight(
            self.keyboard_height,
        ));
        // Live theme application. The gpui_component `Theme` global is seeded
        // once at launch; the settings dropdown only persists the pref and
        // calls `window.refresh()`. Re-apply here whenever the selected theme
        // differs from what's applied, so a theme switch repaints immediately
        // (and the correct theme is applied on the first frame). Must run
        // before `cx.theme()` is read below.
        let desired_theme = self
            .session
            .ui_settings()
            .theme
            .clone()
            .unwrap_or_else(|| "holonLight".to_string());
        if desired_theme != self.applied_theme {
            apply_holon_theme(&self.session, cx);
            // A cached view does not see that the colours changed.
            window.defer(cx, |window, _| window.refresh());
            #[cfg(target_os = "android")]
            {
                let background = load_theme_def(&self.session).colors.background;
                let icons = holon_frontend::theme::status_bar_icons(background);
                if let Err(e) = crate::mobile::apply_status_bar(background, icons) {
                    tracing::error!(theme = %desired_theme, "status bar not themed: {e:#}");
                }
            }
            self.applied_theme = desired_theme;
        }
        // Reset main-panel scroll to the top when a page navigation lands in
        // the main region (LogSeq parity, dogfood #5 row 146).
        // `main_nav_generation` advances only on
        // `navigation.focus`(region=main)/`go_home`, NOT on same-page block
        // clicks, so mid-page editing keeps its scroll offset.
        let main_nav_gen = self
            .app_model
            .read(cx)
            .engine
            .ui_state()
            .main_nav_generation();
        if main_nav_gen != self.last_main_nav_gen {
            self.last_main_nav_gen = main_nav_gen;
            if let Some(main_panel) = self
                .app_model
                .read(cx)
                .root_live_blocks
                .get("block:default-main-panel")
                .cloned()
            {
                scroll_reactive_shell_tree_to_top(&main_panel, cx);
            }
        }
        // Re-resolve the page-ancestor breadcrumb whenever the focused block or
        // the Main view root moves: the bar shows the path of what the user is
        // looking at, not only of a block they have the caret in.
        {
            let ui = self.app_model.read(cx).engine.ui_state();
            let key = (
                ui.focused_block(),
                ui.main_view_generation(),
                ui.user_caret_generation(),
            );
            if self.last_breadcrumb_key.as_ref() != Some(&key) {
                // A caret the USER moved owns the bar. Navigation seats the
                // caret on the destination's first row without the user asking,
                // so a bare id diff would hand the bar to that row the moment
                // you arrive; the user-placement counter is what separates the
                // two (and it ticks even for a click on the seated row).
                let (caret_moved, view_moved) = match &self.last_breadcrumb_key {
                    Some((_, last_view, last_caret)) => (last_caret != &key.2, last_view != &key.1),
                    None => (key.0.is_some(), true),
                };
                let last_view_root = self.breadcrumb.read(cx).view_root.clone();
                self.last_breadcrumb_key = Some(key.clone());
                let generation = self.breadcrumb.update(cx, |s, _| {
                    s.error = None;
                    s.generation = s.generation.wrapping_add(1);
                    s.generation
                });
                let session = self.session.clone();
                let rt_handle = self.rt_handle.clone();
                let state = self.breadcrumb.clone();
                let wh = window.window_handle();
                let async_cx = cx.to_async();
                breadcrumb::resolve_breadcrumb(
                    holon_frontend::row_origin::Caret::from_focus(key.0.as_ref()),
                    caret_moved,
                    view_moved,
                    last_view_root,
                    generation,
                    session,
                    rt_handle,
                    state,
                    wh,
                    &async_cx,
                    self.ui_watermark.clone(),
                    self.ui_watermark.register_check("breadcrumb read", || true),
                );
            }
        }
        // Re-resolve the open tabs when the focused block changes OR the main
        // view generation moves. The generation half is what catches the ops
        // that never touch focus — `activate`, `close`, `new_tab` — and the
        // count button is now the only thing telling the user how many tabs
        // they have, so a count that lags those ops is a wrong number on
        // screen, not merely a missing chip.
        {
            let key = {
                let ui = self.app_model.read(cx).engine.ui_state();
                (ui.focused_block(), ui.main_view_generation())
            };
            // A read dropped while a tab write was in flight asks to be
            // retried once that write completes.
            let recheck = self.tab_strip.read(cx).needs_recheck;
            if self.last_tab_strip_focus.as_ref() != Some(&key) || recheck {
                self.last_tab_strip_focus = Some(key);
                if recheck {
                    self.tab_strip.update(cx, |s, _| s.needs_recheck = false);
                }
                let generation = self.tab_strip.update(cx, |s, _| {
                    // Only a READ error is this read's to answer for; a refused
                    // WRITE outlives it (see `tab_strip::TabError`).
                    if matches!(s.error, Some(tab_strip::TabError::Read(_))) {
                        s.error = None;
                    }
                    s.reads_issued += 1;
                    s.generation = s.generation.wrapping_add(1);
                    s.generation
                });
                let session = self.session.clone();
                let rt_handle = self.rt_handle.clone();
                let state = self.tab_strip.clone();
                let wh = window.window_handle();
                let async_cx = cx.to_async();
                let owed = self.ui_watermark.register_check("tab strip read", || true);
                tab_strip::resolve_tab_strip(
                    generation, session, rt_handle, state, wh, &async_cx, owed,
                );
            }
        }
        let (drawers, shadow_ctx, services, show_settings, settings_section, show_widget_gallery) = {
            let model = self.app_model.read(cx);
            let services: Arc<dyn BuilderServices> = model.engine.clone();
            (
                model.drawers.clone(),
                model.shadow_ctx.clone(),
                services,
                model.show_settings,
                model.settings_section,
                model.show_widget_gallery,
            )
        };

        // Editor reconciliation is now handled by each LiveBlockView in its
        // render(). Shadow index is built in the signal callback.

        let local = {
            let root_refs = self.app_model.read(cx).root_live_blocks.clone();
            let l = LocalEntityScope::new().with_cache(self.entity_cache.clone());
            // Pre-populate the entity cache with root live_block entities.
            // This way the live_block builder finds them in get_or_create and
            // doesn't call watch_live + cx.new() during the render pass.
            for (bid, entity) in &root_refs {
                let key = crate::entity_view_registry::CacheKey::LiveBlock(bid.clone());
                l.entity_cache
                    .write()
                    .unwrap()
                    .entry(key)
                    .or_insert_with(|| entity.clone().into_any());
            }
            l
        };
        let gpui_ctx = GpuiRenderContext::new(
            shadow_ctx,
            services.clone(),
            self.bounds_registry.clone(),
            local,
            self.nav.clone(),
            window,
            cx,
        );
        // Render from the reactive tree — dispatches on widget_name()
        let vault_load = VaultLoad::of(&self.app_model.read(cx).session);
        let root = if vault_load != VaultLoad::Loaded {
            render_vault_load(&vault_load, &self.bounds_registry, cx).into_any_element()
        } else {
            let model = self.app_model.read(cx);
            #[cfg(feature = "hot-reload")]
            {
                subsecond::call(|| render::builders::render(&model.root_vm, &gpui_ctx))
            }
            #[cfg(not(feature = "hot-reload"))]
            {
                render::builders::render(&model.root_vm, &gpui_ctx)
            }
        };

        let theme = {
            use gpui_component::theme::ActiveTheme;
            cx.theme().colors
        };
        let glass = self.session.ui_settings().glass_background.unwrap_or(false);
        let bg = if glass {
            gpui::Hsla {
                a: 0.7,
                ..theme.background
            }
        } else {
            theme.background
        };

        // Root window fill. A flat single color reads as dull; instead paint a
        // very subtle top→bottom luminance sweep DERIVED from the active
        // theme's background token (hue/saturation preserved, so it tracks
        // light and dark themes and any accent tint automatically). The spread
        // is tiny (`BG_GRADIENT_LIGHTNESS_SPREAD`) — a hint of depth, never
        // enough to change text contrast. Glass mode keeps its flat translucent
        // fill.
        let page_background: gpui::Background = if glass {
            bg.into()
        } else {
            let base = theme.background;
            let hi = gpui::Hsla {
                l: (base.l + BG_GRADIENT_LIGHTNESS_SPREAD).min(1.0),
                ..base
            };
            let lo = gpui::Hsla {
                l: (base.l - BG_GRADIENT_LIGHTNESS_SPREAD).max(0.0),
                ..base
            };
            gpui::linear_gradient(
                160.0,
                gpui::linear_color_stop(hi, 0.0),
                gpui::linear_color_stop(lo, 1.0),
            )
        };
        let text = theme.foreground;

        // The toggle needs the mode of a drawer: it reads the same mode-aware
        // default open state the drawer renders with.
        let left_drawer = drawers.first().cloned();
        let right_drawer = if drawers.len() > 1 {
            drawers.last().cloned()
        } else {
            None
        };
        let border_color = theme.border;

        let settings_overlay = if show_settings {
            let (render_expr, rows) = self.session.preferences_render_data();
            let content = interpret_and_render(&render_expr, rows, &gpui_ctx);
            let build_stamp = div()
                .pt_3()
                .mt_2()
                .text_size(px(11.0))
                .text_color(theme.muted_foreground)
                .child(concat!(
                    "Build ",
                    env!("HOLON_BUILD_TIME"),
                    " · ",
                    env!("HOLON_BUILD_SHA")
                ));
            // Integrations are layout data. This modal is the CONTROL surface —
            // every bundled provider with a switch — while the seeded sidebar
            // lists the enabled ones; both render the same entity profile
            // (`holon_app::integrations_section`).
            let integrations = match holon_api::render_dsl::parse_render_dsl(
                &holon_app::integrations_section::settings_section_src(),
            ) {
                Ok(expr) => interpret_and_render(&expr, vec![], &gpui_ctx).into_any_element(),
                // The section source is a compile-time constant in this
                // workspace, so a parse failure is our own bug — say which, in
                // the modal, rather than dropping the whole surface.
                Err(e) => div()
                    .text_size(px(11.0))
                    .text_color(theme.danger)
                    .child(format!(
                        "Integrations section could not be built — this is a build defect, not an \
                         empty list: {e}"
                    ))
                    .into_any_element(),
            };
            let integrations_block = div()
                .flex()
                .flex_col()
                .pt(px(12.0))
                .mt(px(12.0))
                .border_t_1()
                .border_color(border_color)
                .child(integrations);
            // Read from the record files on every frame the modal is open, so
            // it shows the records while the engine is down.
            let history = holon_frontend::crash_history::CrashHistory::of_this_process();
            let history_text = history.to_text();
            let copy = crate::geometry::tracked(
                CRASH_HISTORY_COPY_ID,
                div()
                    .id(CRASH_HISTORY_COPY_ID)
                    .cursor_pointer()
                    .underline()
                    .text_size(px(12.0))
                    .child("Copy")
                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                            history_text.clone(),
                        ));
                    })
                    .into_any_element(),
                &self.bounds_registry,
                "crash_history_copy",
                None,
                true,
                Some(std::sync::Arc::from("Copy")),
            );
            let crash_history = match holon_frontend::crash_history::render_expr() {
                Ok(expr) => {
                    interpret_and_render(&expr, history.rows(), &gpui_ctx).into_any_element()
                }
                Err(e) => div()
                    .text_size(px(11.0))
                    .text_color(theme.danger)
                    .child(format!(
                        "Crash history section could not be built — this is a build defect, not \
                         an empty history: {e}"
                    ))
                    .into_any_element(),
            };
            let crash_history_block = div()
                .flex()
                .flex_col()
                .pt(px(12.0))
                .mt(px(12.0))
                .border_t_1()
                .border_color(border_color)
                .child(div().flex().flex_row().justify_end().child(copy))
                .child(crash_history);
            let devices_block = pairing_ui::render_devices_section(
                &self.pairing_ui,
                &self.bounds_registry,
                border_color,
                theme.danger,
                window,
                cx,
            );
            let mut sections = vec![
                (None, content.into_any_element()),
                (
                    Some(holon_conditions::SettingsSection::Integrations),
                    integrations_block.into_any_element(),
                ),
                (
                    Some(holon_conditions::SettingsSection::CrashHistory),
                    crash_history_block.into_any_element(),
                ),
                (
                    Some(holon_conditions::SettingsSection::Devices),
                    devices_block,
                ),
            ];
            if let Some(at) = sections
                .iter()
                .position(|(section, _)| section.is_some() && *section == settings_section)
            {
                let opened = sections.remove(at);
                sections.insert(0, opened);
            }
            let content = div()
                .flex_col()
                .children(sections.into_iter().map(|(_, section)| section))
                .child(build_stamp);
            Some(modal_overlay(
                "settings",
                "Settings",
                content,
                // Two independently growing lists: the table must not be
                // pushed out of the panel by the preferences form above it.
                ModalHeight::FillAvailable,
                bg,
                border_color,
                self.app_model.clone(),
                |m| &mut m.show_settings,
            ))
        } else {
            None
        };

        let gallery_overlay = if show_widget_gallery {
            let (render_expr, rows) = self.session.widget_gallery_render_data();
            let content = interpret_and_render(&render_expr, rows, &gpui_ctx);
            Some(modal_overlay(
                "gallery",
                "Widget Gallery",
                content,
                ModalHeight::Capped(720.0),
                bg,
                border_color,
                self.app_model.clone(),
                |m| &mut m.show_widget_gallery,
            ))
        } else {
            None
        };

        let phone = holon_api::perspective::is_phone_width(
            self.app_model
                .read(cx)
                .engine
                .ui_state()
                .viewport()
                .expect("the window seeds the engine viewport before its first render")
                .width_px,
        );
        let title_row_height = if phone {
            PHONE_TOUCH_TARGET_PX
        } else {
            TITLE_ROW_HEIGHT
        };

        let traffic_light_pad = if cfg!(target_os = "macos") && !cfg!(feature = "mobile") {
            px(80.0)
        } else if phone {
            px(0.0)
        } else {
            px(12.0)
        };

        let left_model = self.app_model.clone();
        let right_model = self.app_model.clone();
        let settings_model = self.app_model.clone();
        let settings_pairing = self.pairing_ui.clone();
        let gallery_model = self.app_model.clone();
        let search_ui_for_btn = self.search_ui.clone();

        let search_theme = search_ui::SearchTheme {
            bg,
            border: border_color,
            fg: text,
            muted_fg: theme.muted_foreground,
            selected_bg: theme.accent,
            selected_fg: theme.accent_foreground,
            selected_muted_fg: rgba8_to_hsla(holon_frontend::theme::muted_on_selection(
                geometry::hsla_to_rgba8(theme.accent),
            )),
        };

        // The trail IS the title: it names the page the user is on, which the
        // fixed word "Holon" never did.
        let title_trail = breadcrumb::render_breadcrumb_inline(
            self.breadcrumb.read(cx),
            services.clone(),
            search_theme,
            &self.bounds_registry,
        )
        .map(|trail| {
            crate::geometry::TransparentTracker::new(
                TITLE_BREADCRUMB_ID.to_string(),
                "title_breadcrumb",
                self.bounds_registry.clone(),
                trail,
            )
        });
        let (tab_label, tab_alert) = tab_strip::tab_count_label(self.tab_strip.read(cx));

        // The titlebar drawer buttons drive the SAME flip production's drawer
        // handle runs (`finalize_sidebar_resize`), so the gesture cannot drift
        // from it.
        let left_drawer_services = services.clone();
        let right_drawer_services = services.clone();

        // Each control's action is shared by its desktop button and its phone
        // menu entry, so the two cannot drift apart.
        type Action = std::rc::Rc<dyn Fn(&mut Window, &mut App)>;
        let toggle_right: Action = std::rc::Rc::new(move |_, cx| {
            if let Some((ref bid, mode)) = right_drawer {
                right_model.update(cx, |m, cx| {
                    right_drawer_services.toggle_drawer(bid, mode);
                    m.rebuild(cx);
                    cx.notify();
                });
            }
        });
        let toggle_gallery: Action = std::rc::Rc::new(move |_, cx| {
            gallery_model.update(cx, |m, cx| {
                m.show_widget_gallery = !m.show_widget_gallery;
                cx.notify();
            });
        });
        let share_state = self.share_ui.clone();
        let toggle_accept: Action = std::rc::Rc::new(move |_, cx| {
            share_state.update(cx, |s, cx| {
                if s.show_accept_modal {
                    s.close_accept();
                } else {
                    s.open_accept();
                }
                cx.emit(share_ui::NotifyShareUi);
                cx.notify();
            });
        });
        let toggle_inspector: Action = std::rc::Rc::new(|window, cx| {
            #[cfg(debug_assertions)]
            window.toggle_inspector(cx);
            #[cfg(not(debug_assertions))]
            {
                let _ = (window, cx);
            }
        });
        let tap = |action: &Action| {
            let action = action.clone();
            move |_: &MouseDownEvent, window: &mut Window, cx: &mut App| action(window, cx)
        };

        let icon_button = |id: &'static str| {
            let button = div()
                .id(id)
                .flex_none()
                .cursor_pointer()
                .text_size(px(15.0))
                .rounded(px(4.0))
                .hover(|s| s.bg(gpui::rgba(0x00000010)));
            if phone {
                button
                    .min_w(px(PHONE_TOUCH_TARGET_PX))
                    .h(px(PHONE_TOUCH_TARGET_PX))
                    .flex()
                    .items_center()
                    .justify_center()
            } else {
                button.px(px(6.0)).py(px(4.0))
            }
        };
        let registry = self.bounds_registry.clone();
        let tracked = move |id: &'static str, text: &str, el: Stateful<Div>| {
            crate::geometry::TransparentTracker::new(
                id.to_string(),
                "title_control",
                registry.clone(),
                el.into_any_element(),
            )
            .with_displayed_text(text.to_string())
        };

        let sidebar_toggle = tracked(
            "sidebar-toggle",
            "☰",
            icon_button("sidebar-toggle").child("☰").on_mouse_down(
                MouseButton::Left,
                move |_, _, cx| {
                    if let Some((ref bid, mode)) = left_drawer {
                        left_model.update(cx, |m, cx| {
                            left_drawer_services.toggle_drawer(bid, mode);
                            m.rebuild(cx);
                            cx.notify();
                        });
                    }
                },
            ),
        );
        let search_button = tracked(
            "search-open",
            icon("🔎"),
            icon_button("search-open").child(icon("🔎")).on_mouse_down(
                MouseButton::Left,
                move |_, window, cx| {
                    search_ui_for_btn.update(cx, |s, cx| {
                        s.open(window, cx);
                        cx.emit(search_ui::NotifySearchUi);
                        cx.notify();
                    });
                },
            ),
        );
        // Bounds-tracked: the Settings modal has no command and no keybinding,
        // so this rect is the only way a window test reaches anything the
        // modal paints.
        let settings_button = crate::geometry::TransparentTracker::new(
            SETTINGS_GEAR_ID.to_string(),
            "settings_gear",
            self.bounds_registry.clone(),
            icon_button("settings-gear")
                .child("⚙")
                .on_mouse_down(MouseButton::Left, move |_, _window, cx| {
                    let opened = settings_model.update(cx, |m, cx| {
                        m.show_settings = !m.show_settings;
                        m.settings_section = None;
                        cx.notify();
                        m.show_settings
                    });
                    if opened {
                        settings_pairing.update(cx, |s, cx| s.look_for_ready_copy(cx));
                    }
                })
                .into_any_element(),
        )
        .with_displayed_text("⚙");

        let right_group = div().flex().flex_none().items_center();
        let right_group = if phone {
            // A failed or overdue tab read shows on the closed menu's button.
            let overflow_label = match tab_alert {
                Some(_) => format!("⋯ {tab_label}"),
                None => "⋯".to_string(),
            };
            let this = cx.entity();
            right_group
                .child(search_button)
                .child(settings_button)
                .child(tracked(
                    TITLE_OVERFLOW_ID,
                    &overflow_label,
                    icon_button(TITLE_OVERFLOW_ID)
                        .when_some(tab_alert, |b, color| b.text_color(color))
                        .child(overflow_label.clone())
                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                            this.update(cx, |app, cx| {
                                app.title_overflow_open = !app.title_overflow_open;
                                cx.notify();
                            });
                        }),
                ))
        } else {
            right_group
                .gap(px(4.0))
                .child(tab_strip::render_tab_count_button(
                    self.tab_strip.read(cx),
                    self.tab_strip.clone(),
                    self.bounds_registry.clone(),
                    search_theme,
                ))
                .child(tracked(
                    "right-sidebar-toggle",
                    "◧",
                    icon_button("right-sidebar-toggle")
                        .child("◧")
                        .on_mouse_down(MouseButton::Left, tap(&toggle_right)),
                ))
                .child(search_button)
                .child(settings_button)
                // Widget Gallery is a dev tool — demoted off the toolbar
                // outside debug builds (matches the Inspector's gating).
                .when(cfg!(debug_assertions), |this| {
                    this.child(tracked(
                        "gallery-toggle",
                        icon("🎨"),
                        icon_button("gallery-toggle")
                            .child(icon("🎨"))
                            .on_mouse_down(MouseButton::Left, tap(&toggle_gallery)),
                    ))
                })
                .child(tracked(
                    "accept-ticket-toggle",
                    icon("🔗"),
                    icon_button("accept-ticket-toggle")
                        .child(icon("🔗"))
                        .on_mouse_down(MouseButton::Left, tap(&toggle_accept)),
                ))
                .when(
                    cfg!(all(debug_assertions, not(feature = "mobile"))),
                    |this| {
                        // 🐞 not 🔎 — the magnifier opens the user search
                        // modal; this is the debug inspector.
                        this.child(tracked(
                            "inspector-toggle",
                            icon("🐞"),
                            icon_button("inspector-toggle")
                                .child(icon("🐞"))
                                .on_mouse_down(MouseButton::Left, tap(&toggle_inspector)),
                        ))
                    },
                )
        };

        let title_bar = div()
            .id("title-bar")
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .h(px(title_row_height))
            .pl(traffic_light_pad)
            .when(!phone, |row| row.pr(px(16.0)))
            .border_b_1()
            .border_color(border_color)
            .on_mouse_down(MouseButton::Left, |ev, window, _cx| {
                if ev.click_count == 2 {
                    window.zoom_window();
                }
            })
            .on_mouse_move(|ev, window, _cx| {
                if ev.dragging() {
                    window.start_window_move();
                }
            })
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .when(!phone, |group| group.gap(px(12.0)))
                    .child(sidebar_toggle)
                    .children(title_trail),
            )
            .child(right_group);

        // The phone row's "⋯" menu: each control the row has no room for,
        // under a text label, since a touch screen has no hover tooltip.
        let title_menu = (phone && self.title_overflow_open).then(|| {
            let this = cx.entity();
            let close = move |cx: &mut App| {
                this.update(cx, |app, cx| {
                    app.title_overflow_open = false;
                    cx.notify();
                })
            };
            let tab_strip_entity = self.tab_strip.clone();
            let open_tab_list: Action = std::rc::Rc::new(move |_, cx| {
                tab_strip::set_list_open(&tab_strip_entity, true, cx)
            });
            let mut entries: Vec<(&'static str, String, Option<Hsla>, Action)> = vec![
                (
                    tab_strip::TAB_COUNT_BUTTON_ID,
                    format!("Open tabs {tab_label}"),
                    tab_alert,
                    open_tab_list,
                ),
                (
                    "right-sidebar-toggle",
                    "Right sidebar".into(),
                    None,
                    toggle_right,
                ),
                (
                    "accept-ticket-toggle",
                    "Accept a share ticket".into(),
                    None,
                    toggle_accept,
                ),
            ];
            if cfg!(debug_assertions) {
                entries.push((
                    "gallery-toggle",
                    "Widget gallery".into(),
                    None,
                    toggle_gallery,
                ));
            }
            if cfg!(all(debug_assertions, not(feature = "mobile"))) {
                entries.push((
                    "inspector-toggle",
                    "Inspector".into(),
                    None,
                    toggle_inspector,
                ));
            }
            let mut panel = div()
                .id("title-overflow-menu")
                .absolute()
                .top(px(self.safe_area_top + title_row_height))
                .right_0()
                .min_w(px(220.0))
                .bg(bg)
                .border_1()
                .border_color(border_color)
                .rounded(px(8.0))
                .shadow_lg()
                .flex()
                .flex_col()
                .text_size(px(15.0))
                .text_color(text);
            for (id, label, alert, action) in entries {
                let close = close.clone();
                panel = panel.child(tracked(
                    id,
                    &label,
                    div()
                        .id(id)
                        .h(px(PHONE_TOUCH_TARGET_PX))
                        .px(px(12.0))
                        .flex()
                        .items_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(gpui::rgba(0x00000010)))
                        .when_some(alert, |entry, color| entry.text_color(color))
                        .child(label.clone())
                        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                            cx.stop_propagation();
                            close(cx);
                            action(window, cx);
                        }),
                ));
            }
            div()
                .id("title-overflow-backdrop")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .on_mouse_down(MouseButton::Left, move |_, _, cx| close(cx))
                .child(panel)
        });

        // Page-level chord pump. Cross-block navigation (MoveUp/MoveDown
        // across editor boundaries) and the mouse-up focus mirror live
        // inside `EditorView` (`views/editor_view.rs::handle_cross_block_nav`,
        // `InputEvent::Focus`). The page-level handler below only fires
        // for chords that aren't consumed by an inner editor.
        let content = {
            let nav = self.nav.clone();
            let (session, rt_handle, watermark) = {
                let m = self.app_model.read(cx);
                (
                    m.session.clone(),
                    m.rt_handle.clone(),
                    m.engine.ui_watermark().clone(),
                )
            };
            // Window-registry chords bypass `dispatch_intent`; they journal
            // themselves so a reply can tell "ran" from "nothing ran".
            let journal = self.app_model.read(cx).engine.ui_state().dispatch_journal();
            let reseed = self
                .app_model
                .read(cx)
                .engine
                .ui_state()
                .authority_reseed_handle();
            let window_handle = window.window_handle();
            div()
                .size_full()
                .flex_1()
                .flex()
                .flex_col()
                .overflow_hidden()
                // Engine-level undo/redo. Two action types land here:
                // `gpui_component::input::{Undo, Redo}` resolve while an
                // editor has focus (their "Input"-context binding); our own
                // `TriggerUndo`/`TriggerRedo` (bound with `context: None` in
                // `launch_holon_window_impl`) resolve everywhere else. Both
                // are captured here — top-down, before `InputState`'s own
                // bubble-phase local-text-undo handler — and `stop_propagation`d
                // so the engine op is the only thing that runs; the editor's
                // own undo/redo history is not a substrate we want to diverge
                // from the engine's operation-log undo stack.
                .capture_action({
                    let session = session.clone();
                    let rt_handle = rt_handle.clone();
                    let watermark = watermark.clone();
                    let share_ui = self.share_ui.clone();
                    let journal = journal.clone();
                    let reseed = reseed.clone();
                    move |_: &gpui_component::input::Undo, _window, cx: &mut App| {
                        let async_cx = cx.to_async();
                        share_ui::dispatch_undo(
                            session.clone(),
                            rt_handle.clone(),
                            watermark.clone(),
                            share_ui.clone(),
                            window_handle,
                            journal.clone(),
                            reseed.clone(),
                            &async_cx,
                        );
                        cx.stop_propagation();
                    }
                })
                .capture_action({
                    let session = session.clone();
                    let rt_handle = rt_handle.clone();
                    let watermark = watermark.clone();
                    let share_ui = self.share_ui.clone();
                    let journal = journal.clone();
                    let reseed = reseed.clone();
                    move |_: &gpui_component::input::Redo, _window, cx: &mut App| {
                        let async_cx = cx.to_async();
                        share_ui::dispatch_redo(
                            session.clone(),
                            rt_handle.clone(),
                            watermark.clone(),
                            share_ui.clone(),
                            window_handle,
                            journal.clone(),
                            reseed.clone(),
                            &async_cx,
                        );
                        cx.stop_propagation();
                    }
                })
                .capture_action({
                    let session = session.clone();
                    let rt_handle = rt_handle.clone();
                    let watermark = watermark.clone();
                    let share_ui = self.share_ui.clone();
                    let journal = journal.clone();
                    let reseed = reseed.clone();
                    move |_: &TriggerUndo, _window, cx: &mut App| {
                        let async_cx = cx.to_async();
                        share_ui::dispatch_undo(
                            session.clone(),
                            rt_handle.clone(),
                            watermark.clone(),
                            share_ui.clone(),
                            window_handle,
                            journal.clone(),
                            reseed.clone(),
                            &async_cx,
                        );
                        cx.stop_propagation();
                    }
                })
                .capture_action({
                    let session = session.clone();
                    let rt_handle = rt_handle.clone();
                    let watermark = watermark.clone();
                    let share_ui = self.share_ui.clone();
                    let journal = journal.clone();
                    let reseed = reseed.clone();
                    move |_: &TriggerRedo, _window, cx: &mut App| {
                        let async_cx = cx.to_async();
                        share_ui::dispatch_redo(
                            session.clone(),
                            rt_handle.clone(),
                            watermark.clone(),
                            share_ui.clone(),
                            window_handle,
                            journal.clone(),
                            reseed.clone(),
                            &async_cx,
                        );
                        cx.stop_propagation();
                    }
                })
                .on_key_down({
                    let nav = nav.clone();
                    let services: Arc<dyn BuilderServices> = self.app_model.read(cx).engine.clone();
                    move |event: &gpui::KeyDownEvent, _window, cx: &mut App| {
                        let keys = keystroke_to_keys(&event.keystroke);
                        if keys.is_empty() {
                            return;
                        }
                        // The page-level chord pump targets the
                        // last-focused block — `EditorView::InputEvent::Focus`
                        // mirrors GPUI focus into `services.focused_block()`,
                        // so this is the source of truth without scanning
                        // any registry.
                        let Some(focused_uri) = services.focused_block() else {
                            tracing::debug!("[on_key_down] No focused editor for keys: {keys:?}");
                            return;
                        };
                        let input = WidgetInput::KeyChord { keys: keys.clone() };
                        let action = nav.bubble_input(&focused_uri, &input);
                        tracing::debug!(
                            "[on_key_down] keys={keys:?} focused={focused_uri} action={action:?}"
                        );
                        if let Some(InputAction::ExecuteOperation {
                            entity_name,
                            operation,
                            entity_id,
                        }) = action
                        {
                            let mut params = std::collections::HashMap::new();
                            params.insert(
                                "id".into(),
                                holon_api::Value::String(entity_id.to_string()),
                            );
                            services.dispatch_intent(
                                holon_frontend::operations::OperationIntent::new(
                                    EntityName::new(entity_name),
                                    operation.name,
                                    params,
                                ),
                            );
                            cx.stop_propagation();
                        }
                    }
                })
                .child(root)
        };

        // The open tabs are reached through the title row's count button, which
        // opens this list — so the chrome above the content is ONE row however
        // many tabs are open.
        //
        // The anchor includes `safe_area_top`: the list is positioned against
        // the page's BORDER box, which starts at the window's top edge, so the
        // inset the page pads the title row down by has to be added back here.
        // Measured under a 40px inset by `the_tab_list_hangs_under_the_title_
        // row_beneath_a_notch`, which is what stops this from being counted
        // twice or not at all.
        let tab_list = tab_strip::render_tab_list(
            self.tab_strip.read(cx),
            self.tab_strip.clone(),
            services.clone(),
            self.bounds_registry.clone(),
            search_theme,
            self.safe_area_top + title_row_height + 4.0,
        );

        let overlay_theme = share_ui::OverlayTheme {
            bg,
            border: border_color,
            fg: text,
            muted_fg: theme.muted_foreground,
        };

        let deferred_reimport_bar = share_ui::render_deferred_reimport_bar(
            self.share_ui.read(cx),
            self.session.clone(),
            self.rt_handle.clone(),
            self.app_model.read(cx).engine.ui_watermark().clone(),
            self.share_ui.clone(),
            window.window_handle(),
            &cx.to_async(),
            self.bounds_registry.clone(),
            overlay_theme,
        );

        let device_key_bar = share_ui::render_device_key_bar(
            self.share_ui.read(cx),
            self.session.clone(),
            self.rt_handle.clone(),
            self.app_model.read(cx).engine.ui_watermark().clone(),
            self.share_ui.clone(),
            window.window_handle(),
            &cx.to_async(),
            self.bounds_registry.clone(),
            overlay_theme,
        );

        let mut page = page_container()
            .bg(page_background)
            .text_color(text)
            .pt(px(self.safe_area_top))
            .pb(px(self.safe_area_bottom))
            .child(crate::geometry::TransparentTracker::new(
                TITLE_ROW_ID.to_string(),
                "title_row",
                self.bounds_registry.clone(),
                title_bar.into_any_element(),
            ));
        if deferred_reimport_bar.is_some() || device_key_bar.is_some() {
            // Capped and scrolled so a tall banner never pushes another
            // banner's text or controls out of a phone window.
            page = page.child(crate::geometry::TransparentTracker::new(
                share_ui::BANNER_COLUMN.to_string(),
                "banner_column",
                self.bounds_registry.clone(),
                div()
                    .id(share_ui::BANNER_COLUMN)
                    .flex_none()
                    .flex()
                    .flex_col()
                    .max_h(gpui::relative(0.4))
                    .overflow_y_scroll()
                    .children(deferred_reimport_bar.map(|b| div().flex_none().child(b)))
                    .children(device_key_bar.map(|b| div().flex_none().child(b)))
                    .into_any_element(),
            ));
        }
        page = page.child(content);

        // The layers over the page, the lowest first.
        let mut layers: Vec<AnyElement> = Vec::new();
        let (title_menu_open, tab_list_open) = (title_menu.is_some(), tab_list.is_some());
        layers.extend(title_menu.map(IntoElement::into_any_element));
        layers.extend(tab_list);
        layers.extend(settings_overlay.map(IntoElement::into_any_element));
        layers.extend(gallery_overlay.map(IntoElement::into_any_element));
        // User search modal (quick-open + full-text content), cmd-K / 🔎.
        layers.extend(
            search_ui::render_search_overlay(
                self.search_ui.read(cx),
                self.search_ui.clone(),
                services.clone(),
                self.bounds_registry.clone(),
                search_theme,
            )
            .map(IntoElement::into_any_element),
        );

        // Share/accept/quarantine modals and toast stack. These live in a
        // separate Entity so async tokio events (degraded bus, ticket
        // responses) can update UI without going through the reactive
        // engine, and the main app's subscribe(share_ui) triggers re-render.
        {
            let share_state_entity = self.share_ui.clone();
            let engine = self.app_model.read(cx).engine.clone();
            let async_cx = cx.to_async();
            let wh = window.window_handle();
            let pending_store = cx
                .try_global::<share_ui::PendingWritesGlobal>()
                .map(|g| g.0.clone());
            let share_state_read = self.share_ui.read(cx);
            let (panels, notices) = share_ui::render_overlays(
                share_state_read,
                share_state_entity,
                self.session.clone(),
                engine,
                self.rt_handle.clone(),
                wh,
                async_cx,
                pending_store,
                self.bounds_registry.clone(),
                overlay_theme,
                f32::from(window.viewport_size().width),
                f32::from(window.viewport_size().height),
            );
            layers.extend(panels);
            let share = self.share_ui.read(cx);
            let share_layers = [
                (
                    Layer::Share,
                    share.share_modal.is_some() || share.share_error.is_some(),
                ),
                (Layer::AcceptTicket, share.show_accept_modal),
                (Layer::Quarantine, !share.quarantines.is_empty()),
            ];
            let search = self.search_ui.read(cx);
            let search_input = search.open.then(|| search.input.read(cx).focus_handle(cx));
            let mut open: Vec<(Layer, Option<FocusHandle>)> = drawers
                .iter()
                .filter(|(block, mode)| {
                    matches!(mode, holon_frontend::view_model::DrawerMode::Overlay)
                        && services.drawer_open(block, *mode)
                })
                .map(|(block, _)| (Layer::Sidebar(block.clone()), None))
                .collect();
            open.extend(title_menu_open.then_some((Layer::TitleMenu, None)));
            open.extend(tab_list_open.then_some((Layer::TabList, None)));
            open.extend(show_settings.then(|| {
                (
                    Layer::Settings,
                    Some(self.pairing_ui.read(cx).section_focus()),
                )
            }));
            open.extend(show_widget_gallery.then_some((Layer::Gallery, None)));
            open.extend(search_input.map(|input| (Layer::Search, Some(input))));
            open.extend(
                share_layers
                    .into_iter()
                    .filter(|(_, open)| *open)
                    .map(|(layer, _)| (layer, None)),
            );
            follow_layers(open, window, cx);
            let bottom = if self.keyboard_height > 0.0 {
                self.safe_area_bottom
            } else {
                0.0
            };
            page = page
                .children(layers.into_iter().map(|layer| over_page(layer, bottom)))
                .children(notices);
        }

        // Full-window capture surface for an in-progress sidebar drag-resize.
        // Present ONLY while the handle is held (drag global active) so it
        // never intercepts normal input; it tracks the cursor beyond the 12px
        // grip and finalizes on release (persist width, or toggle if it was a
        // plain click). Mounted here so it sits above the content it resizes.
        if cx
            .try_global::<crate::render::builders::SidebarResizeState>()
            .is_some_and(|s| s.active.is_some())
        {
            let move_services = services.clone();
            let up_services = services.clone();
            page = page.child(
                div()
                    .id("sidebar-resize-capture")
                    .absolute()
                    .inset_0()
                    .size_full()
                    .cursor_col_resize()
                    .on_mouse_move(move |ev, window, cx| {
                        if ev.dragging() {
                            let cursor_x = f32::from(ev.position.x);
                            let viewport_width = f32::from(window.viewport_size().width);
                            if crate::render::builders::drag_sidebar_to(
                                &*move_services,
                                cursor_x,
                                viewport_width,
                                cx,
                            ) {
                                window.refresh();
                            }
                        }
                    })
                    .on_mouse_up(MouseButton::Left, move |_, window, cx| {
                        crate::render::builders::finalize_sidebar_resize(&*up_services, window, cx);
                    }),
            );
        }

        // Live-oracle violation banner (debug builds) — rendered LAST so it
        // sits on top of everything: a violation must be impossible to miss.
        #[cfg(debug_assertions)]
        {
            let oracle_state_read = self.oracle_ui.read(cx);
            if let Some(banner) = oracles_ui::render_banner(
                oracle_state_read,
                self.oracle_ui.clone(),
                self.bounds_registry.clone(),
            ) {
                page = page.child(banner);
            }
        }

        page.into_any_element()
    }
}

/// Launch a Holon window with a pre-created `ReactiveEngine`.
///
/// The engine is shared with the MCP server so `describe_ui` returns real data.
pub fn launch_holon_window_with_engine(
    session: Arc<FrontendSession>,
    engine: Arc<ReactiveEngine>,
    debug: Arc<holon_mcp::server::DebugServices>,
    degraded_bus: Arc<holon_conditions::ConditionBus>,
    rt_handle: tokio::runtime::Handle,
    cx: &mut App,
) -> BoundsRegistry {
    launch_holon_window_with_engine_and_share(
        session,
        engine,
        debug,
        None,
        degraded_bus,
        rt_handle,
        cx,
    )
}

/// Variant of `launch_holon_window_with_engine` that also wires the subtree
/// SHARE actions. `share_backend` is resolved from the DI injector at
/// top-level (see `main.rs`) and is `None` when the `iroh-sync` feature is
/// disabled — it gates the share context menu only. `degraded_bus` is
/// required and NOT optional: the disclosure bridge must exist in every
/// consolidator mode.
pub fn launch_holon_window_with_engine_and_share(
    session: Arc<FrontendSession>,
    engine: Arc<ReactiveEngine>,
    debug: Arc<holon_mcp::server::DebugServices>,
    share_backend: Option<Arc<holon_loro::loro_share_backend::LoroShareBackend>>,
    degraded_bus: Arc<holon_conditions::ConditionBus>,
    rt_handle: tokio::runtime::Handle,
    cx: &mut App,
) -> BoundsRegistry {
    let bounds_registry = BoundsRegistry::new();
    let mut nav = NavigationState::with_input_router(debug.input_router.clone());
    nav.set_navigation_debug(debug.navigation_state.clone());
    launch_holon_window_impl(
        session,
        engine,
        Some(debug),
        share_backend,
        Some(degraded_bus),
        rt_handle,
        nav,
        bounds_registry.clone(),
        None,
        None,
        cx,
    );
    bounds_registry
}

/// Launch a Holon window with a pre-created `ReactiveEngine` and
/// `BoundsRegistry`.
///
/// Used by the GPUI PBT test: reuses the PBT's DI-resolved ReactiveEngine so
/// all watch_ui tasks and CDC subscriptions share the same tokio runtime.
/// Launch a GPUI window with a custom title (used by PBT to avoid xcap
/// capturing the real Holon window when both are open).
// Renders from many independently-owned pieces of view state; grouping them
// is a view refactor, not a lint fix.
#[allow(clippy::too_many_arguments)]
pub fn launch_holon_window_with_title(
    session: Arc<FrontendSession>,
    engine: Arc<ReactiveEngine>,
    rt_handle: tokio::runtime::Handle,
    nav: NavigationState,
    bounds_registry: BoundsRegistry,
    debug: Option<Arc<holon_mcp::server::DebugServices>>,
    title: &str,
    cx: &mut App,
) {
    launch_holon_window_impl(
        session,
        engine,
        debug,
        None,
        None,
        rt_handle,
        nav,
        bounds_registry,
        Some(title.to_string()),
        None,
        cx,
    );
}

/// Shared cell holding the window's *currently bound* engine. The interaction
/// pump reads it per command so scroll-into-view targets the rebound engine,
/// not the one captured when the window opened. [`RebindHandle::rebind`] writes
/// it.
type LiveEngine = std::sync::Arc<std::sync::RwLock<Arc<ReactiveEngine>>>;

/// A handle to a live Holon window whose root view can be *re-pointed* at a
/// different SUT (`session` + `engine`) without re-opening the window. Returned
/// by [`launch_holon_window_rebindable`]; used by the windowed
/// capture-minimizer to reuse one window across many ddmin candidates instead
/// of one process each.
pub struct RebindHandle {
    window: AnyWindowHandle,
    app_model: Entity<AppModel>,
    /// `HolonApp`'s persistent render cache. Its panel `ReactiveShell`s are
    /// keyed by *static* panel ids, so the render's `or_insert_with` would
    /// keep the previous engine's shells; rebind clears it so fresh shells
    /// are built.
    entity_cache: entity_view_registry::EntityCache,
    /// The live-engine cell the interaction pump reads (see [`LiveEngine`]).
    live_engine: LiveEngine,
    /// The quick-open modal's state, so a caller can read the effect the
    /// `open_search` chord produces. `None` if the window never built one.
    search_ui: Option<Entity<search_ui::SearchUiState>>,
    /// The root view. The window's own root is a `gpui_component::Root`
    /// wrapping an `AnyView`, so this is the only way back to the fields
    /// `HolonApp` owns — the safe-area insets in particular. `None` if the
    /// window never built one.
    holon_app: Option<Entity<HolonApp>>,
}

impl RebindHandle {
    pub fn window(&self) -> AnyWindowHandle {
        self.window
    }

    /// How many tabs the open-tabs strip is currently DRAWING for the Main
    /// region. This is the resolved UI state, not the `navigation_history`
    /// table behind it — the two disagree whenever the strip has not been
    /// re-resolved since the tabs changed. `None` if the window never built a
    /// root view.
    pub fn drawn_tab_count(&self, cx: &App) -> Option<usize> {
        let view = self.holon_app.as_ref()?;
        Some(view.read(cx).tab_strip.read(cx).tabs.len())
    }

    /// How many segments the title row's page trail is currently DRAWING.
    /// Zero means it renders nothing at all. `None` if the window never built a
    /// root view.
    pub fn drawn_breadcrumb_segments(&self, cx: &App) -> Option<usize> {
        let view = self.holon_app.as_ref()?;
        Some(view.read(cx).breadcrumb.read(cx).segments.len())
    }

    /// The panel's lists as the window holds them: the panel shell's
    /// top-level collections, then each nested `live_query` shell's, as
    /// (engine watcher key, item entity ids) read from the live
    /// `ReactiveView`s. Empty if the panel shell is not rendered.
    pub fn live_panel_lists(
        &self,
        region: holon_api::Region,
        cx: &App,
    ) -> Vec<(holon_api::EntityUri, Vec<holon_api::EntityUri>)> {
        let panel_id = match region {
            holon_api::Region::LeftSidebar => "block:default-left-sidebar",
            holon_api::Region::Main => "block:default-main-panel",
            holon_api::Region::RightSidebar => "block:default-right-sidebar",
        };
        let mut lists = Vec::new();
        let panel_key = entity_view_registry::CacheKey::LiveBlock(panel_id.to_string());
        let Some(panel) = cached_shell(&self.entity_cache, &panel_key) else {
            return lists;
        };
        let mut pending = vec![panel];
        while let Some(shell) = pending.pop() {
            let shell = shell.read(cx);
            let tree = shell
                .current_tree()
                .expect("a panel or live_query shell is a block-mode shell");
            let watcher = holon_api::EntityUri::parse(
                shell.block_id().expect("a block-mode shell has a block id"),
            )
            .expect("a shell's block id is an engine watcher key");
            let mut items = Vec::new();
            user_driver::collect_collection_item_ids(tree, &mut items);
            lists.push((watcher, items));
            // A nested live_query shell lives in the cache of the shell that
            // renders it.
            let cache = shell.entity_cache_clone();
            let mut nested = Vec::new();
            collect_live_query_shell_keys(tree, &mut nested);
            for key in nested {
                pending.push(cached_shell(&cache, &key).unwrap_or_else(|| {
                    panic!("{key:?}: a live_query node of a rendered shell has no shell")
                }));
            }
        }
        lists
    }

    /// The block whose trail the title row is showing. `None` if the
    /// window never built a root view, or the bar has resolved nothing.
    pub fn breadcrumb_block(&self, cx: &App) -> Option<holon_api::EntityUri> {
        self.holon_app
            .as_ref()?
            .read(cx)
            .breadcrumb
            .read(cx)
            .block_id
            .clone()
    }

    /// The Main view root the breadcrumb's last resolution read.
    #[cfg(feature = "pbt")]
    pub fn breadcrumb_view_root(&self, cx: &App) -> Option<holon_api::EntityUri> {
        self.holon_app
            .as_ref()?
            .read(cx)
            .breadcrumb
            .read(cx)
            .view_root
            .clone()
    }

    /// Set the bottom safe-area inset — the padding an open soft keyboard adds
    /// to the page container, shrinking the box every panel lays out in
    /// (`HolonApp::render`'s `.pb(...)`). On mobile the platform supplies this
    /// on every frame; elsewhere nothing overwrites it, so a caller that wants
    /// to see the app under an open keyboard sets it here.
    pub fn set_safe_area_bottom(&self, px: f32, cx: &mut App) {
        let Some(view) = self.holon_app.as_ref() else {
            return;
        };
        view.update(cx, |app, cx| {
            app.safe_area_bottom = px;
            cx.notify();
        });
    }

    /// The drawers in the resolved root view, with the mode each one resolved
    /// to at the current breakpoint.
    pub fn drawers(&self, cx: &App) -> Vec<(String, DrawerMode)> {
        self.app_model.read(cx).drawers.clone()
    }

    /// The tab the chrome is highlighting as active. `None` if the window never
    /// built a root view, or nothing is resolved yet.
    pub fn drawn_active_tab(&self, cx: &App) -> Option<i64> {
        self.holon_app
            .as_ref()?
            .read(cx)
            .tab_strip
            .read(cx)
            .active_history_id
    }

    /// Switch to `history_id` through the chrome's own dispatch path, including
    /// ids the engine will refuse — the list only ever offers rows that exist,
    /// so a refusal is not otherwise reachable from a gesture.
    #[cfg(feature = "pbt")]
    pub fn activate_tab_for_test(&self, history_id: i64, cx: &mut App) {
        let Some(view) = self.holon_app.as_ref() else {
            return;
        };
        let (entity, services) = {
            let app = view.read(cx);
            let services: Arc<dyn BuilderServices> = app.app_model.read(cx).engine.clone();
            (app.tab_strip.clone(), services)
        };
        tab_strip::dispatch_tab_op_for_test(
            &entity,
            &services,
            tab_strip::activate_intent(history_id),
            cx,
        );
    }

    /// Put a tab write in flight that never reports back, to see what the
    /// chrome says while it waits. A real hung write needs an engine that
    /// can be held mid-operation, which the test environment cannot do.
    #[cfg(feature = "pbt")]
    pub fn begin_stuck_tab_write_for_test(&self, cx: &mut App) {
        let Some(view) = self.holon_app.as_ref() else {
            return;
        };
        let entity = view.read(cx).tab_strip.clone();
        tab_strip::begin_stuck_write_for_test(&entity, cx);
    }

    /// Jump to the 1-based Nth open tab, the way the `cmd-N` binding does —
    /// including when N is the tab already active, which is the no-op a caller
    /// cannot reach through the list (its active row is not clickable).
    pub fn jump_to_tab(&self, n: usize, cx: &mut App) {
        let Some(view) = self.holon_app.as_ref() else {
            return;
        };
        let (entity, services) = {
            let app = view.read(cx);
            let services: Arc<dyn BuilderServices> = app.app_model.read(cx).engine.clone();
            (app.tab_strip.clone(), services)
        };
        tab_strip::apply_jump(&entity, &services, n, cx);
    }

    /// How many tab reads the chrome has issued. A retry loop that re-reads on
    /// every frame is invisible to any assertion about what is DRAWN — the
    /// screen is right the whole time — so the cost has to be counted directly.
    pub fn tab_reads_issued(&self, cx: &App) -> Option<u64> {
        Some(
            self.holon_app
                .as_ref()?
                .read(cx)
                .tab_strip
                .read(cx)
                .reads_issued,
        )
    }

    /// Set the top safe-area inset — the strip a notch or status bar takes off
    /// the top of the page. On mobile the platform supplies it every frame;
    /// elsewhere nothing overwrites it, so a caller that wants to see the
    /// chrome under a notch sets it here.
    pub fn set_safe_area_top(&self, px: f32, cx: &mut App) {
        let Some(view) = self.holon_app.as_ref() else {
            return;
        };
        view.update(cx, |app, cx| {
            app.safe_area_top = px;
            cx.notify();
        });
    }

    /// Set the soft keyboard's height — what the action bar reads to decide
    /// whether it has a keyboard to dock above.
    ///
    /// Distinct from [`Self::set_safe_area_bottom`], and a caller simulating a
    /// keyboard needs BOTH: the inset is what shrinks the page (nav bar and
    /// keyboard together), this is what says how much of it is keyboard. On
    /// mobile the platform supplies both every frame; elsewhere nothing
    /// overwrites them.
    pub fn set_keyboard_height(&self, px: f32, cx: &mut App) {
        let Some(view) = self.holon_app.as_ref() else {
            return;
        };
        view.update(cx, |app, cx| {
            app.keyboard_height = px;
            cx.notify();
        });
    }

    /// How often a line under a layer had to give the focus back.
    pub fn focus_given_back(&self, window: &Window, cx: &mut App) -> usize {
        covers(window, cx).given_back
    }

    /// Whether the quick-open modal is open — the user-visible effect the
    /// `open_search` chord exists to produce.
    pub fn search_modal_open(&self, cx: &App) -> bool {
        self.search_ui
            .as_ref()
            .expect("the window built a search modal")
            .read(cx)
            .open
    }

    /// The quick-open modal's state: where a search answer lands.
    pub fn search_state(&self) -> Entity<search_ui::SearchUiState> {
        self.search_ui
            .clone()
            .expect("the window built a search modal")
    }

    /// The toast, modal and banner state the share dispatches apply to.
    pub fn share_state(&self, cx: &App) -> Entity<share_ui::ShareUiState> {
        self.app_model.read(cx).share_ui.clone()
    }

    /// Re-point the window at `session` + `engine`, re-seed the viewport from
    /// the window's current size, and request a repaint. Must run on the
    /// GPUI main thread (holds `cx: &mut App`).
    pub fn rebind(&self, session: Arc<FrontendSession>, engine: Arc<ReactiveEngine>, cx: &mut App) {
        // Re-point the pump's engine and drop the stale panel shells *before*
        // the render so scroll-into-view and the rebuilt tree both see the new
        // engine.
        engine.watch_live_queries();
        *self.live_engine.write().unwrap() = engine.clone();
        self.entity_cache.write().unwrap().clear();

        let app_model = self.app_model.clone();
        let window = self.window;
        let session_for_close = session.clone();
        let rt_for_close = self.app_model.read(cx).rt_handle.clone();
        let _ = cx.update_window(window, |_, win, cx| {
            let vp = viewport_info_from_window(win.viewport_size(), win.scale_factor());
            app_model.update(cx, |m, cx| {
                m.rebind(session, engine.clone(), vp, cx);
                cx.notify();
            });
            // The root-layout signal pump is bound to the *old* engine's
            // stream; re-point it at the new engine so viewport / structural
            // changes drive the rebound window (and the `if_space` breakpoint
            // re-evaluates).
            spawn_root_layout_signal(app_model.clone(), engine.clone(), window, cx);
            spawn_boot_report_pump(app_model.clone(), session_for_close.clone(), window, cx);
            spawn_main_view_pump(
                app_model.clone(),
                engine,
                session_for_close,
                rt_for_close,
                window,
                cx,
            );
        });
    }
}

/// Like [`launch_holon_window_with_title`] but returns a [`RebindHandle`] so
/// the caller can re-point the window at fresh SUTs over its lifetime. `None`
/// if the window failed to open.
///
/// Absent from mobile builds: the mobile app must open its window with
/// [`running_session::open_window`], so it cannot drop sharing.
// Renders from many independently-owned pieces of view state; grouping them
// is a view refactor, not a lint fix.
#[cfg(not(feature = "mobile"))]
#[allow(clippy::too_many_arguments)]
pub fn launch_holon_window_rebindable(
    session: Arc<FrontendSession>,
    engine: Arc<ReactiveEngine>,
    rt_handle: tokio::runtime::Handle,
    nav: NavigationState,
    bounds_registry: BoundsRegistry,
    debug: Option<Arc<holon_mcp::server::DebugServices>>,
    degraded_bus: Option<Arc<holon_conditions::ConditionBus>>,
    share_backend: Option<Arc<holon_loro::loro_share_backend::LoroShareBackend>>,
    title: &str,
    cx: &mut App,
) -> Option<RebindHandle> {
    rebind_handle(launch_holon_window_impl(
        session,
        engine,
        debug,
        share_backend,
        degraded_bus,
        rt_handle,
        nav,
        bounds_registry,
        Some(title.to_string()),
        None,
        cx,
    ))
}

/// The rebindable window with subtree sharing wired: how the desktop reset
/// test mode opens its window.
#[allow(clippy::too_many_arguments)]
pub fn launch_holon_window_rebindable_with_share(
    session: Arc<FrontendSession>,
    engine: Arc<ReactiveEngine>,
    rt_handle: tokio::runtime::Handle,
    nav: NavigationState,
    bounds_registry: BoundsRegistry,
    debug: Option<Arc<holon_mcp::server::DebugServices>>,
    degraded_bus: Arc<holon_conditions::ConditionBus>,
    share_backend: Arc<holon_loro::loro_share_backend::LoroShareBackend>,
    title: &str,
    cx: &mut App,
) -> Option<RebindHandle> {
    rebind_handle(launch_holon_window_impl(
        session,
        engine,
        debug,
        Some(share_backend),
        Some(degraded_bus),
        rt_handle,
        nav,
        bounds_registry,
        Some(title.to_string()),
        None,
        cx,
    ))
}

fn rebind_handle(launched: Option<LaunchedWindow>) -> Option<RebindHandle> {
    launched.map(
        |(window, app_model, entity_cache, live_engine, search_ui, holon_app)| RebindHandle {
            holon_app,
            window,
            app_model,
            entity_cache,
            live_engine,
            search_ui,
        },
    )
}

pub fn launch_holon_window_with_engine_and_registry(
    session: Arc<FrontendSession>,
    engine: Arc<ReactiveEngine>,
    rt_handle: tokio::runtime::Handle,
    nav: NavigationState,
    bounds_registry: BoundsRegistry,
    cx: &mut App,
) {
    launch_holon_window_impl(
        session,
        engine,
        None,
        None,
        None,
        rt_handle,
        nav,
        bounds_registry,
        None,
        None,
        cx,
    );
}

/// Spawn the window's root-layout signal pump on `engine`: every fire (a
/// structural `render_expr` change, or a `ui_generation` bump from
/// `set_viewport`) rebuilds `root_vm`, reconciles the root live blocks, and
/// re-renders — this is what lets the root `if_space(...)` re-pick its
/// breakpoint (sidebar-beside-main vs overlay) when the viewport changes.
///
/// Factored out so [`RebindHandle::rebind`] can re-point it at a *new* engine:
/// the loop is bound to one engine's signal stream and can't swap it, so rebind
/// spawns a fresh loop. Stale loops (on a prior engine) self-suppress via the
/// `Arc::ptr_eq` guard — they no-op once `app_model.engine` is a different Arc
/// — so a late fire from an old engine can't clobber the freshly-bound window.
fn spawn_root_layout_signal(
    app_model: Entity<AppModel>,
    engine: Arc<ReactiveEngine>,
    wh: AnyWindowHandle,
    cx: &mut App,
) {
    let root_uri = holon_api::root_layout_block_uri();
    let mut root_layouts = {
        use futures_signals::signal::SignalExt;
        holon_frontend::render_epoch::hand_off(
            Some(engine.ui_watermark().clone()),
            "root layout",
            engine.watch_signal(&root_uri).to_stream(),
        )
    };
    let driver_services: Arc<dyn BuilderServices> = engine.clone();
    cx.spawn(async move |cx| {
        use futures::StreamExt;
        while let Some(rvm) = root_layouts.next().await {
            // The root layout is re-interpreted on every emission, so any
            // collection it carries — the action bar's ops row — arrives
            // with a fresh, unstarted `ReactiveView`. Without this its
            // driver never subscribes and the collection stays empty
            // forever, which is what `ReactiveShell` does for the trees it
            // owns.
            holon_frontend::reactive_view::start_reactive_views(
                &rvm,
                &driver_services,
                &driver_services.runtime_handle(),
            );
            let _ = cx.update_window(wh, |_, _, cx| {
                app_model.update(cx, |m, cx| {
                    // Only the loop bound to the currently-active engine
                    // drives the window; stale loops (prior rebinds) no-op.
                    if !Arc::ptr_eq(&m.engine, &engine) {
                        return;
                    }
                    m.root_vm = Arc::new(rvm);
                    m.reconcile_root_live_blocks(cx);
                    m.drawers = resolved_view_model(&m.root_vm, &m.engine, &m.root_live_blocks, cx)
                        .collect_drawers();
                    m.nav.set_root(m.root_vm.clone());
                    cx.notify();
                });
            });
        }
    })
    .detach();
}

/// Spawn the window's Main view pump on `engine`: every move of the `main`
/// region's cursor redraws the window and runs
/// [`AppModel::close_overlay_drawers`]. The redraw is what the breadcrumb and
/// the tab strip need: they read the generation on render, and an op bumps it
/// off the GPUI thread after the frames its own commit caused.
///
/// Keyed on `main_view_generation` rather than on the focused block, because
/// placing the caret in a row also writes the focus — an overlay sidebar must
/// survive typing, and close only when the page under it changes. It needs a
/// pump of its own because neither counter is a view input, so a
/// page tap in the sidebar wakes no other loop this window runs. Bound to one
/// engine like [`spawn_root_layout_signal`], and self-suppressing after a
/// rebind the same way.
fn spawn_main_view_pump(
    app_model: Entity<AppModel>,
    engine: Arc<ReactiveEngine>,
    session: Arc<FrontendSession>,
    rt_handle: tokio::runtime::Handle,
    wh: AnyWindowHandle,
    cx: &mut App,
) {
    use futures::StreamExt;
    use futures_signals::signal::SignalExt;

    let mut nav_stream = engine.ui_state().main_view_signal().to_stream();
    // The root read hops through tokio, so a window settle owes this pump
    // every Main view generation it has not acted on yet.
    let handled = Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX));
    let settle_check = {
        let reader = engine.clone();
        let handled = handled.clone();
        engine
            .ui_watermark()
            .register_check("main view pump", move || {
                handled.load(std::sync::atomic::Ordering::Acquire)
                    != reader.ui_state().main_view_generation()
            })
    };
    cx.spawn(async move |cx| {
        let _settle_check = settle_check;
        // Outer `None` means "not yet observed", so the stream's opening
        // emission only seeds and never closes a drawer.
        let mut last: Option<(u64, Option<holon_api::EntityUri>)> = None;
        while nav_stream.next().await.is_some() {
            if cx.update_window(wh, |_, window, _| window.refresh()).is_err() {
                break;
            }
            let view_gen = engine.ui_state().main_view_generation();
            let nav_gen = engine.ui_state().main_nav_generation();
            let root = match main_view_root(&session, &rt_handle).await {
                Ok(root) => root,
                Err(e) => {
                    tracing::error!(
                        error = %e,
                        "overlay-drawer auto-close cannot read the Main view root; leaving open                          drawers alone this bump",
                    );
                    handled.store(view_gen, std::sync::atomic::Ordering::Release);
                    continue;
                }
            };
            let moved = match &last {
                Some((prev_gen, prev_root)) => *prev_gen != nav_gen || prev_root != &root,
                None => false,
            };
            last = Some((nav_gen, root));
            if moved {
                let _ = cx.update_window(wh, |_, _, cx| {
                    app_model.update(cx, |m, cx| {
                        if !Arc::ptr_eq(&m.engine, &engine) {
                            return;
                        }
                        if m.close_overlay_drawers() {
                            cx.notify();
                        }
                    });
                });
            }
            handled.store(view_gen, std::sync::atomic::Ordering::Release);
        }
    })
    .detach();
}

/// The block the `main` region is open on — the same read the breadcrumb
/// resolves against.
///
/// The query runs on `rt_handle`: the backend is tokio-driven, and awaiting it
/// on the GPUI executor stalls the frame loop (`breadcrumb::resolve_breadcrumb`
/// crosses the same boundary the same way).
async fn main_view_root(
    session: &Arc<FrontendSession>,
    rt_handle: &tokio::runtime::Handle,
) -> anyhow::Result<Option<holon_api::EntityUri>> {
    let session = session.clone();
    let (tx, rx) = futures::channel::oneshot::channel();
    rt_handle.spawn(async move {
        let outcome = match session.query_engine() {
            Some(qe) => qe.region_view_root(holon_api::Region::Main).await,
            None => Err(anyhow::anyhow!(
                "the Main view root needs the Turso query backend"
            )),
        };
        let _ = tx.send(outcome);
    });
    rx.await
        .map_err(|_| anyhow::anyhow!("the Main view root task was dropped before it answered"))?
}

/// Everything `launch_holon_window_impl` hands back to its caller.
type LaunchedWindow = (
    AnyWindowHandle,
    Entity<AppModel>,
    entity_view_registry::EntityCache,
    LiveEngine,
    Option<Entity<search_ui::SearchUiState>>,
    Option<Entity<HolonApp>>,
);

/// Shared implementation for launching a Holon window.
///
/// `engine` is shared with the MCP server.
/// `existing` is the window that gets the pages; `None` opens a new one.
/// `share_backend` gates the share context menu (`ShareTrigger`) only.
/// `degraded_bus` gates the disclosure bridge and is independent of it: every
/// production entry point supplies the bus, so the bridge is wired in every
/// consolidator mode. `None` only in PBT launchers with no container behind
/// them.
// Renders from many independently-owned pieces of view state; grouping them
// is a view refactor, not a lint fix.
#[allow(clippy::too_many_arguments)]
fn launch_holon_window_impl(
    session: Arc<FrontendSession>,
    engine: Arc<ReactiveEngine>,
    debug: Option<Arc<holon_mcp::server::DebugServices>>,
    share_backend: Option<Arc<holon_loro::loro_share_backend::LoroShareBackend>>,
    degraded_bus: Option<Arc<holon_conditions::ConditionBus>>,
    rt_handle: tokio::runtime::Handle,
    nav: NavigationState,
    bounds_registry: BoundsRegistry,
    custom_title: Option<String>,
    existing: Option<AnyWindowHandle>,
    cx: &mut App,
) -> Option<LaunchedWindow> {
    holon_api::bridge_thread::forbid_waits_on_this_thread();
    engine.watch_live_queries();
    gpui_component::init(cx);

    let window_chords = window_key_bindings();
    if let Some(debug) = debug.as_ref() {
        publish_window_key_bindings(&window_chords, debug);
    }
    cx.bind_keys(window_chords.into_iter().map(|row| row.binding));

    #[cfg(debug_assertions)]
    inspector::init(cx);

    apply_holon_theme(&session, cx);

    let session_clone = Arc::clone(&session);
    let handle_clone = rt_handle.clone();

    let model_entity: Arc<std::sync::OnceLock<Entity<AppModel>>> =
        Arc::new(std::sync::OnceLock::new());
    let model_slot = model_entity.clone();

    // Slot to carry the search-UI entity out of the window-creation closure so
    // the cmd-K `OpenSearch` action handler (registered app-level, after the
    // window exists) can open + focus it.
    let search_entity_slot: Arc<std::sync::OnceLock<Entity<search_ui::SearchUiState>>> =
        Arc::new(std::sync::OnceLock::new());
    let search_entity_slot_for_window = search_entity_slot.clone();

    // Slot to carry the root view out of the window-creation closure. The
    // window's root is a `gpui_component::Root` wrapping an `AnyView`, so
    // `HolonApp` is not reachable from the window handle; without this slot
    // nothing outside can read or set the fields it owns — notably
    // `safe_area_bottom`, which is how an open soft keyboard shrinks the
    // content box.
    let holon_app_slot: Arc<std::sync::OnceLock<Entity<HolonApp>>> =
        Arc::new(std::sync::OnceLock::new());
    let holon_app_slot_for_window = holon_app_slot.clone();

    // Slot to carry the open-tabs entity out of the window-creation closure so
    // the app-level tab keyboard action handlers (registered after the window
    // exists) can read/update it.
    let tab_strip_entity_slot: Arc<std::sync::OnceLock<Entity<tab_strip::TabStripState>>> =
        Arc::new(std::sync::OnceLock::new());
    let tab_strip_entity_slot_for_window = tab_strip_entity_slot.clone();

    // Slot to carry the oracle-UI entity out of the window-creation closure
    // so the status bridge (needs the window handle) can be wired after.
    #[cfg(debug_assertions)]
    let oracle_entity_slot: Arc<std::sync::OnceLock<Entity<oracles_ui::OracleUiState>>> =
        Arc::new(std::sync::OnceLock::new());
    #[cfg(debug_assertions)]
    let oracle_entity_slot_for_window = oracle_entity_slot.clone();

    let glass = session_clone
        .ui_settings()
        .glass_background
        .unwrap_or(false);
    let env_bounds = std::env::var("HOLON_INITIAL_WINDOW_SIZE")
        .ok()
        .and_then(|s| {
            let (w, h) = s.split_once('x')?;
            // ALLOW(ok): dev env-var override; malformed value falls back to
            // default bounds
            let w: f32 = w.trim().parse().ok()?;
            // ALLOW(ok): dev env-var override; malformed value falls back to
            // default bounds
            let h: f32 = h.trim().parse().ok()?;
            Some(gpui::Bounds {
                origin: gpui::point(px(100.0), px(100.0)),
                size: gpui::size(px(w), px(h)),
            })
        });
    // Restore persisted window bounds for the real production window only. PBT
    // / custom-title windows run against temp config dirs and set their own
    // bounds, and the dev HOLON_INITIAL_WINDOW_SIZE override always wins when
    // present.
    let persisted_bounds = if custom_title.is_none() && env_bounds.is_none() {
        window_state::load(session.config_dir()).map(|state| {
            let displays = window_state::connected_displays(cx);
            tracing::info!(
                mode = ?state.mode,
                displays = displays.len(),
                "restoring persisted window bounds"
            );
            state.to_window_bounds(&displays)
        })
    } else {
        None
    };
    let restored_window_bounds =
        persisted_bounds.or_else(|| env_bounds.map(gpui::WindowBounds::Windowed));
    // Config dir to persist window state into — `None` for PBT / custom-title
    // windows so they never write over the user's real window_state.json.
    let persist_config_dir: Option<std::path::PathBuf> = custom_title
        .is_none()
        .then(|| session.config_dir().to_path_buf());
    let window_options = WindowOptions {
        titlebar: Some(TitlebarOptions {
            title: Some(
                custom_title
                    .clone()
                    .unwrap_or_else(|| "Holon".to_string())
                    .into(),
            ),
            appears_transparent: true,
            traffic_light_position: Some(gpui::point(px(9.0), px(9.0))),
        }),
        window_background: if glass {
            WindowBackgroundAppearance::Blurred
        } else {
            WindowBackgroundAppearance::Opaque
        },
        window_bounds: restored_window_bounds,
        ..Default::default()
    };

    // Pre-warm the root layout watcher: start the tokio watcher task and
    // wait for its first event to transition render_expr from Loading to
    // the real expression. Without this wait, the window opens with an
    // empty view and the signal's first fire may be Loading — by the time
    // the real event arrives on tokio, the GPUI subscription may have
    // already gone quiet, causing BoundsRegistry to stay empty.
    //
    // The pre-warm is driven
    // synchronously on gpui's background executor so that the call path
    // stays on the main thread and the outer cx.spawn wrapper (which
    // breaks on iOS) can be avoided.
    //
    // Android: NEVER block here. gpui-mobile runs `finish_launching`
    // (and therefore this whole function) on the event-loop thread — the
    // one that must keep pumping to present frames. `fg_executor.block_on`
    // on the foreground executor's own thread is a re-entrancy wedge: the
    // loop stops pumping, the first frame is never presented, and the app
    // shows a permanent black screen. Skip the pre-warm and open with the
    // loading state; the tokio root-layout signal drives the first real
    // repaint asynchronously once the event loop is running.
    //
    // A seed still in the background (or failed) has no layout to wait for:
    // the window opens at once on the vault-load placeholder (or its error).
    #[cfg(feature = "pbt")]
    let prewarm_timed_out = crate::prewarm_seam::take_prewarm_timeout();
    #[cfg(not(feature = "pbt"))]
    let prewarm_timed_out = false;
    if prewarm_timed_out {
        eprintln!("[GPUI] pre-warm timeout — window will open with loading state");
    }
    #[cfg(not(target_os = "android"))]
    if !prewarm_timed_out && VaultLoad::of(&session) == VaultLoad::Loaded {
        let engine = &engine;
        use futures::StreamExt;
        use futures::future::Either;
        use futures::future::select;
        use futures_signals::signal::SignalExt;
        let root_uri = holon_api::root_layout_block_uri();
        let signal = engine.watch_data_signal(&root_uri);
        let fg_executor = cx.foreground_executor().clone();
        let bg_executor = cx.background_executor().clone();
        let prewarm_max = std::time::Duration::from_secs(10);
        fg_executor.block_on(async move {
            let mut stream = signal.to_stream();
            let prewarm_start = std::time::Instant::now();
            loop {
                let elapsed = prewarm_start.elapsed();
                if elapsed >= prewarm_max {
                    eprintln!("[GPUI] pre-warm timeout — window will open with loading state");
                    break;
                }
                let timeout = bg_executor.timer(prewarm_max - elapsed);
                let next_fut = stream.next();
                match select(Box::pin(next_fut), Box::pin(timeout)).await {
                    Either::Left((Some(rvm), _)) => {
                        if rvm.widget_name().as_deref() != Some("loading") {
                            eprintln!(
                                "[GPUI] pre-warm: root signal fired with real data after {:?}",
                                prewarm_start.elapsed()
                            );
                            break;
                        }
                    }
                    Either::Left((None, _)) => {
                        eprintln!("[GPUI] pre-warm: signal stream ended");
                        break;
                    }
                    Either::Right(_) => {
                        eprintln!("[GPUI] pre-warm timeout — window will open with loading state");
                        break;
                    }
                }
            }
        });
    }

    tracing::debug!("[GPUI] About to call cx.open_window...");
    let bounds_registry_for_pump = bounds_registry.clone();

    // Pre-create the root entity cache outside the window-creation closure
    // so we can share its `Arc<RwLock<_>>` with `setup_interaction_pump`
    // (which needs to walk the cache hierarchy for scroll-into-view).
    // `HolonApp::entity_cache` clones this same Arc, so both ends observe
    // the same map.
    let entity_cache: entity_view_registry::EntityCache = Default::default();
    holon_core::memstats::register("entity_cache", {
        // Weak: the sampler's reader must not outlive the window's cache.
        let cache = std::sync::Arc::downgrade(&entity_cache);
        std::sync::Arc::new(move || match cache.upgrade() {
            Some(cache) => entity_view_registry::cache_counts(&cache).as_stats(),
            None => Vec::new(),
        })
    });
    let entity_cache_for_view = entity_cache.clone();
    let build = move |window: &mut Window, cx: &mut App| -> AnyView {
        tracing::debug!("[GPUI] building root view");
        let close_persist_dir = persist_config_dir.clone();
        window.on_window_should_close(cx, move |window, cx| {
            // Final save on clean shutdown — captures the last position/size
            // even if it changed within the resize debounce window.
            if let Some(dir) = close_persist_dir.as_deref() {
                let state = window_state::PersistedWindowState::from_window(window, cx);
                if let Err(e) = window_state::save(dir, &state) {
                    tracing::warn!(error = %e, "persisting window state on close failed");
                }
            }
            cx.quit();
            true
        });

        let root_uri = holon_api::root_layout_block_uri();
        let root_vm = engine.snapshot_reactive(&root_uri);
        let drawers = root_vm
            .snapshot_resolved(&|bid| engine.snapshot(bid))
            .collect_drawers();

        // Install the block resolver so `nav.bubble_input` can cross
        // `live_block` boundaries. Without this, chord ops (Tab/Shift+Tab/
        // Enter/Alt+Up/Alt+Down) from a focused editor inside a live_block
        // silently no-op — the router walks past the empty slot and never
        // finds the entity. The resolver returns the latest snapshot of the
        // nested block's tree on demand.
        {
            let engine_for_resolver = engine.clone();
            nav.set_block_resolver(std::sync::Arc::new(
                move |block_id: &holon_api::EntityUri| {
                    Some(std::sync::Arc::new(
                        engine_for_resolver.snapshot_reactive(block_id),
                    ))
                },
            ));
        }

        let shadow_ctx = RenderContext::default();

        let initial_root_view = root_reactive_view(&root_vm);
        let share_ui_entity = cx.new(|_cx| share_ui::ShareUiState::new());
        let search_ui_entity = cx.new(|cx| search_ui::SearchUiState::new(window, cx));
        let pairing_ui_entity = cx.new(|cx| {
            pairing_ui::PairingUiState::new(
                session_clone.clone(),
                handle_clone.clone(),
                engine.ui_watermark().clone(),
                share_ui_entity.clone(),
                window,
                cx,
            )
        });
        search_entity_slot_for_window
            .set(search_ui_entity.clone())
            .ok();
        let breadcrumb_entity = cx.new(|_cx| breadcrumb::BreadcrumbState::default());
        let tab_strip_entity = cx.new(|_cx| tab_strip::TabStripState::default());
        tab_strip_entity_slot_for_window
            .set(tab_strip_entity.clone())
            .ok();
        #[cfg(debug_assertions)]
        let oracle_ui_entity = cx.new(|_cx| oracles_ui::OracleUiState::default());
        #[cfg(debug_assertions)]
        oracle_entity_slot_for_window
            .set(oracle_ui_entity.clone())
            .ok();
        let app_model = cx.new(|cx| {
            let mut model = AppModel {
                session: Arc::clone(&session_clone),
                engine: engine.clone(),
                rt_handle: handle_clone.clone(),
                nav: nav.clone(),
                bounds_registry: bounds_registry.clone(),
                root_vm: Arc::new(root_vm),
                drawers,
                shadow_ctx,
                show_settings: false,
                settings_section: None,
                show_widget_gallery: false,
                share_ui: share_ui_entity.clone(),
                root_live_blocks: std::collections::HashMap::new(),
                root_view: initial_root_view,
            };
            // Initial reconciliation — create root LiveBlockView entities.
            // Each LiveBlockView manages its own child entities (editors, live
            // queries).
            model.reconcile_root_live_blocks(cx);
            // Seed the initial viewport: push the window's current logical size
            // and scale factor into UiState and the root ReactiveView's space
            // Mutable, kicking off the container-query cascade before the first
            // frame is painted.
            let initial_vp =
                viewport_info_from_window(window.viewport_size(), window.scale_factor());
            model.apply_viewport(initial_vp);
            model
        });
        model_slot.set(app_model.clone()).ok();
        let app_model_for_view = app_model.clone();
        let bounds_persist_dir = persist_config_dir.clone();
        let view = cx.new(|cx| {
            cx.observe(&app_model, |_this, _model, cx| cx.notify())
                .detach();
            // Install window-bounds observer: every window resize, keyboard
            // show/hide, orientation change, or safe-area change fires this
            // callback. It recomputes `ViewportInfo` and pushes it through
            // `AppModel::apply_viewport`, which updates `UiState.viewport`
            // and the root ReactiveView's `space` Mutable. The reactive
            // cascade rebuilds only affected subtrees — no full rebuild,
            // transient widget state is preserved in untouched branches.
            let mut last_bounds_save: Option<std::time::Instant> = None;
            cx.observe_window_bounds(window, move |_this, window, cx| {
                let vp = viewport_info_from_window(window.viewport_size(), window.scale_factor());
                app_model_for_view.update(cx, |m, _cx| m.apply_viewport(vp));
                // Debounced persistence: this fires per pixel during a drag /
                // resize, so throttle disk writes. The on-close handler covers
                // whatever change lands inside the trailing window.
                if let Some(dir) = bounds_persist_dir.as_deref() {
                    let now = std::time::Instant::now();
                    let due = last_bounds_save
                        .map(|t| now.duration_since(t) >= std::time::Duration::from_millis(800))
                        .unwrap_or(true);
                    if due {
                        last_bounds_save = Some(now);
                        let state = window_state::PersistedWindowState::from_window(window, cx);
                        if let Err(e) = window_state::save(dir, &state) {
                            tracing::warn!(error = %e, "persisting window state failed");
                        }
                    }
                }
            })
            .detach();

            // Re-render the HolonApp whenever ShareUiState emits NotifyShareUi.
            // Without this the share/accept/quarantine modals would not appear
            // until the next unrelated render pass.
            cx.subscribe(
                &share_ui_entity,
                move |_, _, _: &share_ui::NotifyShareUi, cx| {
                    cx.notify();
                },
            )
            .detach();
            let settings_model = app_model.clone();
            let settings_pairing = pairing_ui_entity.clone();
            cx.subscribe(
                &share_ui_entity,
                move |_, _, open: &share_ui::OpenSettings, cx| {
                    let share_ui::OpenSettings(section) = open;
                    tracing::info!("[share-ui] a toast remedy opens Settings at {section:?}");
                    settings_model.update(cx, |m, cx| {
                        m.show_settings = true;
                        m.settings_section = Some(*section);
                        cx.notify();
                    });
                    settings_pairing.update(cx, |s, cx| s.look_for_ready_copy(cx));
                },
            )
            .detach();

            // Re-render + re-search whenever the search modal state changes.
            cx.subscribe(
                &search_ui_entity,
                move |_, _, _: &search_ui::NotifySearchUi, cx| {
                    cx.notify();
                },
            )
            .detach();
            cx.subscribe(
                &breadcrumb_entity,
                move |_, _, _: &breadcrumb::NotifyBreadcrumb, cx| {
                    cx.notify();
                },
            )
            .detach();
            cx.subscribe(
                &tab_strip_entity,
                move |_, _, _: &tab_strip::NotifyTabStrip, cx| {
                    cx.notify();
                },
            )
            .detach();

            // Search input → async query. Each keystroke bumps `generation`
            // (stale-response guard) and kicks off `run_search`, whose result
            // pumps back into the search entity.
            let search_input = search_ui_entity.read(cx).input.clone();
            cx.subscribe_in(
                &search_input,
                window,
                move |this: &mut HolonApp,
                      _input,
                      event: &gpui_component::input::InputEvent,
                      window,
                      cx| {
                    if matches!(event, gpui_component::input::InputEvent::Change) {
                        let query = this.search_ui.read(cx).input.read(cx).value().to_string();
                        let generation = this.search_ui.update(cx, |s, _| {
                            s.query = query.clone();
                            s.generation = s.generation.wrapping_add(1);
                            s.generation
                        });
                        let session = this.session.clone();
                        let rt_handle = this.rt_handle.clone();
                        let watermark = this.app_model.read(cx).engine.ui_watermark().clone();
                        let state = this.search_ui.clone();
                        let wh = window.window_handle();
                        let async_cx = cx.to_async();
                        search_ui::run_search(
                            query, generation, session, rt_handle, watermark, state, wh, &async_cx,
                        );
                    }
                },
            )
            .detach();

            // Re-render whenever the live-oracle status changes, so a
            // violation banner appears the moment an oracle fires.
            #[cfg(debug_assertions)]
            cx.subscribe(
                &oracle_ui_entity,
                move |_, _, _: &oracles_ui::NotifyOracleUi, cx| {
                    cx.notify();
                },
            )
            .detach();

            let ui_watermark = engine.ui_watermark().clone();
            spawn_epoch_relay(ui_watermark.clone(), cx);

            HolonApp {
                session: session_clone,
                rt_handle: handle_clone,
                app_model,
                nav,
                bounds_registry,
                ui_watermark,
                entity_cache: entity_cache_for_view,
                safe_area_top: 0.0,
                safe_area_bottom: 0.0,
                keyboard_height: 0.0,
                share_ui: share_ui_entity,
                search_ui: search_ui_entity,
                pairing_ui: pairing_ui_entity,
                breadcrumb: breadcrumb_entity,
                last_breadcrumb_key: None,
                tab_strip: tab_strip_entity,
                last_tab_strip_focus: None,
                #[cfg(debug_assertions)]
                oracle_ui: oracle_ui_entity.clone(),
                applied_theme: String::new(),
                last_main_nav_gen: 0,
                title_overflow_open: false,
            }
        });
        let _ = holon_app_slot_for_window.set(view.clone());
        view.into()
    };
    let window_result = match existing {
        None => cx
            .open_window(window_options, |window, cx| {
                let view = build(window, cx);
                cx.new(|cx| gpui_component::Root::new(view, window, cx))
            })
            .map(AnyWindowHandle::from),
        Some(existing) => cx.update_window(existing, |_, window, cx| {
            window.set_background_appearance(window_options.window_background);
            let view = build(window, cx);
            window.replace_root(cx, |window, cx| gpui_component::Root::new(view, window, cx));
            existing
        }),
    };
    let wh = match window_result {
        Ok(h) => h,
        Err(e) => {
            tracing::error!("[GPUI] the window did not open: {e:?}");
            return None;
        }
    };
    tracing::debug!("[GPUI] Window opened, starting reactive stream...");

    // HOLON_GPUI_FORCE_ACTIVE=1 — make the window key/active at startup.
    // Background-launched test runs usually get a NON-key window; runs whose
    // window IS key (the realistic foreground-user condition) showed a
    // deterministic split-at-wrong-caret divergence (2026-06-11). This flag
    // pins the activation state so that condition reproduces on demand.
    if std::env::var("HOLON_GPUI_FORCE_ACTIVE").as_deref() == Ok("1") {
        cx.activate(true);
        let _ = wh.update(cx, |_, window, _| window.activate_window());
    }

    let app_model = model_entity.get().unwrap().clone();

    // App-level handlers for TriggerUndo/TriggerRedo. The page-level
    // `capture_action` handlers in `HolonApp::render` only sit on the action
    // dispatch path while some element inside the content div has window
    // focus; with NO focus (fresh boot, focus cleared by Escape) the dispatch
    // path is just the window root, so element listeners never see the
    // action and cmd-z used to fall through to "No handler matched the key
    // chord". Global `cx.on_action` handlers run at the end of the bubble
    // phase precisely when no element consumed the action. `stop_propagation`
    // also means that on a rebind (a second `launch_holon_window_impl` in the
    // same App) only the newest registration runs — global listeners are
    // invoked newest-first and the break on `!propagate_event` skips stale
    // ones pointing at the previous window.
    {
        let journal = app_model.read(cx).engine.ui_state().dispatch_journal();
        let session_for_undo = app_model.read(cx).session.clone();
        let rt_for_undo = rt_handle.clone();
        let watermark_for_undo = app_model.read(cx).engine.ui_watermark().clone();
        let share_ui_for_undo = app_model.read(cx).share_ui.clone();
        let journal_for_undo = journal.clone();
        let reseed_for_undo = app_model
            .read(cx)
            .engine
            .ui_state()
            .authority_reseed_handle();
        cx.on_action(move |_: &TriggerUndo, cx: &mut App| {
            let async_cx = cx.to_async();
            share_ui::dispatch_undo(
                session_for_undo.clone(),
                rt_for_undo.clone(),
                watermark_for_undo.clone(),
                share_ui_for_undo.clone(),
                wh,
                journal_for_undo.clone(),
                reseed_for_undo.clone(),
                &async_cx,
            );
            cx.stop_propagation();
        });
        let session_for_redo = app_model.read(cx).session.clone();
        let rt_for_redo = rt_handle.clone();
        let watermark_for_redo = app_model.read(cx).engine.ui_watermark().clone();
        let share_ui_for_redo = app_model.read(cx).share_ui.clone();
        let journal_for_redo = journal.clone();
        let reseed_for_redo = app_model
            .read(cx)
            .engine
            .ui_state()
            .authority_reseed_handle();
        cx.on_action(move |_: &TriggerRedo, cx: &mut App| {
            let async_cx = cx.to_async();
            share_ui::dispatch_redo(
                session_for_redo.clone(),
                rt_for_redo.clone(),
                watermark_for_redo.clone(),
                share_ui_for_redo.clone(),
                wh,
                journal_for_redo.clone(),
                reseed_for_redo.clone(),
                &async_cx,
            );
            cx.stop_propagation();
        });
    }

    // App-level cmd-K handler: open + focus the search modal. Registered
    // globally (like undo/redo) so it fires regardless of which element holds
    // focus.
    //
    // Focusing the input needs a `Window`, and this handler runs INSIDE the
    // window's action dispatch — where GPUI has the window `take()`n out of
    // `App::windows`, so an immediate `update_window` re-enters an empty slot
    // and fails with "window not found". `defer` runs the hop at the end of
    // the effect cycle, once the window is back; that is exactly what it is
    // documented for.
    if let Some(search_entity) = search_entity_slot.get().cloned() {
        let journal_for_search = app_model.read(cx).engine.ui_state().dispatch_journal();
        cx.on_action(move |_: &OpenSearch, cx: &mut App| {
            let search_entity = search_entity.clone();
            // Opening the panel IS the whole action, so the deferred hop's
            // result IS the outcome — hence the settle inside the defer. A
            // window that dies before the effect flush leaves the entry
            // Pending, which reads as "unknown", never as success.
            let seq = journal_for_search.record_window_action("open_search");
            let journal = journal_for_search.clone();
            cx.defer(move |cx| {
                let opened = cx.update_window(wh, move |_, window, cx| {
                    search_entity.update(cx, |s, cx| {
                        s.open(window, cx);
                        cx.emit(search_ui::NotifySearchUi);
                        cx.notify();
                    });
                });
                journal.settle(
                    seq,
                    opened
                        .map(|_| ())
                        .map_err(|e| format!("open_search: the window is gone: {e}")),
                );
            });
            cx.stop_propagation();
        });
    }

    // App-level open-blocks tab navigation handlers (Increment 2). Each reads
    // the ordered tabs + active cursor from `TabStripState`, computes the
    // target `history_id`, dispatches `navigation.activate`, and optimistically
    // updates the highlight. Registered globally (like undo/redo) so they fire
    // regardless of focus. Cleanly no-op when there are 0 tabs / no Nth tab.
    //
    // Both families work on the tab entity through `&mut App` alone — no
    // `Window` is involved, so they must NOT hop through `update_window`: a
    // handler invoked from the window's own action dispatch cannot re-enter
    // that window (see the cmd-K handler above).
    if let Some(tab_entity) = tab_strip_entity_slot.get().cloned() {
        let tab_services: Arc<dyn BuilderServices> = app_model.read(cx).engine.clone();

        // Each tab action journals under its REGISTRY name. The follow-on
        // `navigation.activate` intent journals itself separately, so a reply
        // shows both the chord that ran and what it caused.
        let tab_journal = app_model.read(cx).engine.ui_state().dispatch_journal();

        macro_rules! on_cycle {
            ($action:ty, $delta:expr, $name:expr) => {{
                let entity = tab_entity.clone();
                let services = tab_services.clone();
                let journal = tab_journal.clone();
                cx.on_action(move |_: &$action, cx: &mut App| {
                    let seq = journal.record_window_action($name);
                    tab_strip::apply_cycle(&entity, &services, $delta, cx);
                    journal.settle(seq, Ok(()));
                    cx.stop_propagation();
                });
            }};
        }
        on_cycle!(CycleTabNext, 1, "cycle_tab_next");
        on_cycle!(CycleTabPrev, -1, "cycle_tab_prev");

        macro_rules! on_jump {
            ($action:ty, $n:expr, $name:expr) => {{
                let entity = tab_entity.clone();
                let services = tab_services.clone();
                let journal = tab_journal.clone();
                cx.on_action(move |_: &$action, cx: &mut App| {
                    let seq = journal.record_window_action($name);
                    tab_strip::apply_jump(&entity, &services, $n, cx);
                    journal.settle(seq, Ok(()));
                    cx.stop_propagation();
                });
            }};
        }
        on_jump!(JumpToTab1, 1, "jump_to_tab_1");
        on_jump!(JumpToTab2, 2, "jump_to_tab_2");
        on_jump!(JumpToTab3, 3, "jump_to_tab_3");
        on_jump!(JumpToTab4, 4, "jump_to_tab_4");
        on_jump!(JumpToTab5, 5, "jump_to_tab_5");
        on_jump!(JumpToTab6, 6, "jump_to_tab_6");
        on_jump!(JumpToTab7, 7, "jump_to_tab_7");
        on_jump!(JumpToTab8, 8, "jump_to_tab_8");
        on_jump!(JumpToTab9, 9, "jump_to_tab_9");
    }

    // Root layout signal — structural changes only (render_expr).
    // Does NOT react to ui_generation (focus/view_mode) — the root
    // layout is a static columns container whose structure doesn't
    // depend on which block is focused. This avoids the full
    // HolonApp re-render cascade (269 EditorView renders) on every
    // arrow key press.
    let engine = app_model.read(cx).engine.clone();
    // The live-engine cell the interaction pump reads; rebind re-points it.
    let live_engine: LiveEngine = std::sync::Arc::new(std::sync::RwLock::new(engine.clone()));

    if let Some(ref debug) = debug {
        let async_cx = cx.to_async();
        setup_interaction_pump(
            debug,
            wh,
            &async_cx,
            bounds_registry_for_pump,
            live_engine.clone(),
            entity_cache.clone(),
        );
    }

    // Wire the live-oracle status bridge (debug builds): global OracleStatus
    // changes → OracleUiState entity → top banner. The runner itself is
    // spawned in main.rs (plain tokio, no GPUI needed); this only wires the
    // surfacing. Gated on the same env switch as the runner.
    #[cfg(debug_assertions)]
    if holon_oracles::OracleMode::from_env().enabled() {
        let async_cx = cx.to_async();
        let oracle_ui_entity = oracle_entity_slot
            .get()
            .expect("oracle entity slot must be populated by the window closure")
            .clone();
        oracles_ui::spawn_oracle_bridge(
            engine.ui_watermark().clone(),
            oracle_ui_entity,
            wh,
            &async_cx,
        );
    }

    // Install the DegradedToastSink global so any view (e.g. a failed
    // slash-command) can surface a toast without plumbing the ShareUiState
    // entity through every builder. Unconditional — the share_ui entity always
    // exists, independent of the (optional) iroh share backend.
    {
        // No window update here: a push from an event handler runs while the
        // window is leased, and updating it then fails with "window not found".
        let toast_ui_entity = app_model.read(cx).share_ui.clone();
        cx.set_global(share_ui::DegradedToastSink::new(
            move |toast, cx: &mut App| {
                toast_ui_entity.update(cx, |s, cx| {
                    s.push_toast(toast);
                    cx.emit(share_ui::NotifyShareUi);
                    cx.notify();
                });
            },
        ));
    }

    // Route fire-and-forget op-execution failures (`dispatch_intent`) to a
    // visible CommandFailed toast. Without this the engine only records + logs
    // the error, so a refused op (e.g. a fail-closed non-leaf delete) is
    // invisible in the UI even though the gesture already moved the caret.
    {
        let toast_ui_entity = app_model.read(cx).share_ui.clone();
        let async_cx = cx.to_async();
        let op_failure_sink =
            share_ui::spawn_op_failure_toast_bridge(toast_ui_entity, wh, &async_cx);
        engine.set_op_failure_sink(op_failure_sink);
    }

    // Wire the pending connector-write bus bridge (leases/read-write ruling,
    // increment 4c). The shared store is installed as a GPUI global in
    // `main.rs` from the DI-resolved handle; when MCP integrations are absent
    // the global is missing and no bridge is spawned (no once_only writes are
    // possible).
    if let Some(pending) = cx.try_global::<share_ui::PendingWritesGlobal>().cloned() {
        let async_cx = cx.to_async();
        let pending_ui_entity = app_model.read(cx).share_ui.clone();
        share_ui::spawn_pending_writes_bridge(
            pending.0.clone(),
            engine.ui_watermark().clone(),
            pending_ui_entity,
            wh,
            &async_cx,
        );
    }

    // Wire the degraded-disclosure bridge. Deliberately NOT keyed off
    // `share_backend`: MCP integrations and org ingest raise conditions in
    // every consolidator mode, and gating the only subscriber on a Loro-only
    // handle is what made the shipped SqlOnly build render blank pages with no
    // banner.
    // The MCP `conditions_list` tool reads the bus directly, so an agent sees
    // what the window sees rather than a second derivation of it.
    if let (Some(debug), Some(bus)) = (debug.as_ref(), degraded_bus.as_ref()) {
        let _ = debug.conditions.set(bus.clone());
    }

    #[cfg(target_os = "android")]
    clipboard::show_refusals(cx);

    if let Some(bus) = degraded_bus {
        let async_cx = cx.to_async();
        let share_ui_entity = app_model.read(cx).share_ui.clone();
        share_ui::spawn_degraded_bus_bridge(
            bus,
            engine.ui_watermark().clone(),
            share_ui_entity,
            wh,
            &async_cx,
        );
    }

    // Wire the ShareTrigger global. `share_backend` is `None` when iroh-sync
    // is disabled or Loro is off — then the share context menu silently
    // no-ops with a warning.
    if share_backend.is_some() {
        // Install the ShareTrigger global so block right-click handlers can
        // dispatch `share_subtree` without plumbing session/rt_handle/async_cx
        // through every intermediate builder.
        let share_ui_entity = app_model.read(cx).share_ui.clone();
        let session_for_trigger = app_model.read(cx).session.clone();
        let rt_handle_for_trigger = rt_handle.clone();
        let watermark_for_trigger = engine.ui_watermark().clone();
        let window_handle_for_trigger = wh;
        cx.set_global(share_ui::ShareTrigger::new(
            move |block_id, cx: &mut App| {
                let async_cx = cx.to_async();
                share_ui::dispatch_share(
                    session_for_trigger.clone(),
                    rt_handle_for_trigger.clone(),
                    watermark_for_trigger.clone(),
                    share_ui_entity.clone(),
                    window_handle_for_trigger,
                    &async_cx,
                    block_id,
                );
            },
        ));
    }
    // Use watch_signal (ui_generation-aware) so viewport changes bumping
    // `ui_generation` via `UiState::set_viewport` re-fire the root. This
    // lets the root `if_space(...)` re-pick its breakpoint branch when the
    // window resizes. Focus changes do NOT bump ui_generation so they
    // don't cascade here.
    spawn_root_layout_signal(app_model.clone(), engine.clone(), wh, cx);
    spawn_boot_report_pump(app_model.clone(), session.clone(), wh, cx);
    spawn_main_view_pump(
        app_model.clone(),
        engine,
        session.clone(),
        rt_handle.clone(),
        wh,
        cx,
    );

    // (The top-level `editor_cursor → focused_block` bridge was removed in
    // ADR 0010. Split/join focus now flows in-process from the op response to
    // `focused_block`; window focus follows that signal. There is no longer
    // any `editor_cursor` CDC to bridge.)

    // iOS/Android keyboard height observer.
    //
    // gpui_mobile::keyboard_height() is updated by platform notifications
    // (UIKeyboardWillShow/Hide on iOS). GPUI's `force_render` re-paints the
    // window but skips `render()` on views that aren't dirty. This poller
    // detects keyboard height changes and marks the HolonApp view dirty so
    // the next draw picks up the new safe_area_bottom_px().
    #[cfg(feature = "mobile")]
    cx.spawn({
        let app_model = app_model.clone();
        async move |cx| {
            let mut last_bits = crate::mobile::keyboard_height_px().to_bits();
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(50))
                    .await;
                let bits = crate::mobile::keyboard_height_px().to_bits();
                if bits != last_bits {
                    last_bits = bits;
                    let _ = cx.update_window(wh, |_, window, cx| {
                        let vp = viewport_info_from_window(
                            window.viewport_size(),
                            window.scale_factor(),
                        );
                        app_model.update(cx, |m, _cx| m.apply_viewport(vp));
                    });
                }
            }
        }
    })
    .detach();

    tracing::debug!("[GPUI] Reactive engine running");
    Some((
        wh,
        model_entity.get().unwrap().clone(),
        entity_cache,
        live_engine,
        search_entity_slot.get().cloned(),
        holon_app_slot.get().cloned(),
    ))
}

/// Return the set of widget names this GPUI frontend supports.
pub fn render_supported_widgets() -> std::collections::HashSet<String> {
    let mut widgets: std::collections::HashSet<String> = render::builders::builder_names()
        .iter()
        .map(|s| s.to_string())
        .collect();
    // Collection layouts are handled via ReactiveShell, not individual GPUI
    // builders. They must be in the supported set so profile variant filtering
    // doesn't drop them.
    for name in [
        "table",
        "table_columnar",
        "tree",
        "list",
        "outline",
        "columns",
        // Drawn by the badge builder.
        "row_notice",
    ] {
        widgets.insert(name.to_string());
    }
    widgets
}

pub fn is_theme_dark(session: &FrontendSession) -> bool {
    load_theme_def(session).is_dark
}

/// Dispatch an interaction event into the GPUI window.
///
/// Uses `dispatch_keystroke` for key events (which calls `dispatch_input` on
/// the input handler for text insertion) and `dispatch_event` for mouse events.
/// Wire up the MCP → GPUI interaction channel.
///
/// Creates a sync channel, registers the sender on `DebugServices`, and spawns
/// an async pump that forwards `InteractionCommand`s to the GPUI window.
pub fn setup_interaction_pump(
    debug: &std::sync::Arc<holon_mcp::server::DebugServices>,
    window_handle: AnyWindowHandle,
    cx: &gpui::AsyncApp,
    bounds_registry: BoundsRegistry,
    engine: LiveEngine,
    entity_cache: entity_view_registry::EntityCache,
) {
    let (tx, mut rx) = futures::channel::mpsc::channel::<holon_mcp::server::InteractionCommand>(16);
    debug.interaction_tx.set(tx.clone());

    // Install the channel-based `UserDriver` so MCP tools can dispatch
    // UI mutations through the same pipeline as click/key/scroll. The
    // MCP-facing driver binds the *current* engine at install time (re-pointing
    // it on rebind is out of scope — MCP isn't driven during minimization).
    // Flush-on-read: the MCP driver reads geometry from a window that may have
    // gone idle after its last paint (iOS) — see `FlushOnReadGeometry`.
    let geometry: Arc<dyn holon_frontend::geometry::GeometryProvider> =
        Arc::new(geometry::FlushOnReadGeometry(bounds_registry));
    // `describe_ui` reads the same measured rects, so an agent inspecting the
    // tree sees what the window painted rather than structure alone.
    debug.geometry.set(geometry.clone());
    let driver: Arc<dyn holon_frontend::user_driver::UserDriver> = Arc::new(
        user_driver::GpuiUserDriver::new(tx, geometry, engine.read().unwrap().clone()),
    );
    debug.user_driver.set(driver);

    let engine_for_pump = engine;
    let entity_cache_for_pump = entity_cache;
    cx.spawn({
        async move |cx| {
            use futures::StreamExt;
            while let Some(cmd) = rx.next().await {
                if let holon_mcp::server::InteractionEvent::CaptureScreenshot = &cmd.event {
                    // Capture the last rendered frame off the swapchain via the
                    // platform's `render_to_image` (offscreen wgpu readback on
                    // Android). Fail loud: a render/readback error is surfaced
                    // in `detail`, never a blank image.
                    let captured =
                        cx.update_window(window_handle, |_, window, _cx| window.render_to_image());
                    let response = match captured {
                        Ok(Ok(img)) => holon_mcp::server::InteractionResponse {
                            handled: true,
                            detail: None,
                            screenshot: Some(holon_mcp::server::CapturedImage {
                                width: img.width(),
                                height: img.height(),
                                rgba: img.into_raw(),
                            }),
                        },
                        Ok(Err(e)) => holon_mcp::server::InteractionResponse {
                            handled: false,
                            detail: Some(format!("render_to_image failed: {e:#}")),
                            screenshot: None,
                        },
                        Err(e) => holon_mcp::server::InteractionResponse {
                            handled: false,
                            detail: Some(format!("window update failed during capture: {e}")),
                            screenshot: None,
                        },
                    };
                    cmd.response_tx.send(response).ok();
                    continue;
                }
                let result = cx.update_window(window_handle, |_, window, cx| {
                    use holon_mcp::server::InteractionEvent;
                    match &cmd.event {
                        InteractionEvent::ForceFrame => {
                            // `refresh()` marks dirty; `draw()` is what
                            // actually produces the frame, and it does not care
                            // whether the window is key, visible, or on this
                            // Space. The returned token must clear the element
                            // arena before the next draw.
                            window.refresh();
                            window.draw(cx).clear(cx);
                            Ok((true, None))
                        }
                        InteractionEvent::ScrollEntityIntoView { entity_id } => {
                            // Read the *live* engine: after a rebind the window
                            // is bound to a new engine, and scroll-into-view
                            // must look up the entity in it, not the one
                            // captured at install.
                            let cur = engine_for_pump.read().unwrap().clone();
                            let scrolled = scroll_entity_into_view(
                                entity_id,
                                &cur,
                                &entity_cache_for_pump,
                                window,
                                cx,
                            );
                            // Same occluded-window rationale as the input
                            // branch below: force a frame so the scroll's
                            // effect (and any pending notify) reaches the
                            // committed BoundsRegistry.
                            window.refresh();
                            scrolled.map(|s| (s, None))
                        }
                        InteractionEvent::ScrollList { entity_id, dy, .. } => {
                            // Drive the target panel's `ListState::scroll_by`
                            // directly — the reliable path a synthetic
                            // `ScrollWheel` can't take (hover-gate no-op).
                            let scrolled =
                                scroll_list_by(entity_id, *dy, &entity_cache_for_pump, cx);
                            window.refresh();
                            match scrolled {
                                Ok(true) => Ok((true, None)),
                                Ok(false) => Ok((
                                    false,
                                    Some(format!(
                                        "scroll: no scrollable list reached for {entity_id:?} — \
                                         the entity is neither a rendered `block:default-*` panel \
                                         with a virtualized list nor a block inside one"
                                    )),
                                )),
                                Err(detail) => Err(detail),
                            }
                        }
                        _ => {
                            // Synthetic key events route through the window's
                            // focus tree: when this window is not the key
                            // window (foreground user activity or another
                            // test window de-keyed it), the focused editor is
                            // blurred and keystrokes are silently dropped or
                            // misrouted. Detect at dispatch time so the log
                            // and any unconsumed-key failure self-identify as
                            // key-focus contamination instead of masquerading
                            // as a UI bug.
                            let detail = if !window.is_window_active() {
                                // NOT an input-delivery problem:
                                // dispatch_keystroke never gates on key status
                                // (verified in gpui source + empirically,
                                // 2026-06-11). The risk is the deactivation
                                // BLUR: gpui re-renders with an empty focus
                                // path, so a mid-typing blur re-seeds the caret
                                // (displayed-text rotation face). Data
                                // loss is prevented by
                                // commit-on-authority-move.
                                let msg = format!(
                                    "[interaction-pump] WINDOW-INACTIVE while dispatching {:?} — \
                                     input IS delivered, but deactivation blur may have re-seeded \
                                     the caret mid-typing (caret-position faces possible; data \
                                     loss is not)",
                                    cmd.event
                                );
                                eprintln!("{msg}");
                                Some(msg)
                            } else {
                                None
                            };
                            let handled = dispatch_interaction(&cmd.event, window, cx);
                            // Force a frame after every synthetic input so the
                            // BoundsRegistry commit-notify fires even when the
                            // window is occluded — test wait-loops pace on
                            // committed frames, and an idle window would
                            // otherwise degrade every wait to its timeout cap.
                            window.refresh();
                            Ok((handled, detail))
                        }
                    }
                });
                let response = match result {
                    Ok(Ok((handled, detail))) => holon_mcp::server::InteractionResponse {
                        handled,
                        detail,
                        screenshot: None,
                    },
                    Ok(Err(detail)) => holon_mcp::server::InteractionResponse {
                        handled: false,
                        detail: Some(detail),
                        screenshot: None,
                    },
                    Err(e) => holon_mcp::server::InteractionResponse {
                        handled: false,
                        detail: Some(e.to_string()),
                        screenshot: None,
                    },
                };
                cmd.response_tx.send(response).ok();
            }
        }
    })
    .detach();
}

/// Scroll a virtualized list shell so the named `entity_id` becomes
/// visible. Returns `Ok(true)` when scrolled, `Ok(false)` if not in any
/// virtualized list (caller should keep polling bounds and rely on the
/// timeout as the authoritative failure signal), or `Err(detail)` if the
/// lookup couldn't be performed.
///
/// Approach: for each `block:default-*` panel, walk the panel shell's
/// local `entity_cache` for cached list-mode `ReactiveShell`s and ask
/// each one directly for the entity's row index
/// ([`ReactiveShell::visible_index_of`]); on a hit, call
/// `shell.scroll_to_reveal_line(ix); cx.notify();`.
///
/// The shells are queried directly — NOT looked up via
/// `CacheKey::ReactiveShell(view.stable_cache_key())` of a fresh
/// `engine.snapshot_reactive` tree. A fresh snapshot builds new
/// `ReactiveView` instances whose cache keys never match the rendered
/// shell's, so the old lookup silently missed for the main panel and
/// rows below the viewport stayed unreachable (2026-06-11 missing-row
/// root cause: virtualized list + broken scroll-to-reveal lookup).
///
/// All collection panels virtualize (the Main panel's block-mode shell
/// falls through to the same `ReactiveShell` + `gpui::list` path as the
/// sidebars), so off-viewport rows have no bounds until scrolled to —
/// this function is the only way to give them any.
fn scroll_entity_into_view(
    entity_id: &str, // MCP boundary — parsed below, fail-loud
    _engine: &Arc<ReactiveEngine>, /* ALLOW(unused_param): kept for signature stability of the
                      * interaction pump */
    entity_cache: &entity_view_registry::EntityCache,
    _window: &mut Window, /* ALLOW(unused_param): signature parity with other scroll helpers in
                           * this module */
    cx: &mut App,
) -> Result<bool, String> {
    use crate::entity_view_registry::CacheKey;
    use crate::views::ReactiveShell;

    let entity_uri = holon_api::EntityUri::parse(entity_id)
        .map_err(|e| format!("scroll_entity_into_view: {entity_id:?} is not an EntityUri: {e}"))?;
    for panel_id in [
        "block:default-left-sidebar",
        "block:default-main-panel",
        "block:default-right-sidebar",
    ] {
        // The list-mode `ReactiveShell`s live in the panel shell's local
        // `entity_cache`, NOT the top-level cache.
        // Walk: top-level → panel shell → its `entity_cache` → list shells.
        let panel_shell: Option<gpui::Entity<ReactiveShell>> = {
            let cache = entity_cache.read().unwrap();
            cache
                .get(&CacheKey::LiveBlock(panel_id.to_string()))
                .and_then(|any| any.clone().downcast::<ReactiveShell>().ok()) // ALLOW(ok): downcast Err means the cached Any wasn't a ReactiveShell — treat as cache miss and fall through to the next panel
        };
        let Some(panel_shell) = panel_shell else {
            // Panel not rendered as a live_block yet. Continue scanning
            // other panels rather than reporting an error.
            eprintln!(
                "[scroll_entity_into_view] {panel_id}: no LiveBlock panel shell in top-level cache"
            );
            continue;
        };
        let panel_cache = panel_shell.read(cx).entity_cache_clone();
        let list_shells: Vec<gpui::Entity<ReactiveShell>> = {
            let cache = panel_cache.read().unwrap();
            cache
                .values()
                // ALLOW(filter_map_ok): downcast Err just means this cache entry isn't a
                // ReactiveShell — skipping is the semantics, not error hiding
                .filter_map(|any| any.clone().downcast::<ReactiveShell>().ok()) // ALLOW(ok): see filter_map_ok above
                .collect()
        };
        for list_shell in list_shells {
            let Some(ix) = list_shell.read(cx).visible_index_of(&entity_uri) else {
                continue;
            };
            list_shell.update(cx, |shell, cx| {
                let state = shell.list_state_handle();
                let before = state.logical_scroll_top();
                shell.scroll_to_reveal_line(ix);
                eprintln!(
                    "[scroll-reveal] {entity_id} ix={ix} scroll_top_before={:?} (snap-back \
                     diagnosis: compare consecutive reveals for the same entity — a repeating \
                     `before` offset means something resets the viewport between frames)",
                    before
                );
                cx.notify();
            });
            return Ok(true);
        }
    }
    Ok(false)
}

/// Scroll a virtualized panel list by a pixel `dy` through its shell's
/// [`ReactiveShell::scroll_by`]. Counterpart to [`scroll_entity_into_view`]
/// (which reveals a specific row); this applies a relative wheel/trackpad-style
/// delta without going through the platform `ScrollWheel` path, which no-ops
/// for a synthetic off-cursor event (gpui's `should_handle_scroll` hover gate).
///
/// `entity_id` is resolved against the same panel walk as
/// `scroll_entity_into_view`: a `block:default-*` panel scrolls its primary
/// (first) list-mode shell; any other block scrolls the list shell that
/// contains it (`visible_index_of` hit). Returns `Ok(false)` when no scrollable
/// list matches — the caller turns that into a loud error rather than a silent
/// success.
///
/// `pub` for the fail-loud regression test (`tests/mcp_scroll_fail_loud.rs`),
/// which exercises the unreachable-target → `Ok(false)` contract.
/// Reset a panel shell and every list-mode shell nested under it back to the
/// top. Used on cross-page navigation into the main region so the new page
/// opens above the fold (LogSeq parity). `panel_shell` is the block-mode shell
/// (its own `list_state` is a no-op); the scrollable state lives in the nested
/// list shells cached under it — the same descent `scroll_list_by` uses.
fn scroll_reactive_shell_tree_to_top(
    panel_shell: &gpui::Entity<views::ReactiveShell>,
    cx: &mut App,
) {
    use crate::views::ReactiveShell;
    let panel_cache = panel_shell.read(cx).entity_cache_clone();
    let list_shells: Vec<gpui::Entity<ReactiveShell>> = {
        let cache = panel_cache.read().unwrap();
        cache
            .values()
            .filter_map(|any| any.clone().downcast::<ReactiveShell>().ok()) // ALLOW(filter_map_ok): non-ReactiveShell entries are skipped, not errors — ALLOW(ok)
            .collect()
    };
    for list_shell in list_shells {
        list_shell.update(cx, |shell, cx| {
            shell.scroll_to_top();
            cx.notify();
        });
    }
    panel_shell.update(cx, |shell, cx| {
        shell.scroll_to_top();
        cx.notify();
    });
}

fn cached_shell(
    cache: &entity_view_registry::EntityCache,
    key: &entity_view_registry::CacheKey,
) -> Option<Entity<views::ReactiveShell>> {
    cache
        .read()
        .unwrap()
        .get(key)
        .and_then(|any| any.clone().downcast::<views::ReactiveShell>().ok()) // ALLOW(ok): a non-shell entry is a cache miss
}

/// Cache keys of the engine-watched `live_query` shells nested in `node`
/// outside any collection — the lists the window streams separately from
/// `node`'s shell.
fn collect_live_query_shell_keys(
    node: &ReactiveViewModel,
    out: &mut Vec<entity_view_registry::CacheKey>,
) {
    if node.widget_name().as_deref() == Some("live_query") {
        // A named source's rows come from a holder, not an engine watcher.
        if node.prop_str("source").is_some() {
            return;
        }
        let query = node
            .prop_str("query")
            .expect("a live_query node carries its query");
        out.push(entity_view_registry::CacheKey::LiveQuery(
            render::builders::live_query_key(&query, node.prop_str("query_context_id").as_deref()),
        ));
        return;
    }
    if node.collection.is_some() {
        return;
    }
    for child in &node.children {
        collect_live_query_shell_keys(child, out);
    }
    if let Some(ref slot) = node.slot {
        collect_live_query_shell_keys(&slot.content.lock_ref(), out);
    }
}

pub fn scroll_list_by(
    entity_id: &str,
    dy: f32,
    entity_cache: &entity_view_registry::EntityCache,
    cx: &mut App,
) -> Result<bool, String> {
    use crate::entity_view_registry::CacheKey;
    use crate::views::ReactiveShell;

    let entity_uri = holon_api::EntityUri::parse(entity_id)
        .map_err(|e| format!("scroll_list_by: {entity_id:?} is not an EntityUri: {e}"))?;
    for panel_id in [
        "block:default-left-sidebar",
        "block:default-main-panel",
        "block:default-right-sidebar",
    ] {
        let panel_shell: Option<gpui::Entity<ReactiveShell>> = {
            let cache = entity_cache.read().unwrap();
            cache
                .get(&CacheKey::LiveBlock(panel_id.to_string()))
                .and_then(|any| any.clone().downcast::<ReactiveShell>().ok()) // ALLOW(ok): downcast Err = cached Any wasn't a ReactiveShell; treat as miss
        };
        let Some(panel_shell) = panel_shell else {
            continue;
        };
        // Targeting the panel itself scrolls its primary list; targeting a
        // block scrolls whichever of the panel's list shells contains it.
        let target_is_panel = entity_id == panel_id;
        let panel_cache = panel_shell.read(cx).entity_cache_clone();
        let list_shells: Vec<gpui::Entity<ReactiveShell>> = {
            let cache = panel_cache.read().unwrap();
            cache
                .values()
                // ALLOW(filter_map_ok): non-ReactiveShell entries are skipped, not errors.
                // ALLOW(ok): a downcast miss is a type mismatch to skip, not a swallowed error
                .filter_map(|any| any.clone().downcast::<ReactiveShell>().ok())
                .collect()
        };
        for list_shell in list_shells {
            let matches =
                target_is_panel || list_shell.read(cx).visible_index_of(&entity_uri).is_some();
            if !matches {
                continue;
            }
            list_shell.update(cx, |shell, cx| {
                shell.scroll_by(gpui::px(dy));
                cx.notify();
            });
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn dispatch_interaction(
    event: &holon_mcp::server::InteractionEvent,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    use holon_mcp::server::InteractionEvent;
    match event {
        InteractionEvent::KeyDown { .. } | InteractionEvent::KeyUp { .. } => {
            let inputs = interaction_event_to_platform_inputs(event);
            for input in inputs {
                if let gpui::PlatformInput::KeyDown(key_down) = input {
                    if window.dispatch_keystroke(key_down.keystroke, cx) {
                        return true;
                    }
                } else {
                    let r = window.dispatch_event(input, cx);
                    if !r.propagate {
                        return true;
                    }
                }
            }
            false
        }
        InteractionEvent::InsertText { text } => dispatch_insert_text(text, window, cx),
        _ => {
            let inputs = interaction_event_to_platform_inputs(event);
            let mut handled = false;
            for input in inputs {
                let r = window.dispatch_event(input, cx);
                if !r.propagate {
                    handled = true;
                }
            }
            handled
        }
    }
}

/// Convert an MCP InteractionEvent to one or more GPUI PlatformInputs.
/// MouseClick produces both MouseDown + MouseUp (GPUI needs both for click
/// handlers).
pub fn interaction_event_to_platform_inputs(
    event: &holon_mcp::server::InteractionEvent,
) -> Vec<gpui::PlatformInput> {
    use holon_mcp::server::InteractionEvent;

    fn parse_modifiers(mods: &[String]) -> gpui::Modifiers {
        let mut m = gpui::Modifiers::default();
        for s in mods {
            match s.to_lowercase().as_str() {
                "cmd" | "command" | "platform" => m.platform = true,
                "ctrl" | "control" => m.control = true,
                "alt" | "option" => m.alt = true,
                "shift" => m.shift = true,
                "fn" | "function" => m.function = true,
                _ => {}
            }
        }
        m
    }

    fn parse_button(s: &str) -> gpui::MouseButton {
        match s.to_lowercase().as_str() {
            "right" => gpui::MouseButton::Right,
            "middle" => gpui::MouseButton::Middle,
            _ => gpui::MouseButton::Left,
        }
    }

    match event {
        InteractionEvent::MouseClick {
            position,
            button,
            modifiers,
        } => {
            let pos = gpui::point(gpui::px(position.0), gpui::px(position.1));
            let mods = parse_modifiers(modifiers);
            let btn = parse_button(button);
            vec![
                gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                    button: btn,
                    position: pos,
                    modifiers: mods,
                    click_count: 1,
                    first_mouse: false,
                }),
                gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                    button: btn,
                    position: pos,
                    modifiers: mods,
                    click_count: 1,
                }),
            ]
        }
        InteractionEvent::KeyDown {
            keystroke,
            modifiers,
        } => {
            let extra_mods = parse_modifiers(modifiers);
            // Build keystroke string in GPUI format: "ctrl-shift-x"
            let mut parts = Vec::new();
            if extra_mods.platform {
                parts.push("cmd");
            }
            if extra_mods.control {
                parts.push("ctrl");
            }
            if extra_mods.alt {
                parts.push("alt");
            }
            if extra_mods.shift {
                parts.push("shift");
            }
            if extra_mods.function {
                parts.push("fn");
            }
            parts.push(keystroke);
            let ks_str = parts.join("-");
            let ks = gpui::Keystroke::parse(&ks_str)
                .unwrap_or_else(|_| gpui::Keystroke {
                    modifiers: extra_mods,
                    key: keystroke.clone(),
                    key_char: None,
                })
                .with_simulated_ime();
            vec![gpui::PlatformInput::KeyDown(gpui::KeyDownEvent {
                keystroke: ks,
                is_held: false,
                prefer_character_input: false,
            })]
        }
        InteractionEvent::KeyUp {
            keystroke,
            modifiers,
        } => {
            let extra_mods = parse_modifiers(modifiers);
            let mut parts = Vec::new();
            if extra_mods.platform {
                parts.push("cmd");
            }
            if extra_mods.control {
                parts.push("ctrl");
            }
            if extra_mods.alt {
                parts.push("alt");
            }
            if extra_mods.shift {
                parts.push("shift");
            }
            parts.push(keystroke);
            let ks_str = parts.join("-");
            let ks = gpui::Keystroke::parse(&ks_str).unwrap_or_else(|_| gpui::Keystroke {
                modifiers: extra_mods,
                key: keystroke.clone(),
                key_char: None,
            });
            vec![gpui::PlatformInput::KeyUp(gpui::KeyUpEvent {
                keystroke: ks,
            })]
        }
        InteractionEvent::MouseDown {
            position,
            button,
            modifiers,
        } => {
            let pos = gpui::point(gpui::px(position.0), gpui::px(position.1));
            let mods = parse_modifiers(modifiers);
            let btn = parse_button(button);
            vec![gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                button: btn,
                position: pos,
                modifiers: mods,
                click_count: 1,
                first_mouse: false,
            })]
        }
        InteractionEvent::MouseUp {
            position,
            button,
            modifiers,
        } => {
            let pos = gpui::point(gpui::px(position.0), gpui::px(position.1));
            let mods = parse_modifiers(modifiers);
            let btn = parse_button(button);
            vec![gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                button: btn,
                position: pos,
                modifiers: mods,
                click_count: 1,
            })]
        }
        InteractionEvent::MouseMove {
            position,
            pressed_button,
            modifiers,
        } => {
            let pos = gpui::point(gpui::px(position.0), gpui::px(position.1));
            let mods = parse_modifiers(modifiers);
            let pressed = pressed_button.as_deref().map(parse_button);
            vec![gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                position: pos,
                pressed_button: pressed,
                modifiers: mods,
            })]
        }
        InteractionEvent::ScrollWheel {
            position,
            delta,
            modifiers,
        } => {
            let pos = gpui::point(gpui::px(position.0), gpui::px(position.1));
            let mods = parse_modifiers(modifiers);
            let scroll_delta = gpui::ScrollDelta::Lines(gpui::point(delta.0, delta.1));
            vec![gpui::PlatformInput::ScrollWheel(gpui::ScrollWheelEvent {
                position: pos,
                delta: scroll_delta,
                modifiers: mods,
                touch_phase: gpui::TouchPhase::default(),
            })]
        }
        InteractionEvent::ScrollEntityIntoView { .. }
        | InteractionEvent::ScrollList { .. }
        | InteractionEvent::InsertText { .. }
        | InteractionEvent::CaptureScreenshot
        | InteractionEvent::ForceFrame => {
            // Handled directly by the interaction pump's match arms
            // (`scroll_entity_into_view` / `scroll_list_by` /
            // `dispatch_insert_text`), not by synthesizing a platform input.
            // Returning an empty vec keeps this fn's callers (which iterate
            // inputs) a no-op for these variants.
            vec![]
        }
    }
}

/// Deliver text the way a soft keyboard's `insertText:` does: bypass the GPUI
/// keymap and commit the string straight into the focused editor's input
/// handler. This mirrors `gpui-mobile`'s `IosWindow::handle_text_input` so the
/// harness can exercise the soft-keyboard input path that `type_text`'s
/// `KeyDown` route cannot reach.
///
/// A soft `Return` arrives as `"\n"`/`"\r"`/`"\r\n"`; the real soft keyboard
/// (post-fix) translates it into an `enter` action rather than inserting a
/// literal newline, so we do the same here — otherwise driving a soft Return
/// through this path would split nothing.
///
/// MOBILE-FIDELITY NOTE: on the `mobile` build this still routes through GPUI's
/// public `Window` API (`dispatch_keystroke` with a `key_char`), which reaches
/// the SAME `EntityInputHandler::replace_text_in_range` that
/// `IosWindow::handle_text_input` ultimately calls — it does NOT traverse the
/// Objective-C `insertText:` FFI glue itself. Covering that final hop requires
/// a `gpui-mobile` fork addition: a `pub fn gpui_mobile::insert_text(&str)`
/// that reaches `ios::ffi::IOS_WINDOW_LIST` and calls a `&str` variant of the
/// (currently `pub(crate)`) `IosWindow::handle_text_input`. Until that hook
/// lands, this rung covers the editor-side behavior (the class of the escaped
/// soft-Return bug) but not the fork's own FFI translation.
fn dispatch_insert_text(text: &str, window: &mut Window, cx: &mut App) -> bool {
    #[cfg(feature = "mobile")]
    tracing::warn!(
        "insert_text on the mobile build routes through GPUI's Window input handler, NOT the \
         Objective-C insertText: FFI (IosWindow::handle_text_input) — that final hop needs a \
         gpui_mobile::insert_text fork hook (see dispatch_insert_text doc comment)"
    );

    if matches!(text, "\n" | "\r" | "\r\n") {
        // Soft Return → `enter` action, mirroring handle_text_input's
        // Return-translation so the editor's Enter capture (split_block) fires.
        let ks = gpui::Keystroke {
            modifiers: gpui::Modifiers::default(),
            key: "enter".to_string(),
            key_char: None,
        };
        return window.dispatch_keystroke(ks, cx);
    }

    // Commit the text through the focused element's input handler. A keystroke
    // carrying `key_char` drives GPUI's `input_handler.dispatch_input` →
    // `replace_text_in_range` — the same editor entry point the soft keyboard
    // reaches — without matching the keymap character-by-character.
    let ks = gpui::Keystroke {
        modifiers: gpui::Modifiers::default(),
        key: text.to_string(),
        key_char: Some(text.to_string()),
    };
    window.dispatch_keystroke(ks, cx)
}

/// Apply holon's custom theme colors on top of gpui_component's base theme.
fn apply_holon_theme(session: &FrontendSession, cx: &mut App) {
    let theme_def = load_theme_def(session);
    let mode = if theme_def.is_dark {
        gpui_component::theme::ThemeMode::Dark
    } else {
        gpui_component::theme::ThemeMode::Light
    };
    gpui_component::theme::Theme::change(mode, None, cx);

    let c = &theme_def.colors;
    let theme = gpui_component::theme::Theme::global_mut(cx);
    theme.colors.primary = rgba8_to_hsla(c.primary);
    theme.colors.primary_hover = rgba8_to_hsla(darken(c.primary, 0.1));
    theme.colors.primary_active = rgba8_to_hsla(darken(c.primary, 0.2));
    theme.colors.primary_foreground = rgba8_to_hsla(c.background);
    theme.colors.foreground = rgba8_to_hsla(c.text_primary);
    theme.colors.muted_foreground = rgba8_to_hsla(c.text_secondary);
    theme.colors.background = rgba8_to_hsla(c.background);
    theme.colors.secondary = rgba8_to_hsla(c.background_secondary);
    theme.colors.secondary_foreground = rgba8_to_hsla(c.text_primary);
    theme.colors.sidebar = rgba8_to_hsla(c.sidebar_background);
    theme.colors.sidebar_foreground = rgba8_to_hsla(c.text_primary);
    theme.colors.sidebar_border = rgba8_to_hsla(c.border);
    theme.colors.border = rgba8_to_hsla(c.border);
    theme.colors.input = rgba8_to_hsla(c.border);
    theme.colors.ring = rgba8_to_hsla(c.border_focus);
    theme.colors.accent = rgba8_to_hsla(c.primary);
    theme.colors.accent_foreground = rgba8_to_hsla(c.text_primary);
    theme.colors.success = rgba8_to_hsla(c.success);
    theme.colors.success_foreground = rgba8_to_hsla(c.background);
    theme.colors.danger = rgba8_to_hsla(c.error);
    theme.colors.danger_foreground = rgba8_to_hsla(c.background);
    theme.colors.warning = rgba8_to_hsla(c.warning);
    theme.colors.link = rgba8_to_hsla(c.primary_light);
    theme.colors.popover = rgba8_to_hsla(c.background_secondary);
    theme.colors.popover_foreground = rgba8_to_hsla(c.text_primary);
    theme.colors.list = rgba8_to_hsla(c.background);
    theme.colors.list_hover = rgba8_to_hsla(c.background_secondary);
    theme.colors.table = rgba8_to_hsla(c.background);
    theme.colors.table_head = rgba8_to_hsla(c.background_secondary);
    theme.colors.tab_bar = rgba8_to_hsla(c.background_secondary);
    theme.colors.scrollbar_thumb = rgba8_to_hsla(c.text_tertiary);
    cx.set_global(render::builders::theme::PrimaryMuted(rgba8_to_hsla(
        c.primary_muted,
    )));
}

pub(crate) fn rgba8_to_hsla(c: holon_frontend::theme::Rgba8) -> gpui::Hsla {
    gpui::rgba((c[0] as u32) << 24 | (c[1] as u32) << 16 | (c[2] as u32) << 8 | (c[3] as u32))
        .into()
}

fn darken(c: holon_frontend::theme::Rgba8, amount: f32) -> holon_frontend::theme::Rgba8 {
    [
        (c[0] as f32 * (1.0 - amount)) as u8,
        (c[1] as f32 * (1.0 - amount)) as u8,
        (c[2] as f32 * (1.0 - amount)) as u8,
        c[3],
    ]
}

fn load_theme_def(session: &FrontendSession) -> holon_frontend::theme::ThemeDef {
    let user_dir = std::env::var("HOME")
        .ok() // ALLOW(ok): non-critical env var
        .map(|h| std::path::PathBuf::from(h).join(".config/holon/themes"));
    let registry = ThemeRegistry::load(user_dir.as_deref());
    let ui = session.ui_settings();
    // Default must match the preferences schema default ("holonLight",
    // preferences.rs) so the settings UI and the renderer agree on a fresh
    // install (no `ui.theme` set) — otherwise the modal shows Light while the
    // renderer applies Dark.
    let name = ui.theme.as_deref().unwrap_or("holonLight");
    registry.get(name).cloned().unwrap_or_else(|| {
        tracing::warn!("Theme '{name}' not found, using holonDark");
        registry
            .get("holonDark")
            .expect("holonDark builtin missing")
            .clone()
    })
}

/// Translate a GPUI Keystroke into a set of holon Key values for KeyMap lookup.
fn keystroke_to_keys(ks: &gpui::Keystroke) -> std::collections::BTreeSet<holon_api::Key> {
    use holon_api::Key;
    let mut keys = std::collections::BTreeSet::new();
    if ks.modifiers.platform {
        keys.insert(Key::Cmd);
    }
    if ks.modifiers.control {
        keys.insert(Key::Ctrl);
    }
    if ks.modifiers.alt {
        keys.insert(Key::Alt);
    }
    if ks.modifiers.shift {
        keys.insert(Key::Shift);
    }
    match ks.key.as_str() {
        "enter" => {
            keys.insert(Key::Enter);
        }
        "backspace" => {
            keys.insert(Key::Backspace);
        }
        "delete" => {
            keys.insert(Key::Delete);
        }
        "escape" => {
            keys.insert(Key::Escape);
        }
        "tab" => {
            keys.insert(Key::Tab);
        }
        "space" => {
            keys.insert(Key::Space);
        }
        "up" => {
            keys.insert(Key::Up);
        }
        "down" => {
            keys.insert(Key::Down);
        }
        "left" => {
            keys.insert(Key::Left);
        }
        "right" => {
            keys.insert(Key::Right);
        }
        "home" => {
            keys.insert(Key::Home);
        }
        "end" => {
            keys.insert(Key::End);
        }
        "pageup" => {
            keys.insert(Key::PageUp);
        }
        "pagedown" => {
            keys.insert(Key::PageDown);
        }
        s if s.len() == 1 => {
            keys.insert(Key::Char(s.chars().next().unwrap().to_ascii_uppercase()));
        }
        s if s.starts_with('f') && s[1..].parse::<u8>().is_ok() => {
            keys.insert(Key::F(s[1..].parse().unwrap()));
        }
        _ => {}
    }
    keys
}

// ── Icon-font coverage tests ─────────────────────────────────────────────────
//
// Guard the Android icon fix. Every icon glyph the app renders must be
// Android-renderable: covered directly by the embedded DejaVu Sans font, or
// swapped for a covered glyph via `ICON_SUBSTITUTES`, or a documented
// `KNOWN_ANDROID_GLYPH_GAPS` entry. The name→glyph tables
// (`op_button::OP_ICONS`, `icon::ICON_CHARS`) are swept by co-located tests in
// those modules via `assert_icon_renderable_on_android`; here we sweep the
// inline literals (`INLINE_UI_GLYPHS`) and check the substitution table's own
// invariants. These run host-side (parsing only the embedded font bytes), so
// `cargo test -p holon-gpui` on macOS/Linux catches a truncated/wrong font
// asset or an unrenderable/unnecessary substitute before it ever reaches a
// device.
#[cfg(test)]
mod icon_font_tests {
    use ttf_parser::Face;

    use super::ICON_SUBSTITUTES;
    use super::INLINE_UI_GLYPHS;

    const DEJAVU_SANS: &[u8] = include_bytes!("../../../assets/fonts/DejaVuSans.ttf");

    fn face() -> Face<'static> {
        Face::parse(DEJAVU_SANS, 0).expect("embedded DejaVu Sans must parse")
    }

    /// Every inline UI glyph literal (toolbar, chevrons, checkboxes, banners)
    /// must render on Android — covered by DejaVu directly or
    /// substitution-routed.
    #[test]
    fn inline_ui_glyphs_render_on_android() {
        for glyph in INLINE_UI_GLYPHS {
            super::assert_icon_renderable_on_android(glyph, "INLINE_UI_GLYPHS");
        }
    }

    /// Every glyph a condition profile can be drawn with. These used to be
    /// inline literals in the GPUI toast table and only three of them were
    /// swept; now the vocabulary is declared in  and this sweeps all
    /// of it, so a profile added there cannot reach a device with a glyph
    /// nothing can render.
    #[test]
    fn condition_icons_render_on_android() {
        for glyph in holon_conditions::condition_profile::CONDITION_ICONS {
            super::assert_icon_renderable_on_android(glyph, "CONDITION_ICONS");
        }
    }

    /// Every substitute must be a glyph DejaVu actually has, and the source
    /// glyph it replaces must NOT be in DejaVu — otherwise the substitution is
    /// either broken (tofu substitute) or unnecessary (source was covered).
    #[test]
    fn substitutes_are_covered_and_needed() {
        let face = face();
        for (from, sub) in ICON_SUBSTITUTES {
            let sub_char = sub.chars().next().expect("substitute is non-empty");
            assert!(
                face.glyph_index(sub_char).is_some(),
                "substitute {sub:?} (U+{:04X}) for {from:?} not covered by DejaVu Sans",
                sub_char as u32
            );
            let from_char = from.chars().next().expect("source glyph is non-empty");
            assert!(
                face.glyph_index(from_char).is_none(),
                "source glyph {from:?} (U+{:04X}) IS covered by DejaVu Sans — substitution unnecessary",
                from_char as u32
            );
        }
    }
}
