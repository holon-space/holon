use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use blit::Ui;
use blit::input::Input;
use blit::input::Key;
use blit_widget::layout::Align;
use blit_widget::layout::flex;
use holon_api::EntityName;
use holon_api::Value;
use holon_frontend::FrontendSession;
use holon_frontend::ReactiveViewModel;
use holon_frontend::cell::TextOp;
use holon_frontend::editor_caret;
use holon_frontend::editor_view_model::EditorViewModel;
use holon_frontend::operations::OperationIntent;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive::ReactiveEngine;
use holon_tui::keybindings::BindingMode;
use holon_tui::keybindings::KeyKind;
use holon_tui::keybindings::KeyMatch;
use holon_tui::keybindings::Modifiers;
use holon_tui::keybindings::SpecialKey;
use holon_tui::keybindings::{self};

use crate::gfx::ACCENT;
use crate::gfx::Gfx;
use crate::gfx::STATUS_BG;
use crate::gfx::STATUS_FG;
use crate::gfx::Style;
use crate::render::EditableTarget;
use crate::render::RenderCtx;
use crate::render::RenderRegistry;
use crate::render::Surface;
use crate::render::render_view_model;

/// Application state shared by the frame loop, the input pump and the
/// background watch task.
///
/// `current_model` is updated by a background tokio task (subscribing to the
/// engine's `watch_signal`) and read on every build; the task then calls
/// `wake` so the frame loop draws it.
///
/// `last_registry` is rewritten after every painted frame with the
/// selectable regions the walk discovered. The keyboard handler reads it to
/// dispatch the focused region's click intent on Enter.
///
/// `focus_index` tracks which selectable is currently keyboard-focused.
/// `usize::MAX` means "no focus yet" — set on the first frame once the
/// registry is populated.
#[derive(Clone)]
pub struct TuiState {
    pub session: Arc<FrontendSession>,
    pub engine: Arc<ReactiveEngine>,
    pub rt_handle: tokio::runtime::Handle,
    pub status_message: String,
    pub current_model: Arc<Mutex<Arc<ReactiveViewModel>>>,
    pub watch_started: Arc<AtomicBool>,
    pub last_registry: holon_tui::geometry::TuiGeometry,
    pub focus_index: Arc<AtomicUsize>,
    /// Stable (entity_id, kind) of the focused region. Used to keep focus
    /// on the same row when the registry's index order shifts between
    /// renders. Tracking the kind matters because sidebar selectables and
    /// main-panel blocks can share an entity_id (a sidebar entry for a
    /// doc-block has the same id as that doc's first content row when
    /// the doc is a "leaf" page) — without it, reconcile would jump to
    /// the first occurrence regardless of which region the user was
    /// actually navigating.
    pub focus_pin: Arc<Mutex<Option<(String, crate::render::SelectableKind)>>>,
    /// `Some` while the user is editing a Block's inline `editable_text`.
    /// Activated by Enter on a focused `Block` region; canceled by Esc;
    /// committed by Enter (which dispatches a `set_field` intent).
    /// While active, all keystrokes route into the buffer instead of into
    /// the navigation handler.
    pub edit_state: Arc<Mutex<Option<EditState>>>,
    /// Leader-key pending (Space pressed, waiting for chord key).
    pub leader_pending: Arc<AtomicBool>,
    /// Asks the frame loop for a frame; called from any thread.
    pub wake: Arc<dyn Fn() + Send + Sync>,
}

/// Inline edit state, wrapped in an `EditorViewModel` (CRDT-backed).
///
/// Local keystrokes commit to the Loro CRDT via `vm.apply_local()`.
/// There is no "save" action — changes are live. Enter / Alt+s trigger
/// structural operations (split/indent). Esc cancels edit mode but does
/// NOT undo local changes (already committed to CRDT).
///
/// `cursor` is a byte offset into the VM's current text snapshot.
pub struct EditState {
    pub block_id: String,
    pub field: String,
    pub vm: EditorViewModel,
    pub cursor: usize,
}

impl EditState {
    /// The current text. Any other writer may have replaced the text the
    /// cursor was set in, so each use of `cursor` starts here.
    fn synced_text(&mut self) -> String {
        let text = self.vm.current_text().unwrap_or_default();
        self.cursor = editor_caret::clamp_boundary(&text, self.cursor);
        text
    }

    /// What a frame hands to the renderer.
    fn frame_view(&mut self) -> crate::render::EditView {
        let buffer = self.synced_text();
        crate::render::EditView {
            block_id: self.block_id.clone(),
            field: self.field.clone(),
            buffer,
            cursor: self.cursor,
        }
    }
}

/// Sentinel for "no selectable focused yet" stored in `focus_index`.
pub const NO_FOCUS: usize = usize::MAX;

impl std::fmt::Debug for TuiState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TuiState")
            .field("status_message", &self.status_message)
            .finish()
    }
}

/// What the frame loop keeps between frames for one window.
pub struct Screen<C: Gfx> {
    surface: Surface<C>,
    registry: RenderRegistry,
    quit: bool,
}

impl<C: Gfx> Default for Screen<C> {
    fn default() -> Self {
        Self {
            surface: Surface::default(),
            registry: RenderRegistry::default(),
            quit: false,
        }
    }
}

impl<C: Gfx> Screen<C> {
    /// True once an input asked to quit (Ctrl+Q).
    pub fn quit(&self) -> bool {
        self.quit
    }
}

/// One key of an input: a key the shared keybinding table can name, or an
/// edit-buffer key it has no name for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppKey {
    Bound(KeyMatch),
    Delete,
    Home,
    End,
}

/// The keys one input carries. blit merges fast typing into one
/// `Input::Text` run, so each character of the run is one key.
pub fn keys_of<T>(input: &Input<T>) -> Vec<AppKey> {
    match input {
        Input::Text(text) => text
            .chars()
            .map(|c| {
                AppKey::Bound(KeyMatch {
                    key: KeyKind::Char(c),
                    modifiers: Modifiers::default(),
                })
            })
            .collect(),
        Input::Key(key) if key.pressed => {
            let kind = match key.key {
                Key::Character(c) => KeyKind::Char(c),
                Key::ArrowUp => KeyKind::Special(SpecialKey::Up),
                Key::ArrowDown => KeyKind::Special(SpecialKey::Down),
                Key::ArrowLeft => KeyKind::Special(SpecialKey::Left),
                Key::ArrowRight => KeyKind::Special(SpecialKey::Right),
                Key::Enter => KeyKind::Special(SpecialKey::Enter),
                Key::Tab => KeyKind::Special(SpecialKey::Tab),
                Key::Escape => KeyKind::Special(SpecialKey::Esc),
                Key::Backspace => KeyKind::Special(SpecialKey::Backspace),
                Key::Delete => return vec![AppKey::Delete],
                Key::Home => return vec![AppKey::Home],
                Key::End => return vec![AppKey::End],
                _ => return Vec::new(),
            };
            vec![AppKey::Bound(KeyMatch {
                key: kind,
                modifiers: Modifiers {
                    ctrl: key.modifiers.control(),
                    alt: key.modifiers.alt(),
                    shift: key.modifiers.shift(),
                    leader: false,
                },
            })]
        }
        _ => Vec::new(),
    }
}

impl TuiState {
    /// Builds one frame: applies the frame's input, then the title, the
    /// view model and the status bar. Call [`Self::after_paint`] once the
    /// frame is painted.
    pub fn build<C: Gfx>(&mut self, ui: Ui<'_, C>, screen: &mut Screen<C>) {
        ensure_watch_task_started(self);
        for key in keys_of(ui.input()) {
            key_debug(&key);
            if self.handle_key(key) {
                screen.quit = true;
                return;
            }
        }

        let model: Arc<ReactiveViewModel> = self.current_model.lock().unwrap().clone();
        let focus_pin = self.focus_pin.lock().unwrap().clone();
        let edit_view = self
            .edit_state
            .lock()
            .unwrap()
            .as_mut()
            .map(EditState::frame_view);
        // The status message leads: a narrow terminal clips the help, not the
        // message.
        let help_text = format!(
            "{}{} | ^q Exit | ^r Sync | Space · leader (↑↓←→⏎ x) | ↑↓ Move | Tab Panel | Enter Edit",
            C::GAPS,
            self.status_message
        );

        let mut screen_col = ui.layout(flex::column().align(Align::Stretch));
        {
            let mut title = screen_col.child().item(flex::item().height(C::rows(2)));
            C::text(&mut title, "  Holon", Style::new(ACCENT).bold());
        }
        screen_col
            .child()
            .item(flex::item().grow())
            .build(|ui: Ui<'_, C>| {
                let mut row = ui.layout(flex::row().align(Align::Stretch));
                row.child()
                    .item(flex::item().width(C::cols(2)))
                    .build(|_: Ui<'_, C>| {});
                row.child()
                    .item(flex::item().grow())
                    .build(|ui: Ui<'_, C>| {
                        screen.registry = RenderRegistry::default();
                        let mut ctx = RenderCtx::new(
                            &self.engine,
                            &mut screen.registry,
                            focus_pin,
                            &mut screen.surface,
                        )
                        .with_edit(edit_view);
                        render_view_model(ui, &model, &mut ctx);
                    });
            });
        {
            let mut status = screen_col.child().item(flex::item().height(C::rows(1)));
            C::text(
                &mut status,
                &format!("  {help_text}"),
                Style::new(STATUS_FG).on(STATUS_BG),
            );
        }
    }

    /// Installs the painted frame's regions as the keyboard navigation
    /// registry.
    pub fn after_paint<C: Gfx>(&self, screen: &mut Screen<C>) {
        let mut registry = std::mem::take(&mut screen.registry);
        screen.surface.apply_geometry(&mut registry);
        // Collapse double-registered rows (sidebar `tree` rows are registered
        // both as a `Block` by the collection and as a `Selectable` by their
        // `selectable` template) so cursor navigation moves one row per press.
        crate::render::dedup_registry(&mut registry);
        // Re-anchor focus to the same entity_id across frames so the
        // selection stays put when the registry's index order shifts.
        reconcile_focus(self, &registry);
        self.last_registry.install(registry);
    }

    /// Applies one key; returns true when it asks to quit.
    fn handle_key(&mut self, key: AppKey) -> bool {
        if matches!(&key, AppKey::Bound(k) if k.modifiers.ctrl && k.key == KeyKind::Char('q')) {
            return true;
        }

        // While editing, route every other key into the edit buffer.
        if self.edit_state.lock().unwrap().is_some() {
            handle_edit_key(self, &key);
            return false;
        }
        let AppKey::Bound(key) = key else {
            return false;
        };
        let m = key.modifiers;

        if m.ctrl && key.key == KeyKind::Char('r') {
            match self.session.operation_engine() {
                Some(operation_engine) => {
                    tracing::info!("[TUI] Sync triggered (Ctrl+r)");
                    let sync = operation_engine.execute_operation(
                        &EntityName::new("*"),
                        "sync",
                        std::collections::HashMap::new(),
                        holon_api::OpOrigin::User,
                    );
                    self.rt_handle.spawn(async move {
                        match sync.await {
                            Ok(_) => tracing::info!("[TUI] Sync completed"),
                            Err(e) => tracing::error!("[TUI] Sync failed: {}", e),
                        }
                    });
                    self.status_message = "Syncing...".to_string();
                }
                None => {
                    tracing::warn!(
                        "[TUI] Sync unavailable: no operation engine wired (no-Turso session)"
                    );
                    self.status_message = "Sync unavailable (no-Turso session)".to_string();
                }
            }
            return false;
        }

        // Ctrl+T: cycle task state on the focused Block. Mirrors GPUI's
        // Cmd+Enter on a focused editor.
        if m.ctrl && key.key == KeyKind::Char('t') {
            let dispatched = cycle_task_state_on_focused(self);
            self.status_message = if dispatched {
                "Cycled task state".to_string()
            } else {
                "Nothing to cycle".to_string()
            };
            return false;
        }

        // Alt+i / Alt+o: indent / outdent the focused Block. GPUI binds
        // Tab/Shift+Tab to these; TUI Tab is taken by region-switch.
        if m.alt && key.key == KeyKind::Char('i') {
            let dispatched = dispatch_block_op_on_focused(self, "indent");
            self.status_message = if dispatched {
                "Indented".to_string()
            } else {
                "Nothing to indent".to_string()
            };
            return false;
        }
        if m.alt && key.key == KeyKind::Char('o') {
            let dispatched = dispatch_block_op_on_focused(self, "outdent");
            self.status_message = if dispatched {
                "Outdented".to_string()
            } else {
                "Nothing to outdent".to_string()
            };
            return false;
        }

        // Leader key: Space prefixes command chords; the next key decides.
        if self.leader_pending.load(Ordering::Acquire) {
            self.leader_pending.store(false, Ordering::Release);
            self.status_message = "Ready".to_string();
            let chord = KeyMatch {
                key: key.key.clone(),
                modifiers: Modifiers { leader: true, ..m },
            };
            if let Some(action) = keybindings::global()
                .action_for(BindingMode::Navigation, &chord)
                .map(str::to_string)
            {
                run_navigation_action(&action, self);
            }
            return false;
        }
        if key.key == KeyKind::Char(' ') && !m.ctrl && !m.alt {
            self.leader_pending.store(true, Ordering::Release);
            self.status_message =
                "Leader · ↑↓ move block · ←→ indent/outdent · ⏎ edit · x toggle".to_string();
            return false;
        }

        // Up / Down walk selectables WITHIN the active region; Tab /
        // Shift-Tab hop BETWEEN regions.
        match key.key {
            KeyKind::Special(SpecialKey::Down) => advance_focus(self, 1),
            KeyKind::Special(SpecialKey::Up) => advance_focus(self, -1),
            KeyKind::Special(SpecialKey::Tab) => switch_region(self, if m.shift { -1 } else { 1 }),
            // Enter: on a `Selectable` region, dispatch the click intent; on
            // a `Block` region with an inline editable_text, enter edit mode.
            KeyKind::Special(SpecialKey::Enter) => {
                let action = enter_pressed(self);
                self.status_message = action.into();
            }
            _ => {}
        }
        false
    }
}

/// Subscribe to the engine's reactive signal once. Each emission stores the
/// new model, then wakes the frame loop so the view refreshes on CDC.
///
/// The structural-only `watch_signal` doesn't fire on data-only changes, so a
/// 10 Hz ticker also wakes the loop to pick up reactive `data`/`props`/
/// collection updates inside the existing tree.
fn ensure_watch_task_started(state: &TuiState) {
    if state.watch_started.swap(true, Ordering::SeqCst) {
        return;
    }

    let model_holder = state.current_model.clone();
    let engine = state.engine.clone();
    let wake = state.wake.clone();
    state.rt_handle.spawn(async move {
        use futures::StreamExt;
        let root_uri = holon_api::root_layout_block_uri();
        let mut stream = engine.watch(&root_uri);
        while let Some(rvm) = stream.next().await {
            *model_holder.lock().unwrap() = Arc::new(rvm);
            wake();
        }
        tracing::warn!("[TUI] Reactive watch stream ended");
    });

    let wake = state.wake.clone();
    state.rt_handle.spawn(async move {
        // ALLOW(physical_time): a redraw wake only, decides no behaviour
        let mut ticker = tokio::time::interval(tokio::time::Duration::from_millis(100));
        loop {
            ticker.tick().await;
            wake();
        }
    });
}

/// Cycle the focus by `delta` (1 = forward, -1 = backward) WITHIN the current
/// region. Up/Down should feel like walking through the items of the active
/// panel, not jumping out into the sidebar mid-flight. Tab/Shift-Tab is the
/// shortcut that hops between regions (see [`switch_region`]).
///
/// No-op when the registry is empty. When no selectable is focused yet, picks
/// the first selectable in the lowest region.
fn advance_focus(state: &TuiState, delta: i32) {
    let registry = state.last_registry.lock();
    if registry.selectables.is_empty() {
        return;
    }
    let active_region = active_region_of(&registry, state.focus_index.load(Ordering::Acquire));
    let region_indices: Vec<usize> = registry
        .selectables
        .iter()
        .enumerate()
        .filter_map(|(i, sel)| (sel.region == active_region).then_some(i))
        .collect();
    if region_indices.is_empty() {
        return;
    }

    let current = state.focus_index.load(Ordering::Acquire);
    let next = if current == NO_FOCUS {
        if delta >= 0 {
            region_indices[0]
        } else {
            *region_indices.last().unwrap()
        }
    } else {
        let cur_pos = region_indices
            .iter()
            .position(|&i| i == current)
            .unwrap_or(0);
        let n = region_indices.len();
        let next_pos = if delta >= 0 {
            (cur_pos + 1) % n
        } else {
            (cur_pos + n - 1) % n
        };
        region_indices[next_pos]
    };
    state.focus_index.store(next, Ordering::Release);
    let new_pin = registry
        .selectables
        .get(next)
        .map(|sel| (sel.entity_id.clone(), sel.kind));
    *state.focus_pin.lock().unwrap() = new_pin;
}

/// Hop focus to the first selectable of the next/previous top-level region
/// (sidebar → main → drawer → wraps). Bound to Tab / Shift-Tab. No-op when
/// the registry has only one region's worth of selectables.
fn switch_region(state: &TuiState, delta: i32) {
    let registry = state.last_registry.lock();
    if registry.selectables.is_empty() {
        return;
    }
    let mut regions: Vec<usize> = registry.selectables.iter().map(|s| s.region).collect();
    regions.sort_unstable();
    regions.dedup();
    if regions.len() <= 1 {
        return;
    }
    let active_region = active_region_of(&registry, state.focus_index.load(Ordering::Acquire));
    let cur_pos = regions
        .iter()
        .position(|&r| r == active_region)
        .unwrap_or(0);
    let n = regions.len();
    let next_pos = if delta >= 0 {
        (cur_pos + 1) % n
    } else {
        (cur_pos + n - 1) % n
    };
    let target_region = regions[next_pos];
    let Some((idx, sel)) = registry
        .selectables
        .iter()
        .enumerate()
        .find(|(_, s)| s.region == target_region)
    else {
        return;
    };
    state.focus_index.store(idx, Ordering::Release);
    *state.focus_pin.lock().unwrap() = Some((sel.entity_id.clone(), sel.kind));
}

/// Dispatch `block.cycle_task_state` on the currently focused `Block`.
/// Thin wrapper around [`dispatch_block_op_on_focused`].
fn cycle_task_state_on_focused(state: &TuiState) -> bool {
    dispatch_block_op_on_focused(state, "cycle_task_state")
}

/// Every action name `run_navigation_action` has a dispatch arm for.
/// Must stay in lock-step with the match below; the
/// `yaml_actions_all_dispatchable` test asserts no `keybindings.yaml`
/// entry references anything outside this list.
#[cfg(test)]
const NAVIGATION_ACTIONS: &[&str] = &[
    "move_up",
    "move_down",
    "indent",
    "outdent",
    "cycle_task_state",
    "start_editing",
    "go_home",
    "go_back",
    "go_forward",
];

/// Dispatch a YAML-resolved navigation action against the focused
/// state. Updates `status_message` for the user. Action names match
/// the `action:` field of `keybindings.yaml` entries.
fn run_navigation_action(action: &str, state: &mut TuiState) {
    match action {
        "move_up" => {
            let ok = dispatch_block_op_on_focused(state, "move_up");
            state.status_message = if ok {
                "Moved up".into()
            } else {
                "Cannot move up".into()
            };
        }
        "move_down" => {
            let ok = dispatch_block_op_on_focused(state, "move_down");
            state.status_message = if ok {
                "Moved down".into()
            } else {
                "Cannot move down".into()
            };
        }
        "indent" => {
            let ok = dispatch_block_op_on_focused(state, "indent");
            state.status_message = if ok {
                "Indented".into()
            } else {
                "Cannot indent".into()
            };
        }
        "outdent" => {
            let ok = dispatch_block_op_on_focused(state, "outdent");
            state.status_message = if ok {
                "Outdented".into()
            } else {
                "Cannot outdent".into()
            };
        }
        "cycle_task_state" => {
            let ok = dispatch_block_op_on_focused(state, "cycle_task_state");
            state.status_message = if ok {
                "Cycled task state".into()
            } else {
                "Nothing to cycle".into()
            };
        }
        "start_editing" => {
            let result = enter_pressed(state);
            state.status_message = result.into();
        }
        "go_home" => dispatch_navigation_op(state, "go_home", "Home"),
        "go_back" => dispatch_navigation_op(state, "go_back", "Back"),
        "go_forward" => dispatch_navigation_op(state, "go_forward", "Forward"),
        other => {
            state.status_message = format!("Unknown action '{other}' from keybindings.yaml");
        }
    }
}

/// Dispatch a `navigation.<op>` intent for `region: "main"` through
/// the engine. The engine's `maybe_mirror_navigation_focus` keeps
/// `ui_state.focused_block` in sync; the SQL backend handles
/// navigation_history mutation.
fn dispatch_navigation_op(state: &mut TuiState, op_name: &str, label: &str) {
    let mut params = std::collections::HashMap::new();
    params.insert("region".to_string(), Value::String("main".to_string()));
    let intent = OperationIntent::new(
        EntityName::Named("navigation".to_string()),
        op_name.to_string(),
        params,
    );
    state.engine.dispatch_intent(intent);
    state.status_message = label.to_string();
}

/// Under `HOLON_DEBUG_KEYS`, writes `[key] <key>` to stderr for each key a
/// frame handles, as one `write(2)`.
fn key_debug(key: &AppKey) {
    use std::io::Write;
    if std::env::var("HOLON_DEBUG_KEYS").is_err() {
        return;
    }
    let line = format!("[key] {key:?}\n");
    if let Err(e) = std::io::stderr().lock().write_all(line.as_bytes()) {
        tracing::error!("key debug write failed: {e}; line: {line:?}");
    }
}

/// Under `HOLON_DEBUG_CHORD`, writes `[chord] <op_name>: <detail>` to stderr as
/// one `write(2)`, so a concurrent log writer cannot split the line.
fn chord_debug(op_name: &str, detail: std::fmt::Arguments<'_>) {
    use std::io::Write;
    if std::env::var("HOLON_DEBUG_CHORD").is_err() {
        return;
    }
    let line = format!("[chord] {op_name}: {detail}\n");
    if let Err(e) = std::io::stderr().lock().write_all(line.as_bytes()) {
        tracing::error!("chord debug write failed: {e}; line: {line:?}");
    }
}

/// Dispatch a `block.<op_name>` intent (only an `id` param — no `value`,
/// `position`, etc.) against the currently focused `Block` region's entity
/// id. Used by the Ctrl+T / Alt+Right / Alt+Left shortcuts. Returns `true`
/// when an intent fired, `false` for any of: no focus, focus is on a
/// `Selectable` rather than a `Block`, focus_index out of bounds.
fn dispatch_block_op_on_focused(state: &TuiState, op_name: &str) -> bool {
    use crate::render::SelectableKind;

    let registry = state.last_registry.lock();
    let idx = state.focus_index.load(Ordering::Acquire);
    if idx == NO_FOCUS {
        chord_debug(op_name, format_args!("no focus"));
        return false;
    }
    let Some(region) = registry.selectables.get(idx) else {
        chord_debug(op_name, format_args!("focus_index {idx} out of bounds"));
        return false;
    };
    if region.kind != SelectableKind::Block {
        chord_debug(
            op_name,
            format_args!("focused region is {:?}, not Block", region.kind),
        );
        return false;
    }
    let block_id = region.entity_id.clone();
    drop(registry);

    chord_debug(op_name, format_args!("dispatching on block {block_id}"));

    let op = op_name.to_string();
    let mut params = std::collections::HashMap::new();
    params.insert("id".to_string(), Value::String(block_id));
    let intent = OperationIntent::new(EntityName::Named("block".to_string()), op.clone(), params);
    let run = state.engine.dispatch_intent_sync(intent);
    state.rt_handle.spawn(async move {
        if let Err(e) = run.await {
            tracing::error!("{op} failed: {e}");
        }
    });
    true
}

/// Region the currently-focused selectable lives in, or 0 when no focus.
fn active_region_of(registry: &RenderRegistry, focus_idx: usize) -> usize {
    if focus_idx == NO_FOCUS {
        return registry.selectables.first().map(|s| s.region).unwrap_or(0);
    }
    registry
        .selectables
        .get(focus_idx)
        .map(|s| s.region)
        .unwrap_or(0)
}

/// Re-pin focus to the same `entity_id` across renders. If the focused
/// entity_id from the previous render still appears in the new registry,
/// update `focus_index` to its new position. Otherwise fall back to the
/// first `Block` region if any — so initial load and post-`Enter`
/// async re-renders (where the previously-focused block no longer exists
/// because the doc just changed) land the cursor on the first row of the
// ALLOW(fallback): index-0 default below is intentional and obvious from
// the function logic (an empty registry has no rows to focus). Note:
// `NO_FOCUS` is the explicit empty sentinel so the choice is disclosed.
/// active doc. Final default: index 0 (or NO_FOCUS if empty).
fn reconcile_focus(state: &TuiState, registry: &RenderRegistry) {
    use crate::render::SelectableKind;

    let len = registry.selectables.len();
    if len == 0 {
        state.focus_index.store(NO_FOCUS, Ordering::Release);
        *state.focus_pin.lock().unwrap() = None;
        return;
    }

    let pinned = state.focus_pin.lock().unwrap().clone();
    if let Some((pinned_id, pinned_kind)) = &pinned {
        if let Some((idx, _)) = registry
            .selectables
            .iter()
            .enumerate()
            .find(|(_, sel)| sel.kind == *pinned_kind && &sel.entity_id == pinned_id)
        {
            state.focus_index.store(idx, Ordering::Release);
            return;
        }
    }

    // Pinned entity gone (or first render) — prefer first Block over
    // first overall, so a freshly-opened doc lands on its first row
    // rather than back at the first sidebar entry. Falls through to
    // idx 0 only when no Block exists.
    let fallback_idx = registry
        .selectables
        .iter()
        .position(|sel| sel.kind == SelectableKind::Block)
        .unwrap_or(0);
    state.focus_index.store(fallback_idx, Ordering::Release);
    let region = &registry.selectables[fallback_idx];
    *state.focus_pin.lock().unwrap() = Some((region.entity_id.clone(), region.kind));
}

/// What just happened when the user pressed Enter. The discriminant doubles
/// as the status-bar message — see [`EnterAction::into`].
enum EnterAction {
    Activated,
    EnteredEdit,
    Nothing,
}

impl From<EnterAction> for String {
    fn from(a: EnterAction) -> Self {
        match a {
            EnterAction::Activated => "Activated".to_string(),
            EnterAction::EnteredEdit => "Editing — Esc to cancel, Enter to save".to_string(),
            EnterAction::Nothing => "Nothing focused".to_string(),
        }
    }
}

/// Decision computed from a render registry + focus index, with no engine
/// or async dependencies. Lets `enter_pressed` be unit-tested without
/// constructing a full `TuiState`.
#[derive(Debug)]
enum EnterDecision {
    Nothing,
    DispatchSelectable(OperationIntent),
    EnterEdit(EditableTarget),
}

/// Pure decision: given the focused region's shape, what should
/// `enter_pressed` do? See `decide_enter_action_*` tests.
fn decide_enter_action(registry: &RenderRegistry, idx: usize) -> EnterDecision {
    use crate::render::SelectableKind;

    if idx == NO_FOCUS {
        return EnterDecision::Nothing;
    }
    let Some(region) = registry.selectables.get(idx) else {
        return EnterDecision::Nothing;
    };
    if region.kind == SelectableKind::Selectable {
        return match region.intent.clone() {
            Some(intent) => EnterDecision::DispatchSelectable(intent),
            None => EnterDecision::Nothing,
        };
    }
    match region.editable.clone() {
        Some(target) => EnterDecision::EnterEdit(target),
        None => EnterDecision::Nothing,
    }
}

/// Called when the user presses Enter outside edit mode. Three branches:
///
/// 1. Focused region is a `Selectable` (sidebar entry): dispatch its click
///    intent — same path GPUI's mouse-down uses. Drops the focus pin so
///    `reconcile_focus` lands on the new doc's first Block on the next render.
/// 2. Focused region is a `Block` with an inline `editable_text`: seed
///    `edit_state` from the editable's current content. The next render will
///    paint the buffer + cursor.
/// 3. Nothing focused or focused Block has no editable target: no-op.
fn enter_pressed(state: &mut TuiState) -> EnterAction {
    let decision = {
        let registry = state.last_registry.lock();
        let idx = state.focus_index.load(Ordering::Acquire);
        decide_enter_action(&registry, idx)
    };
    let target = match decision {
        EnterDecision::Nothing => return EnterAction::Nothing,
        EnterDecision::DispatchSelectable(intent) => {
            state.engine.dispatch_intent(intent);
            *state.focus_pin.lock().unwrap() = None;
            return EnterAction::Activated;
        }
        EnterDecision::EnterEdit(target) => target,
    };

    // Focus the block being edited by setting the in-memory authority
    // directly (ADR 0010) — no `editor_cursor` write. Without this,
    // chord-resolution (`bubble_input_oneshot`) and any consumer of
    // `ui_state.focused_block` see stale focus, breaking keybindings on the
    // freshly-opened editor.
    // ALLOW(entity_uri_from_raw): boundary — `target.block_id` is the focused
    // row id (a `String`); parse once here before handing a typed URI to the
    // cell registry.
    let target_uri = holon_api::EntityUri::from_raw(&target.block_id);
    state.engine.set_focus(Some(target_uri.clone()));
    let cell = match state.engine.editable_text(&target_uri, &target.field) {
        Ok(c) => c,
        Err(e) => {
            state.status_message = format!("editable text unavailable: {e}");
            return EnterAction::Nothing;
        }
    };
    let mut vm = EditorViewModel::new(
        Vec::new(),
        Vec::new(),
        std::collections::HashMap::new(),
        target.field.clone(),
        cell.current(),
    );
    vm.attach_cell(cell);
    let cursor = vm.current_text().unwrap_or_default().len();
    // Snapshot a remote-delta stream BEFORE moving the VM into EditState.
    // The stream is an independent broadcast subscription, so the VM can
    // still be moved.
    let remote_stream = vm.remote_deltas();
    let block_id_for_task = target.block_id.clone();
    let field_for_task = target.field.clone();
    *state.edit_state.lock().unwrap() = Some(EditState {
        block_id: target.block_id,
        field: target.field,
        vm,
        cursor,
    });
    // Spawn the remote-delta consumer. It exits when the user leaves
    // edit mode or switches to a different block/field. Redraws are
    // picked up by the existing 100 ms periodic ticker in
    // ensure_watch_task_started, so we only need to keep cursor + text
    // in sync here.
    let edit_state_arc = state.edit_state.clone();
    state.rt_handle.spawn(async move {
        let Some(mut stream) = remote_stream else {
            return;
        };
        use futures::StreamExt;
        while stream.next().await.is_some() {
            let mut guard = edit_state_arc.lock().unwrap();
            match guard.as_mut() {
                Some(es) if es.block_id == block_id_for_task && es.field == field_for_task => {
                    es.synced_text();
                }
                _ => break,
            }
        }
    });
    EnterAction::EnteredEdit
}

/// What one key does to the edit buffer at byte offset `cursor` of
/// `current`. Hardware keys and the on-screen keyboard both reach the buffer
/// only through this decision.
#[derive(Debug)]
pub(crate) enum BufferEdit {
    Text { op: TextOp, cursor: usize },
    Cursor(usize),
    Exit(EditExit),
    Ignored,
}

/// How a key ends edit mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EditExit {
    /// Esc or Enter: leave edit mode.
    Leave,
    /// Ctrl+x: split the block at the cursor.
    Split,
    /// Backspace at column 0: join with the previous sibling.
    Join,
}

pub(crate) fn edit_buffer(current: &str, cursor: usize, key: &AppKey) -> BufferEdit {
    let key = match key {
        AppKey::Delete if cursor < current.len() => {
            return BufferEdit::Text {
                op: delete_forward_op(current, cursor),
                cursor,
            };
        }
        AppKey::Delete => return BufferEdit::Ignored,
        AppKey::Home => return BufferEdit::Cursor(0),
        AppKey::End => return BufferEdit::Cursor(current.len()),
        AppKey::Bound(key) => key,
    };
    let alt = key.modifiers.alt;
    let ctrl_key = key.modifiers.ctrl;
    match &key.key {
        KeyKind::Special(SpecialKey::Esc | SpecialKey::Enter) => BufferEdit::Exit(EditExit::Leave),
        KeyKind::Char('x') if ctrl_key => BufferEdit::Exit(EditExit::Split),
        KeyKind::Special(SpecialKey::Backspace) if cursor == 0 => BufferEdit::Exit(EditExit::Join),
        KeyKind::Special(SpecialKey::Backspace) => {
            let (op, cursor) = backspace_op(current, cursor);
            BufferEdit::Text { op, cursor }
        }
        KeyKind::Special(SpecialKey::Left) if cursor > 0 => {
            BufferEdit::Cursor(prev_char_boundary(current, cursor))
        }
        KeyKind::Special(SpecialKey::Right) if cursor < current.len() => {
            BufferEdit::Cursor(next_char_boundary(current, cursor))
        }
        // Control characters arrive beside their special key on some
        // terminals; Alt/Ctrl chords other than Ctrl+x are never literal text.
        KeyKind::Char(c) if !c.is_control() && !alt && !ctrl_key => {
            let mut buf = [0u8; 4];
            let (op, cursor) = insert_op(current, cursor, c.encode_utf8(&mut buf));
            BufferEdit::Text { op, cursor }
        }
        _ => BufferEdit::Ignored,
    }
}

/// Applies one key to the edit buffer. `Some` when the key ends edit mode;
/// the caller then closes the editor and runs the structural operation.
fn edit_key(edit_state: &mut EditState, key: &AppKey) -> Option<EditExit> {
    let current = edit_state.synced_text();
    match edit_buffer(&current, edit_state.cursor, key) {
        BufferEdit::Text { op, cursor } => {
            let shown = format!("{op:?}");
            if let Err(e) = edit_state.vm.apply_local(op) {
                tracing::error!("MutableText {shown} failed: {e}");
            }
            edit_state.cursor = cursor;
        }
        BufferEdit::Cursor(cursor) => edit_state.cursor = cursor,
        BufferEdit::Ignored => {}
        BufferEdit::Exit(exit) => return Some(exit),
    }
    None
}

/// Edit-mode key handler. Routes keystrokes into MutableText (CRDT-backed).
/// Changes are committed to Loro immediately — no flush/save step needed.
/// Enter / Alt+s / Backspace-at-0 trigger structural operations without a
/// prior set_field because the CRDT→SQL CDC pipeline already propagates
/// every keystroke.
fn handle_edit_key(state: &mut TuiState, key: &AppKey) {
    let mut edit = state.edit_state.lock().unwrap();
    let Some(edit_state) = edit.as_mut() else {
        return;
    };
    let Some(exit) = edit_key(edit_state, key) else {
        return;
    };
    let block_id = edit_state.block_id.clone();
    let cursor = edit_state.cursor as i64;
    *edit = None;
    drop(edit);

    match exit {
        EditExit::Leave => state.status_message = "Edit exited".to_string(),
        EditExit::Split => {
            // With MutableText the content is already committed to CRDT,
            // so no pre-flush is needed — just dispatch.
            let mut params = std::collections::HashMap::new();
            params.insert("id".to_string(), Value::String(block_id));
            params.insert("position".to_string(), Value::Integer(cursor));
            let split = OperationIntent::new(
                EntityName::Named("block".to_string()),
                "split_block".to_string(),
                params,
            );
            let run = state.engine.dispatch_intent_sync(split);
            state.rt_handle.spawn(async move {
                if let Err(e) = run.await {
                    tracing::error!("split_block failed: {e}");
                }
            });
            state.status_message = "Split block".to_string();
        }
        EditExit::Join => {
            let mut params = std::collections::HashMap::new();
            params.insert("id".to_string(), Value::String(block_id));
            params.insert("position".to_string(), Value::Integer(0));
            let join = OperationIntent::new(
                EntityName::Named("block".to_string()),
                "join_block".to_string(),
                params,
            );
            let run = state.engine.dispatch_intent_sync(join);
            state.rt_handle.spawn(async move {
                if let Err(e) = run.await {
                    tracing::error!("join_block failed: {e}");
                }
            });
            state.status_message = "Join block".to_string();
        }
    }
}

/// Build the codepoint-indexed `TextOp` for Backspace at byte offset
/// `cursor` (a char boundary, > 0). `TextOp` positions are codepoints
/// (Loro's addressing), while the TUI cursor is a byte offset — the
/// conversion here is the seam between the two units. Returns the op
/// and the new byte cursor.
fn backspace_op(current: &str, cursor: usize) -> (TextOp, usize) {
    let prev = prev_char_boundary(current, cursor);
    (
        TextOp::Delete {
            pos_codepoint: editor_caret::byte_to_codepoint(current, prev),
            len_codepoint: editor_caret::codepoint_len(current, prev, cursor),
        },
        prev,
    )
}

/// Build the codepoint-indexed `TextOp` for forward Delete at byte offset
/// `cursor` (a char boundary, < `current.len()`). The byte cursor stays put.
fn delete_forward_op(current: &str, cursor: usize) -> TextOp {
    let next = next_char_boundary(current, cursor);
    TextOp::Delete {
        pos_codepoint: editor_caret::byte_to_codepoint(current, cursor),
        len_codepoint: editor_caret::codepoint_len(current, cursor, next),
    }
}

/// Build the codepoint-indexed `TextOp` inserting `s` at byte offset
/// `cursor` (a char boundary). Returns the op and the new byte cursor.
fn insert_op(current: &str, cursor: usize, s: &str) -> (TextOp, usize) {
    (
        TextOp::Insert {
            pos_codepoint: editor_caret::byte_to_codepoint(current, cursor),
            text: s.to_string(),
        },
        cursor + s.len(),
    )
}

/// Find the byte offset of the char boundary strictly before `from` in `s`.
/// Returns 0 if the prefix is empty. Walks UTF-8 backwards using the
/// `is_char_boundary` predicate so we don't slice into the middle of a
/// multibyte sequence.
fn prev_char_boundary(s: &str, from: usize) -> usize {
    let mut i = from.saturating_sub(1);
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// A terminal-less frame loop over blit-tui's renderer: the same build,
/// layout, paint and [`TuiState::after_paint`] as the terminal loop, with the
/// screen read back as plain text.
pub struct HeadlessScreen {
    tree: blit::Tree<blit_tui::TuiContext>,
    context: blit_tui::TuiContext,
    screen: Screen<blit_tui::TuiContext>,
    size: blit::PhysicalSize,
    frames: u32,
}

impl HeadlessScreen {
    pub fn new(columns: u16, rows: u16) -> Self {
        Self {
            tree: blit::Tree::default(),
            context: blit_tui::TuiContext::new(blit_tui::TuiRenderer::new(
                blit_tui::RendererConfig::new().columns(columns).rows(rows),
            )),
            screen: Screen::default(),
            size: blit::PhysicalSize::new(i32::from(columns), i32::from(rows)),
            frames: 0,
        }
    }

    /// Builds and paints one frame that carries `input`.
    pub fn frame(&mut self, state: &mut TuiState, input: Input<i32>) {
        let mut screen = std::mem::take(&mut self.screen);
        self.draw(input, |ui| state.build(ui, &mut screen));
        self.screen = screen;
        state.after_paint(&mut self.screen);
    }

    fn draw(&mut self, input: Input<i32>, build: impl FnOnce(Ui<'_, blit_tui::TuiContext>)) {
        self.frames += 1;
        // A frame counter, not the clock: no widget here animates.
        let now = std::time::Duration::from_millis(u64::from(self.frames) * 16);
        let cx = &mut self.context;
        cx.store.clear();
        self.tree
            .build(cx, blit::FrameInfo::new(self.size), now, input, build);
        self.tree.layout(cx);
        cx.renderer.begin_frame();
        self.tree.paint(
            cx,
            |cx, area, _| cx.renderer.push_clip(area),
            |cx| cx.renderer.pop_clip(),
        );
        cx.store.clear();
        cx.renderer.end_frame();
    }

    pub fn plain_text(&self) -> String {
        self.context.renderer.plain_text()
    }

    /// True once an input asked to quit (Ctrl+Q).
    pub fn quit(&self) -> bool {
        self.screen.quit()
    }

    pub fn live_block_interprets(&self) -> u64 {
        self.screen.surface.live_block_interprets()
    }

    pub fn forget_live_blocks(&mut self) {
        self.screen.surface.forget_live_blocks();
    }
}

/// Find the byte offset of the char boundary strictly after `from` in `s`.
/// Returns `s.len()` if `from` is already at the end.
fn next_char_boundary(s: &str, from: usize) -> usize {
    let mut i = from + 1;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i.min(s.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::EditableTarget;
    use crate::render::RenderRegistry;
    use crate::render::SelectableKind;
    use crate::render::SelectableRegion;

    fn region_block(entity_id: &str, editable: Option<EditableTarget>) -> SelectableRegion {
        SelectableRegion {
            entity_id: entity_id.to_string(),
            intent: None,
            kind: SelectableKind::Block,
            region: 0,
            editable,
            bounds: crate::gfx::CellRect {
                start_row: 0,
                start_col: 0,
                rows: 1,
                cols: 1,
            },
            widget_type: "live_block".to_string(),
            displayed_text: None,
        }
    }

    fn region_selectable(entity_id: &str, intent: Option<OperationIntent>) -> SelectableRegion {
        SelectableRegion {
            entity_id: entity_id.to_string(),
            intent,
            kind: SelectableKind::Selectable,
            region: 0,
            editable: None,
            bounds: crate::gfx::CellRect {
                start_row: 0,
                start_col: 0,
                rows: 1,
                cols: 1,
            },
            widget_type: "selectable".to_string(),
            displayed_text: None,
        }
    }

    fn editable_for(block_id: &str) -> EditableTarget {
        EditableTarget {
            block_id: block_id.to_string(),
            field: "content".to_string(),
            current_content: "hello".to_string(),
        }
    }

    /// One kept node over three frames of one screen. Not drawn:
    /// `row_notices_follow_the_bus` draws the words, this adds the paint.
    #[test]
    fn a_kept_notice_paints_its_words_only_while_the_bus_has_them() {
        use std::collections::HashMap;

        use futures::FutureExt;
        use holon_conditions::Condition;
        use holon_conditions::ConditionBus;
        use holon_conditions::ConditionKind;
        use holon_frontend::ReactiveViewModel;
        use holon_frontend::row_notices::RowNotices;

        let bus = Arc::new(ConditionBus::new());
        let notices = Arc::new(RowNotices::default());
        let mut follow = std::pin::pin!(Arc::clone(&notices).follow(Arc::clone(&bus)));
        let node = ReactiveViewModel {
            notice: Some(notices.listen("block:waiter")),
            ..ReactiveViewModel::from_widget("badge", HashMap::new())
        };
        let mut screen = HeadlessScreen::new(120, 6);
        let mut paint = || {
            screen.draw(Input::default(), |ui| {
                crate::render::render_badge(ui, &node)
            });
            screen.plain_text().trim().to_string()
        };
        assert_eq!(paint(), "");

        let targets = vec!["block:other".to_string()];
        let conditions = [
            ConditionKind::RequiredTargetMissing {
                targets: targets.clone(),
            },
            ConditionKind::RequirementCircle { members: targets },
        ]
        .map(|reason| Condition {
            subject: "block:waiter".to_string(),
            reason,
        });
        for condition in &conditions {
            bus.emit(condition.clone());
        }
        assert!(follow.as_mut().now_or_never().is_none());
        let painted = paint();
        assert_eq!(painted.lines().count(), conditions.len(), "{painted}");
        for condition in &conditions {
            let words = condition.reason.profile().label();
            assert!(painted.contains(words), "{words:?} is not in {painted}");
        }

        for condition in &conditions {
            bus.clear(&condition.condition_key());
        }
        assert!(follow.as_mut().now_or_never().is_none());
        assert_eq!(paint(), "");
    }

    #[test]
    fn decide_enter_action_no_focus_returns_nothing() {
        let registry = RenderRegistry::default();
        assert!(matches!(
            decide_enter_action(&registry, NO_FOCUS),
            EnterDecision::Nothing
        ));
    }

    #[test]
    fn decide_enter_action_idx_out_of_bounds_returns_nothing() {
        let registry = RenderRegistry::default();
        assert!(matches!(
            decide_enter_action(&registry, 0),
            EnterDecision::Nothing
        ));
    }

    #[test]
    fn decide_enter_action_block_with_editable_returns_enter_edit() {
        let mut registry = RenderRegistry::default();
        registry
            .selectables
            .push(region_block("block:foo", Some(editable_for("block:foo"))));
        match decide_enter_action(&registry, 0) {
            EnterDecision::EnterEdit(target) => {
                assert_eq!(target.block_id, "block:foo");
                assert_eq!(target.field, "content");
            }
            other => panic!("expected EnterEdit, got {other:?}"),
        }
    }

    #[test]
    fn decide_enter_action_block_without_editable_returns_nothing() {
        let mut registry = RenderRegistry::default();
        registry.selectables.push(region_block("block:foo", None));
        assert!(matches!(
            decide_enter_action(&registry, 0),
            EnterDecision::Nothing
        ));
    }

    #[test]
    fn decide_enter_action_selectable_with_intent_returns_dispatch() {
        let mut registry = RenderRegistry::default();
        let intent = OperationIntent::new(
            EntityName::Named("navigation".to_string()),
            "navigate_focus".to_string(),
            Default::default(),
        );
        registry
            .selectables
            .push(region_selectable("doc:bar", Some(intent.clone())));
        match decide_enter_action(&registry, 0) {
            EnterDecision::DispatchSelectable(got) => {
                assert_eq!(got.op_name, intent.op_name);
            }
            other => panic!("expected DispatchSelectable, got {other:?}"),
        }
    }

    #[test]
    fn decide_enter_action_selectable_without_intent_returns_nothing() {
        let mut registry = RenderRegistry::default();
        registry
            .selectables
            .push(region_selectable("doc:bar", None));
        assert!(matches!(
            decide_enter_action(&registry, 0),
            EnterDecision::Nothing
        ));
    }

    /// Regression for the `enter_pressed` focus contract: entering edit mode
    /// on a Block region must carry that block's id, so `enter_pressed` can
    /// `set_focus` the in-memory authority (ADR 0010). Without the right id,
    /// `focused_block` stays stale → chord-resolution (`bubble_input_oneshot`)
    /// and any `ui_state.focused_block` consumer see the wrong block, breaking
    /// keybindings on the freshly-opened editor.
    #[test]
    fn enter_edit_decision_carries_block_id_for_focus() {
        let mut registry = RenderRegistry::default();
        registry.selectables.push(region_block(
            "block:editor-focus-target",
            Some(editable_for("block:editor-focus-target")),
        ));
        let decision = decide_enter_action(&registry, 0);
        let target = match decision {
            EnterDecision::EnterEdit(t) => t,
            other => panic!("expected EnterEdit, got {other:?}"),
        };
        assert_eq!(target.block_id, "block:editor-focus-target");
    }

    /// Every action declared in `keybindings.yaml` must have a dispatch
    /// arm in `run_navigation_action` — a YAML entry nothing dispatches
    /// is dead config that misdocuments the TUI's behavior.
    #[test]
    fn yaml_actions_all_dispatchable() {
        for action in keybindings::global().actions(BindingMode::Navigation) {
            assert!(
                NAVIGATION_ACTIONS.contains(&action),
                "keybindings.yaml binds action '{action}' but run_navigation_action has no arm \
                 for it"
            );
        }
    }

    // ── TextOp construction: byte cursor → codepoint positions ──────
    //
    // TextOp is codepoint-indexed (Loro addressing); the TUI cursor is a
    // byte offset. These pin the conversion on multibyte content, where
    // the two units diverge ("héllo" = 6 bytes, 5 codepoints).

    #[test]
    fn insert_op_converts_byte_cursor_to_codepoints() {
        let text = "héllo";
        let (op, new_cursor) = insert_op(text, text.len(), "x");
        match op {
            TextOp::Insert {
                pos_codepoint,
                text,
            } => {
                assert_eq!(pos_codepoint, 5);
                assert_eq!(text, "x");
            }
            other => panic!("expected Insert, got {other:?}"),
        }
        assert_eq!(new_cursor, 7);
    }

    #[test]
    fn backspace_op_over_multibyte_char_deletes_one_codepoint() {
        let text = "héllo";
        // Cursor right after 'é' (byte 3).
        let (op, new_cursor) = backspace_op(text, 3);
        match op {
            TextOp::Delete {
                pos_codepoint,
                len_codepoint,
            } => {
                assert_eq!(pos_codepoint, 1);
                assert_eq!(len_codepoint, 1);
            }
            other => panic!("expected Delete, got {other:?}"),
        }
        assert_eq!(new_cursor, 1);
    }

    #[test]
    fn delete_forward_op_after_multibyte_prefix() {
        let text = "héllo";
        // Cursor after 'é' (byte 3), deleting the following 'l'.
        match delete_forward_op(text, 3) {
            TextOp::Delete {
                pos_codepoint,
                len_codepoint,
            } => {
                assert_eq!(pos_codepoint, 2);
                assert_eq!(len_codepoint, 1);
            }
            other => panic!("expected Delete, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod burst_tests {
    use blit::input::Input;
    use holon_frontend::cell::TextOp;
    use proptest::prelude::*;

    use super::AppKey;
    use super::KeyKind;
    use super::insert_op;
    use super::keys_of;

    fn apply(text: &mut String, op: TextOp) {
        let TextOp::Insert {
            pos_codepoint,
            text: inserted,
        } = op
        else {
            panic!("typing produced {op:?}");
        };
        let at = text
            .char_indices()
            .nth(pos_codepoint)
            .map_or(text.len(), |(i, _)| i);
        text.insert_str(at, &inserted);
    }

    /// blit hands a burst of typing over as `Input::Text` runs of any length;
    /// each character must reach the buffer once, in order, at the cursor.
    fn type_runs(before: &str, cursor_chars: usize, runs: &[String]) -> String {
        let mut text = before.to_string();
        let mut cursor = before
            .char_indices()
            .nth(cursor_chars)
            .map_or(before.len(), |(i, _)| i);
        for run in runs {
            for key in keys_of(&Input::<i32>::Text(run.clone())) {
                let AppKey::Bound(key) = key else {
                    panic!("text run produced {key:?}");
                };
                assert!(!key.modifiers.ctrl && !key.modifiers.alt && !key.modifiers.shift);
                let KeyKind::Char(c) = key.key else {
                    panic!("text run produced {:?}", key.key);
                };
                let (op, next) = insert_op(&text, cursor, &c.to_string());
                apply(&mut text, op);
                cursor = next;
            }
        }
        text
    }

    fn check(before: &str, cursor_chars: usize, runs: &[String]) {
        let typed: String = runs.concat();
        let split = before
            .char_indices()
            .nth(cursor_chars)
            .map_or(before.len(), |(i, _)| i);
        let want = format!("{}{typed}{}", &before[..split], &before[split..]);
        assert_eq!(type_runs(before, cursor_chars, runs), want);
    }

    #[test]
    fn a_burst_longer_than_blits_key_buffer_arrives_whole() {
        let burst: String = "ab€d🙂".chars().cycle().take(301).collect();
        check("", 0, std::slice::from_ref(&burst));
        check("héllo", 2, &[burst]);
    }

    proptest! {
        #[test]
        fn typed_runs_land_at_the_cursor_in_order(
            before in "[a-zé🙂 ]{0,12}",
            cursor in 0usize..13,
            runs in prop::collection::vec("[a-zA-Z0-9é€🙂 .,]{1,80}", 1..5),
        ) {
            let cursor = cursor.min(before.chars().count());
            check(&before, cursor, &runs);
        }
    }
}

#[cfg(test)]
mod outside_edit_pbt {
    use holon_frontend::pbt_edit_keys::Exit;
    use holon_frontend::pbt_edit_keys::KeyEditor;
    use holon_frontend::pbt_edit_keys::Stroke;
    use holon_frontend::pbt_edit_keys::check_keys_after_an_outside_edit;

    use super::*;

    impl KeyEditor for EditState {
        fn open(vm: EditorViewModel, cursor: usize) -> Self {
            EditState {
                block_id: "block:edited".to_string(),
                field: "content".to_string(),
                vm,
                cursor,
            }
        }

        fn on_remote_delta(&mut self) {
            self.synced_text();
        }

        fn press(&mut self, stroke: Stroke) -> Option<Exit> {
            let bound = |key, ctrl| {
                AppKey::Bound(KeyMatch {
                    key,
                    modifiers: Modifiers {
                        ctrl,
                        ..Modifiers::default()
                    },
                })
            };
            let special = |key| bound(KeyKind::Special(key), false);
            let key = match stroke {
                Stroke::Char(c) => bound(KeyKind::Char(c), false),
                Stroke::Backspace => special(SpecialKey::Backspace),
                Stroke::Delete => AppKey::Delete,
                Stroke::Left => special(SpecialKey::Left),
                Stroke::Right => special(SpecialKey::Right),
                Stroke::Home => AppKey::Home,
                Stroke::End => AppKey::End,
                Stroke::Enter => special(SpecialKey::Enter),
                Stroke::CtrlX => bound(KeyKind::Char('x'), true),
            };
            edit_key(self, &key).map(|exit| match exit {
                EditExit::Leave => Exit::Leave,
                EditExit::Split => Exit::Split,
                EditExit::Join => Exit::Join,
            })
        }

        fn frame(&mut self) -> (String, usize) {
            let view = self.frame_view();
            (view.buffer, view.cursor)
        }

        fn cursor(&self) -> usize {
            self.cursor
        }
    }

    #[test]
    fn keys_after_an_outside_edit_act_at_a_character_boundary() {
        check_keys_after_an_outside_edit::<EditState>();
    }
}
