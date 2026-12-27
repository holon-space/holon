//! `UserDriver` trait — frontend-agnostic abstraction for dispatching UI
//! mutations through the same code paths a real user exercises.
//!
//! `ReactiveEngineDriver` dispatches via `BuilderServices::dispatch_intent`
//! — the same path that GPUI click handlers and key-chord handlers use.
//! Also owns a `HeadlessInputRouter` that stores per-block content
//! snapshots for cross-block input routing.
//!
//! Frontend-specific drivers live alongside their frontend:
//!
//! - `DirectUserDriver` (in `holon-integration-tests`) — calls
//!   `BackendEngine::execute_operation` directly. Legacy PBT path.
//! - `GpuiUserDriver` (in `frontends/gpui`) — dispatches `InteractionEvent`s on
//!   the MCP `interaction_tx` channel. Works off-screen, doesn't touch the OS
//!   cursor.
//! - `FlutterUserDriver` (in `frontends/flutter`) — calls DartFnFuture
//!   callbacks.
//!
//! The `send_key_chord` method is the user-verb entry point — the way
//! tests simulate a real key press. The default impl uses
//! `bubble_input_oneshot` to DFS the tree and match keybindings.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::KeyChord;
use holon_api::Value;

use crate::input::InputAction;
use crate::input::WidgetInput;
use crate::operations::OperationIntent;
use crate::reactive::BuilderServices;
use crate::reactive::ReactiveEngine;
use crate::reactive_view_model::ReactiveViewModel;
use crate::row_origin::RowOrigin;

/// The operation a `draggable` or `drop_zone` node offers: the one among its
/// `operations` named `op`, the widget's stamped `op`. `None` means the widget
/// offers no drag or drop — its row is not offered the operation, so the write
/// tier would refuse it.
pub fn drag_drop_operation<'a>(
    operations: &'a [holon_api::render_types::OperationWiring],
    op: &str,
) -> Option<&'a holon_api::render_types::OperationWiring> {
    let mut named = operations.iter().filter(|w| w.descriptor.name == op);
    let bound = named.next();
    assert!(
        named.next().is_none(),
        "a drag/drop widget binds one `{op}`, got several: {:?}",
        operations
            .iter()
            .map(|w| (
                w.descriptor.entity_name.as_str(),
                w.descriptor.name.as_str()
            ))
            .collect::<Vec<_>>()
    );
    bound
}

/// [`drag_drop_operation`] of a `draggable` / `drop_zone` node.
pub fn node_drag_drop_operation(
    node: &ReactiveViewModel,
) -> Option<&holon_api::render_types::OperationWiring> {
    let op = node
        .prop_str("op")
        .expect("a drag/drop widget stamps the `op` it binds");
    drag_drop_operation(&node.operations, &op)
}

/// Param key for the source block id on a drop dispatch.
pub const DROP_SOURCE_PARAM: &str = "id";

/// Param key for the target (new parent) block id on a drop dispatch.
pub const DROP_TARGET_PARAM: &str = "parent_id";

/// Build the `OperationIntent` that a drop zone widget dispatches when a
/// drag is released on it. Production GPUI `drop_zone` and the headless
/// `UserDriver::drop_entity` default impl both call this. `operation` is the
/// zone's bound operation ([`drag_drop_operation`]).
///
/// `None` when the drop lands on its own source: `move_block{id: S,
/// parent_id: S}` would make a block its own parent, and whether the engine
/// rejects it is beside the point — the frontend must not send it. The guard
/// lives here so every drop path holds it, not just the ones that remembered.
pub fn build_drop_intent(
    source_id: &EntityUri,
    target_id: &EntityUri,
    operation: &holon_api::render_types::OperationDescriptor,
) -> Option<OperationIntent> {
    if source_id == target_id {
        tracing::info!(
            block_id = %source_id,
            "drop_zone: drop on self — no-op"
        );
        return None;
    }
    let mut params = HashMap::new();
    params.insert(
        DROP_SOURCE_PARAM.into(),
        Value::String(source_id.to_string()),
    );
    params.insert(
        DROP_TARGET_PARAM.into(),
        Value::String(target_id.to_string()),
    );
    Some(OperationIntent::new(
        operation.entity_name.clone(),
        operation.name.clone(),
        params,
    ))
}

use crate::focus_path::walk_tree;

/// What a driver's `state_toggle` verb does when it is issued a second time
/// against a view whose projection has not caught up with the first issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateToggleVerb {
    /// The verb derives an absolute target from the view it resolved, so a
    /// re-issue against a stale view writes the keyword already stored and
    /// cannot advance the cycle twice.
    Idempotent,
    /// The verb reads the prior keyword off the authority and moves one step in
    /// the ring, so every issue — including one against a stale view — is a
    /// real extra step.
    Advancing,
}

/// How UI mutations are dispatched to the system under test.
///
/// Backend PBTs use `ReactiveEngineDriver` (same path as GPUI).
/// Flutter tests provide a `FlutterUserDriver` that calls Dart callbacks
/// which drive WidgetTester interactions.
#[async_trait::async_trait]
pub trait UserDriver: Send + Sync {
    /// Synthetic dispatch — directly execute a UI operation without going
    /// through the key-chord / click / focus pipeline. Prefer the user verbs
    /// `send_key_chord` / `click_entity` / `type_text` whenever a real
    /// gesture exists.
    ///
    /// Legitimate uses:
    /// - PBT fuzz targets (e.g. `block::update` with random content) that have
    ///   no corresponding keybinding and are synthetic by design.
    /// - Concurrent-mutation race tests whose timing depends on synchronous
    ///   dispatch.
    /// - Fallbacks when a native UI driver couldn't handle an input.
    /// - Flutter FFI entry where the Dart side hasn't wrapped the user verbs
    ///   yet.
    ///
    /// If you're reaching for this because a test is easier to write
    /// synthetically than through the real pipeline, stop — either add a
    /// keybinding or use `type_text` / `click_entity`.
    ///
    /// Formerly named `apply_ui_mutation`, renamed in plan
    /// `deep-humming-crane.md` F10 to make the intent explicit.
    async fn synthetic_dispatch(
        &self,
        entity: &str,
        op: &str,
        params: HashMap<String, Value>,
    ) -> Result<()>;

    /// Dispatch an `OperationIntent` — convenience wrapper around
    /// `synthetic_dispatch`.
    async fn apply_intent(&self, intent: OperationIntent) -> Result<()> {
        self.synthetic_dispatch(intent.entity_name.as_str(), &intent.op_name, intent.params)
            .await
    }

    /// Send a key chord on a focused entity.
    ///
    /// No default impl: each driver must implement input dispatch in its
    /// own medium. Headless drivers (`ReactiveEngineDriver`,
    /// `DirectUserDriver`) DFS the `ReactiveViewModel` tree, bubble the
    /// chord through ancestors, and `synthetic_dispatch` the matched
    /// operation. Screen drivers (GPUI, TUI) route the chord through their
    /// real input pipeline (`InteractionEvent` channel, `crossterm` event,
    /// etc.) so the keystroke traverses the editor's `capture_action` /
    /// `InputState` machinery before reaching dispatch.
    ///
    /// `extra_params` is the canonical channel for UI-observable context
    /// that the chord resolver can't read (today: `split_block` cursor
    /// byte — mirrors the hardcoded injection at
    /// `frontends/gpui/src/lib.rs:670-702`). Drivers that synthesize
    /// real OS or channel input cannot thread this through the window
    /// pipeline, so chord dispatch falls through to a focus-path that
    /// injects `extra_params` into the matched operation's params.
    /// ALLOW(fallback): doc explicitly says "NOT a fallback"
    /// This is NOT a fallback — it is the intended path for that feature.
    ///
    /// Returns `true` if the chord matched an operation and was dispatched.
    async fn send_key_chord(
        &self,
        root_block_id: &EntityUri,
        root_tree: &ReactiveViewModel,
        entity_id: &EntityUri,
        chord: &KeyChord,
        extra_params: HashMap<String, Value>,
    ) -> Result<bool>;

    /// Resolve a key chord on a focused entity without dispatching. Used by
    /// the SUT's `assert_keychord_resolves` diagnostic. Returns the resolved
    /// operation name if the chord matched, `None` otherwise.
    fn resolve_key_chord(
        &self,
        // Part of the UserDriver contract (callers pass the layout root); no
        // resolve impl consumes it — they key off the router / root_tree.
        _: &EntityUri,
        root_tree: &ReactiveViewModel,
        entity_id: &EntityUri,
        chord: &KeyChord,
    ) -> Option<String> {
        let input = WidgetInput::KeyChord {
            keys: chord.0.clone(),
        };
        match crate::focus_path::bubble_input_oneshot(root_tree, entity_id, &input) {
            Some(InputAction::ExecuteOperation { operation, .. }) => Some(operation.name),
            _ => None,
        }
    }

    /// Click an entity — analogous to a mouse-down + mouse-up on the
    /// rendered element. Screen drivers (GPUI, TUI) synthesize real input
    /// at the entity's coordinates so the click traverses the
    /// production click handler chain (`selectable.on_mouse_down`,
    /// `render_entity` cursor-placement). Headless drivers dispatch the
    /// bound `click_intent` (or `navigation.editor_focus` when none).
    ///
    /// No default impl by design: the trait must not silently launder a
    /// `synthetic_dispatch` shortcut into a screen-mode driver where the
    /// user couldn't actually reach the action without going through the
    /// click handler. See [`UserDriver`] doc block on medium-faithfulness.
    async fn click_entity(&self, entity_id: &EntityUri, region: &str) -> Result<()>;

    /// Tree-aware click — same gesture as `click_entity`, but with access
    /// to a `ReactiveViewModel` root the headless driver can use to
    /// resolve the bound click intent before dispatch. Screen drivers
    /// ignore the tree (their click handler reads `click_intent` itself
    /// at the rendered widget) and delegate to `click_entity`.
    ///
    /// Returns `true` iff the driver could establish that a bound click
    /// action was dispatched. Screen drivers return `false` because they
    /// can't synchronously prove which intent fired — callers needing
    /// post-click state must observe through the SUT.
    async fn click_entity_with_tree(
        &self,
        root_block_id: &EntityUri,
        root_tree: &ReactiveViewModel,
        entity_id: &EntityUri,
        region: &str,
    ) -> Result<bool>;

    /// Replace `entity_id`'s content with `text` by driving the *real* editor:
    /// focus it (a click, as `FocusEditableText` does), clear the existing
    /// content caret-wise, then type the replacement one codepoint at a time —
    /// every step a `send_raw_keystroke`, so the edit traverses the same editor
    /// pipeline (cursor model, `MutableText`, `on_text_changed`, the structural
    /// `split`/`join` decisions in `structural_block_action`) a user's typing
    /// would. This is the faithful replacement for `synthetic_dispatch`-ing a
    /// `block::update { content }`.
    ///
    /// The default impl composes the medium-agnostic real-input verbs, so it is
    /// correct for both headless (`send_raw_keystroke` →
    /// `HeadlessEditorMirror`) and screen drivers (real `InputState`)
    /// without per-driver code — unlike the synthetic `type_text`, it
    /// cannot launder a shortcut past the editor.
    async fn replace_text(&self, entity_id: &EntityUri, text: &str) -> Result<()> {
        // Focus the editor the same way `FocusEditableText` does.
        self.click_entity(entity_id, "main").await?;
        // Clear existing content: caret to end, then one backspace per char.
        // Each backspace is a real `MutableText` delete; we stop exactly at
        // caret 0 so the final keystroke doesn't fall through to `join_block`.
        let existing = self.displayed_text(entity_id).ok_or_else(|| {
            anyhow::anyhow!("replace_text: {entity_id} is not rendered — no content to replace")
        })?;
        self.send_raw_keystroke("end", &[]).await?;
        for _ in existing.chars() {
            self.send_raw_keystroke("backspace", &[]).await?;
        }
        // Type the replacement one codepoint at a time.
        for ch in text.chars() {
            self.send_raw_keystroke(&ch.to_string(), &[]).await?;
        }
        Ok(())
    }

    // ── Observation verbs ──────────────────────────────────────────────
    //
    // The test asks the driver "what's visible / what's reachable / what
    // does clicking here do" — the driver answers in its own medium.
    // Screen drivers consult their bounds registry; headless walks the
    // ViewModel tree. PBT generators talk only to these verbs and never
    // peek into geometry or VM trees directly, so the medium difference
    // stays inside the driver.

    /// True if `entity_id` is currently visible to the user — its full line
    /// lies inside its content area (screen drivers,
    /// [`crate::geometry::ElementInfo::shows_full_line`]) or it appears in the
    /// rendered ViewModel tree (headless).
    ///
    /// Sync — observation verbs are point-in-time reads of state the
    /// driver already maintains (BoundsRegistry, VM-tree snapshot).
    /// Generators are sync, so all observation must be sync too; if a
    /// future impl needs to wait for state to settle, expose a separate
    /// barrier verb and have the generator call it explicitly.
    fn is_widget_visible(&self, entity_id: &EntityUri) -> bool;

    /// Byte offset of the editor caret tracked for `block_id`, when this
    /// driver's medium exposes one. `Err(reason)` = caret unobservable in
    /// this medium (default; a disclosed skip, not a silent pass — GPUI's
    /// caret lives in window-local `InputState`). `Ok(None)` = observable
    /// medium but no caret tracked for this block yet (no keystroke since
    /// focus). Used by `inv-editor-caret/mirror`.
    fn editor_cursor_byte(&self, block_id: &EntityUri) -> Result<Option<usize>, String> {
        let _ = block_id;
        Err("editor caret not observable by this driver".to_string())
    }

    /// Characters between the start of `block_id`'s editable SURFACE and the
    /// CONTENT byte `content_byte` — how many `right` keystrokes place the
    /// caret where a content-coordinate transition position wants it.
    ///
    /// `Err` = this driver has no surface projection to cross, and its caller
    /// must say what it does instead. The two coordinate systems differ by the
    /// task keyword and by every inline-markup delimiter the surface shows and
    /// the content column does not.
    fn surface_chars_before_content(
        &self,
        block_id: &EntityUri,
        content_byte: usize,
    ) -> Result<usize, String> {
        let _ = (block_id, content_byte);
        Err("editable surface not projected by this driver".to_string())
    }

    /// True iff `entity_id` is visible AND located within `region`'s panel.
    fn is_in_region(&self, entity_id: &EntityUri, region: holon_api::Region) -> bool;

    /// Entity ids currently visible in `region`'s panel. Use this when you
    /// want the actually-on-screen set (post-scroll, post-viewport-cull).
    fn entities_in_region(&self, region: holon_api::Region) -> Vec<holon_api::EntityUri>;

    /// Entity ids the user could reach in `region` by scrolling — a
    /// superset of `entities_in_region`. PBT generators pick targets from
    /// this set and then call `scroll_to_entity` before clicking, so the
    /// scroll mechanism itself is part of the user verb under test.
    fn reachable_entities_in_region(&self, region: holon_api::Region) -> Vec<holon_api::EntityUri>;

    /// Bring `entity_id` into the user-visible viewport via a real user
    /// action (scroll the parent scrollable). Returns `Ok(())` whether or
    /// not the entity was reached — caller must follow up with
    /// `is_widget_visible` to confirm (catches "last items can't be
    /// scrolled to" regressions). Headless is a no-op (no viewport).
    ///
    /// Stays `async` because this is an action verb — screen drivers
    /// dispatch real scroll input that must be awaited.
    async fn scroll_to_entity(&self, entity_id: &EntityUri) -> Result<()>;

    /// The click intent bound to `entity_id` if the rendered widget has
    /// one (e.g. a `selectable` whose action is `navigation_focus(...)`).
    /// Read-only — does not dispatch. Used by the generator to decide
    /// "would clicking here do what I want?"
    fn click_intent_of(&self, entity_id: &EntityUri) -> Option<OperationIntent>;

    /// The text the user actually sees rendered for `entity_id`. Screen
    /// drivers return the live displayed text; headless returns the
    /// ViewModel's resolved content. None for widgets without textual
    /// content.
    fn displayed_text(&self, entity_id: &EntityUri) -> Option<String>;

    /// Scroll at a window coordinate. `dx`/`dy` are scroll-wheel line deltas
    /// (positive `dy` = scroll down, positive `dx` = scroll right). Default
    /// impl is a no-op — headless drivers have no viewport. Native drivers
    /// override this to synthesize real scroll-wheel input.
    async fn scroll_at(&self, _: f32, _: f32, _: f32, _: f32) -> Result<()> {
        Ok(())
    }

    /// Scroll over a rendered entity — analogous to moving the mouse over
    /// the element and turning the wheel. Default impl is a no-op. Native
    /// drivers look up the element's screen position via their geometry
    /// provider and delegate to `scroll_at` with the element's center.
    async fn scroll_entity(&self, _: &EntityUri, _: f32, _: f32) -> Result<()> {
        Ok(())
    }

    /// Drag `source_id` onto `target_id` — analogous to a real
    /// click-hold-drag-release gesture. No default impl: each driver
    /// supplies its own simulation path (geometry-driven for GPUI, shadow
    /// tree walk for headless). Drivers without a real drag pipeline must
    /// fail loud rather than silently dispatching an unverified intent.
    ///
    /// `root_block_id` is the layout root that the test thinks is currently
    /// rendered — the headless driver bootstraps its router subscription
    /// from this. Native drivers ignore it.
    ///
    /// Returns `true` if the drop was dispatched. Errors propagate when the
    /// source isn't draggable or no drop zone exists for the target.
    async fn drop_entity(
        &self,
        root_block_id: &EntityUri,
        source_id: &EntityUri,
        target_id: &EntityUri,
    ) -> Result<bool>;

    /// Send a single keystroke through the platform input pipeline. Used by
    /// the PBT's atomic editor primitives (`MoveCursor`, `TypeChars`,
    /// `DeleteBackward`, `PressKey`, `Blur`) so that each user gesture
    /// reaches the editor's `capture_action` / `InputState` pipeline the
    /// same way a real keypress would.
    ///
    /// `keystroke` is a GPUI-style key name (e.g. `"home"`, `"right"`,
    /// `"a"`, `"backspace"`, `"enter"`, `"escape"`). `modifiers` is a list
    /// of modifier names like `"cmd"` / `"ctrl"` / `"alt"` / `"shift"`.
    ///
    /// Default impl is `unimplemented!` — headless drivers have no
    /// `InputState`, so the bug class these primitives target (in-memory-
    /// vs-DB content divergence) doesn't exist there. Tests that use these
    /// primitives must run against a real-input driver (e.g. `GpuiUserDriver`).
    async fn send_raw_keystroke(&self, keystroke: &str, modifiers: &[&str]) -> Result<()> {
        let _ = (keystroke, modifiers);
        anyhow::bail!(
            "send_raw_keystroke is unimplemented for this UserDriver. Atomic editor primitives \
             need a real-input driver (GpuiUserDriver). Was an atomic-editor transition generated \
             for a headless run (the editor buffer capability requires a real-input driver)?"
        )
    }

    /// Insert `text` the way a soft keyboard's `insertText:` delivers it —
    /// as a finished string committed straight into the focused editor's input
    /// handler, NOT as hardware `KeyDown` keystrokes routed through the keymap.
    ///
    /// This is the harness rung for the iOS UIKit text-input path
    /// (`gpui-mobile`'s `IosWindow::handle_text_input`). A soft `Return`
    /// arrives as `"\n"` and must become an `enter` action, not a literal
    /// newline — a class of bug that `send_raw_keystroke` (KeyDown) cannot
    /// reach, and therefore cannot catch.
    ///
    /// Default impl is `bail!` — headless drivers have no window input handler,
    /// mirroring `send_raw_keystroke`.
    async fn insert_text(&self, text: &str) -> Result<()> {
        let _ = text;
        anyhow::bail!(
            "insert_text is unimplemented for this UserDriver. The soft-keyboard insertText: path \
             needs a real-window driver (GpuiUserDriver / McpUserDriver). Was a \
             soft-keyboard-input transition generated for a headless run?"
        )
    }

    /// Like [`UserDriver::send_raw_keystroke`], but retry until some handler
    /// consumes the keystroke or `timeout` elapses. Real-window drivers
    /// override this to cover the editor-mount race: after a focus move, the
    /// view that will consume the key may mount only on a later render pass
    /// (and in a virtualized list, only after the focused row scrolls into
    /// view). Headless drivers consume synchronously — the default just
    /// forwards.
    async fn send_raw_keystroke_until_handled(
        &self,
        keystroke: &str,
        modifiers: &[&str],
        timeout: std::time::Duration,
    ) -> Result<()> {
        let _ = timeout;
        self.send_raw_keystroke(keystroke, modifiers).await
    }

    /// Set block `target`'s expand/collapse state to `expanded`.
    ///
    /// Collapse IS document state (2026-07-11, Martin ruling): the production
    /// chevron (`render/builders/expand_toggle.rs`) dispatches a real
    /// `set_field(collapsed)` `OperationIntent` alongside the local gate poke,
    /// so it is undoable/synced/provenance-tagged like any other field write.
    /// Every driver here performs both legs, and every one of them sources
    /// them from `expand_toggle::expand_toggle_effects` — no driver decides
    /// the writes for itself.
    /// - headless (`ReactiveEngineDriver`): locate the `expand_toggle` node in
    ///   a reactive snapshot with `find_expand_toggle`, `gate.set(expanded)`,
    ///   then perform the legs the shared decision returns.
    /// - windowed (`GpuiUserDriver` / `SimUserDriver`): synthesize a real click
    ///   on the chevron registered under `expand_toggle_id_for(target)`, so the
    ///   production handler flips the gate AND dispatches `set_field` exactly
    ///   as a user's tap would.
    ///
    /// Absoluteness is owned jointly with the ref model: the windowed chevron
    /// is a toggle, and the PBT generates expand/collapse only in the
    /// state-changing direction (the ref's `expanded_toggles` is the expansion
    /// source of truth, exactly as `holon-layout-testing`'s `scene_state`
    /// tracks it). The driver drives the gesture; it does not re-derive state
    /// — a windowed driver cannot read the live persistent gate anyway
    /// (`snapshot_reactive` rebuilds a fresh tree each call).
    ///
    /// Default impl fails loud (a driver with no view tree / window cannot do
    /// this honestly), mirroring `send_raw_keystroke`.
    async fn set_block_expanded(&self, target: &EntityUri, expanded: bool) -> Result<()> {
        let _ = (target, expanded);
        anyhow::bail!(
            "set_block_expanded is unimplemented for this UserDriver. Block expansion is \
             view-local widget state; only a driver with a reactive view tree \
             (ReactiveEngineDriver) or a real window (GpuiUserDriver/SimUserDriver) can drive the \
             chevron. Was an ExpandToggle/CollapseToggle transition generated for a driver that \
             cannot reach the view?"
        )
    }

    /// Click block `target`'s disclosure caret — the genuine toggle gesture,
    /// with no direction: whatever handler production wires to the caret runs
    /// with the flip it computes itself. This is the verb for driving a CLICK
    /// on the collapse widget (`ToggleCollapse`); [`Self::set_block_expanded`]
    /// stays the ref-owned directed variant.
    ///
    /// Default impl fails loud for the same reason `set_block_expanded`'s does.
    async fn click_expand_toggle(&self, target: &EntityUri) -> Result<()> {
        let _ = target;
        anyhow::bail!(
            "click_expand_toggle is unimplemented for this UserDriver. Only a driver with a \
             reactive view tree (ReactiveEngineDriver) or a real window \
             (GpuiUserDriver/SimUserDriver) can click the disclosure caret."
        )
    }

    /// Click the `state_toggle` glyph on `entity_id`'s row, advancing its
    /// task-state cycle by one — the faithful "tap the checkbox" gesture.
    ///
    /// A `state_toggle` click is NOT a bound click-INTENT: `cycle_task_state`
    /// is key-chord-bound (Cmd+Enter), so `click_entity`'s intent resolver
    /// ignores it, and a plain `click_entity(row)` instead focuses the row
    /// (cursor placement). Only a real geometry hit on the glyph triggers the
    /// widget's hardcoded `on_mouse_down` (compute next cycle value → dispatch
    /// `set_field`).
    ///
    /// The default drives it the generic geometry way — a `click_entity` on the
    /// row's element — which is faithful for window/geometry drivers whose
    /// hit-test lands on the actual glyph. A headless driver with no geometry
    /// (`ReactiveEngineDriver`) cannot disambiguate the glyph from the row by a
    /// coordinate-free `click_entity`, so it overrides this to resolve and
    /// dispatch the glyph's `set_field` intent from the resolved view tree.
    ///
    /// Returns the nature of the verb this driver just issued
    /// ([`StateToggleVerb`]); a driver whose verb advances per issue must say
    /// so, because the caller re-issues on a lagging projection only for a verb
    /// that is idempotent under a stale view.
    async fn cycle_state_toggle(
        &self,
        entity_id: &EntityUri,
        region: &str,
    ) -> Result<StateToggleVerb> {
        self.click_entity(entity_id, region).await?;
        Ok(StateToggleVerb::Idempotent)
    }

    /// Whether `send_raw_keystroke` routes through a real input pipeline
    /// that performs key-chord resolution before any keystroke reaches an
    /// editor (TUI / GPUI native drivers). Headless drivers
    /// (`ReactiveEngineDriver`, `DirectUserDriver`) return `false` —
    /// their `send_raw_keystroke` writes straight into the focused
    /// editor's `MutableText` mirror, so a leader chord like `SPC b`
    /// would TYPE " b" into the editor instead of dispatching `go_back`.
    /// PBT helpers like `send_leader_chord` consult this to decide
    /// whether to emit raw keystrokes (chord-routed) or call
    /// `synthetic_dispatch` directly.
    fn dispatches_chords_via_raw_keystroke(&self) -> bool {
        false
    }
}

/// Dispatches mutations via `BuilderServices::dispatch_intent` — the same
/// code path that GPUI click handlers and key-chord handlers use.
///
/// Also owns a `HeadlessInputRouter` that stores per-block content
/// snapshots for cross-block input routing, and a `HeadlessEditorMirror`
/// that lets `send_raw_keystroke` simulate per-keystroke typing through
/// `MutableText`/Loro the same way `gpui-component`'s `InputState` does
/// in production GPUI.
pub struct ReactiveEngineDriver {
    engine: Arc<ReactiveEngine>,
    router: Arc<HeadlessInputRouter>,
    editor_mirror: Arc<crate::headless_editor_mirror::HeadlessEditorMirror>,
}

impl ReactiveEngineDriver {
    pub fn new(engine: Arc<ReactiveEngine>) -> Self {
        let router = HeadlessInputRouter::new(engine.clone());
        let editor_mirror = Arc::new(crate::headless_editor_mirror::HeadlessEditorMirror::new());
        Self {
            engine,
            router,
            editor_mirror,
        }
    }

    /// Headless live editor text (Inc 4): the block's cell-free editor VM
    /// buffer (`HeadlessEditorMirror::live_text`) — the pre-commit value
    /// keystrokes mutate, which after an own trailing-whitespace echo can
    /// diverge from the SQL-trimmed `block.content`. `None` when no editor
    /// VM is open. This is the
    /// source `SutEditorMirrorRead::editor_live_text` reads for the frontend
    /// SUT.
    pub fn editor_live_text(&self, block_id: &EntityUri) -> Option<String> {
        self.editor_mirror.live_text(&block_id.to_string())
    }

    /// Labels of the items the block's currently-open slash-command menu
    /// offers, in menu order. `None` when no menu is open on the block. The
    /// source `SutEditorMirrorRead::editor_slash_menu_labels` reads for the
    /// headless frontend SUT.
    pub fn slash_menu_labels(&self, block_id: &EntityUri) -> Option<Vec<String>> {
        self.editor_mirror.slash_menu_labels(&self.engine, block_id)
    }

    /// Converge the currently-focused editor's buffer against the settled SQL
    /// authority (Inc 4 — the headless data-sync loop). No-op when nothing is
    /// focused or no VM is open. Called from the composed harness settle after
    /// the projection fixed point so the buffer reflects the settled echo.
    pub async fn converge_editors(&self) -> Result<()> {
        let focused = self.engine.focused_block();
        self.editor_mirror
            .note_focus_settled(&self.engine, focused.as_ref().map(EntityUri::as_str))
            .await?;
        if let Some(block) = focused {
            // A structural op's focus response MOUNTS an editor on the block it
            // hands the caret to — prod does, and the reference models it
            // (`open_active_editor`). Without this the mirror left a split's
            // new block with no VM and `editor_live_text` fell back to the Loro
            // content cell, reporting the stripped content column as "what the
            // editor shows" while the surface is a source projection.
            //
            // Gated on the armed seed, which is what marks a focus as an op's
            // response rather than a plain navigation: mounting on every settle
            // would charge two authority reads per focused block to blocks no
            // editor ever opened on (the keystone's PinBlock read budget).
            //
            // A creation-slot birth arms no seed (its caret is end-of-text),
            // so the mirror's own birth record marks that mount instead.
            let newborn = self.editor_mirror.take_newborn_awaiting_mount(&block);
            if (newborn || self.engine.peek_caret_seed(&block).is_some())
                && self.editor_mirror.live_text(&block.to_string()).is_none()
            {
                self.editor_mirror
                    .reset_editor_from_authority(&self.engine, &block)
                    .await?;
            }
            // A structural op may have armed a caret seed for an editor that
            // is already open (a position-0 split keeps the caret on the
            // ORIGINAL id), in which case nothing mounts to apply it. GPUI
            // re-seats from its focus subscription; do the same here before
            // converging the buffer.
            self.editor_mirror
                .adopt_armed_caret_seed(&self.engine, &block);
            self.editor_mirror
                .converge_editor(&self.engine, &block.to_string())
                .await?;
        }
        Ok(())
    }

    /// Seed the just-focused editor's VM from authority on OPEN (Inc 4). Called
    /// by the editable-focus cap AFTER the production `click_entity` focus, so
    /// a focused-but-not-yet-typed block already hosts a VM (exercising the
    /// VM read+converge path even before any keystroke). `click_entity`
    /// seeds via `seed_for_click` only when the target was NOT already
    /// focused; a focus on an already-focused block (e.g. a freshly-created
    /// block) would otherwise have no VM until the first keystroke. This
    /// closes that gap and matches the reference's fresh
    /// `open_active_editor`.
    pub async fn seed_focused_editor(&self, block_id: &EntityUri) -> Result<()> {
        // Opening the editor also PLACES the caret at end-of-text, because an
        // open is what consumes a seed: navigation arms one at offset 0 on the
        // doc's first child and focuses it WITHOUT opening an editor, so
        // leaving the caret unplaced here let that seed survive to the first
        // keystroke and route every backspace to `join_block` at offset 0.
        self.editor_mirror
            .seed_for_click(&self.engine, block_id)
            .await
    }

    /// Headless equivalent of GPUI `editor_view.rs`'s on-blur / authority-leave
    /// commit for the focused main panel's creation slot. Resolves the slot's
    /// parent the SAME way the render pipeline keys the `:__virtual:<parent>`
    /// slot — `row_origin::resolve_creation_parent` over the main panel's LIVE
    /// query rows (WP-E's navigation focus root) — then runs the production
    /// `ViewEventHandler::handle_text_sync` create path
    /// ([`EditorViewModel::pending_commit_intent`]) to obtain the
    /// `block.create{parent_id, content}` intent and dispatches it exactly as
    /// GPUI does via `dispatch_intent`.
    ///
    /// Why compute the parent instead of reading a rendered slot node: the slot
    /// materializes only on the streaming `create_tree_driver` render path (the
    /// `AppendedRowsProvider` creation-slot). The pure `engine.snapshot` /
    /// MCP render path a headless reader sees does NOT append it for a panel
    /// rendered via `live_block` — `virtual_parent: true` is resolved only in
    /// the `live_query` builder (`resolve_virtual_parent`), the documented
    /// "live_block still pending" gap in `shadow_builders::tree`. So there is
    /// no rendered virtual node to read here. Rather than re-derive from
    /// the editor caret (`engine.focused_block()`, ADR 0010 — WRONG,
    /// diverges from the nav root under
    /// `SplitBlock`/`JoinBlock`/`FocusEditableText`), this reuses the exact
    /// production parent-resolution (`resolve_creation_parent`) on the
    /// exact rows the render uses, so the committed parent is byte-identical to
    /// the slot id the streaming render keys. It is NOT a new create path — the
    /// `create` intent still comes from `handle_text_sync`.
    ///
    /// This is the shared seam the iOS render-path focus edge (B1, deferred)
    /// will later call; here it lets the headless keystone drive WP-E's
    /// creation-slot focus-root parenting cross-backend. Fails loud (per the
    /// project's error policy) if the focused main panel resolves no creation
    /// parent (empty / cold-boot rowset), the write tier refuses a create under
    /// it (no slot is offered there), or the commit yields no intent.
    pub async fn commit_creation_slot(&self, content: &str) -> Result<EntityUri> {
        use crate::creation_slot::EditTarget;
        let main_panel = region_panel_block_id(holon_api::Region::Main);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let parent = loop {
            let (_expr, rows) = self.engine.ensure_watching(&main_panel).snapshot();
            // WP-E: the slot parents to the main panel's navigation focus root,
            // resolved from the rendered rowset (NOT the caret, NOT the panel
            // container). This is the SAME call the render's
            // `interpret_virtual_child` (static path) /
            // `AppendedRowsProvider::creation_slot` (streaming path)
            // makes, so the parent matches the rendered slot id exactly.
            // The main panel is always a single focus-rooted tree, so the
            // `no_parent` forest-root opt-in never applies here (`false`).
            if let Some(parent) =
                crate::row_origin::resolve_creation_parent(&rows, Some(&main_panel), false, false)
            {
                break parent;
            }
            if tokio::time::Instant::now() >= deadline {
                let row_ids: Vec<String> = rows
                    .iter()
                    // ALLOW(raw_row_id_column): label — lists the live rows in a bail! message
                    .filter_map(|r| r.get("id").and_then(|v| v.as_string()).map(String::from))
                    .collect();
                anyhow::bail!(
                    "commit_creation_slot: main panel {main_panel} resolves NO creation parent \
                     after 3s (caret focus {:?}; {} live rows {row_ids:?}) — the focused main \
                     panel query returned an empty / not-yet-resolvable rowset (cold-boot \
                     empty-page case). WP-E's `resolve_creation_parent` needs at least one real \
                     row to key the slot on the nav focus root.",
                    self.engine.focused_block(),
                    rows.len()
                );
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
        };
        if !crate::reactive::BuilderServices::write_tier_admits(&*self.engine, &parent) {
            anyhow::bail!(
                "main panel root {parent} offers no creation slot: the write tier refuses a \
                 create under it"
            );
        }

        // Build the affordance id exactly as the render keys it, then drive the
        // PRODUCTION gesture in its two steps: focus SEATS the caret on the
        // affordance and creates nothing, and the first keystroke births the
        // real block through `caret_block_for_edit` — the same chokepoint every
        // editor's commit funnel resolves its target through.
        let slot_id = RowOrigin::creation_placeholder_id(&parent);
        let slot_uri = EntityUri::parse(&slot_id)
            .with_context(|| format!("creation-slot id {slot_id:?} is not a valid EntityUri"))?;
        crate::reactive::BuilderServices::set_focus(&*self.engine, Some(slot_uri));
        let born = match crate::reactive::BuilderServices::caret_block_for_edit(&*self.engine)
            .with_context(|| format!("birthing creation affordance {slot_id}"))?
        {
            EditTarget::Block(born) => born,
            EditTarget::Refused(refusal) => anyhow::bail!(
                "the offered creation affordance {slot_id} refused its birth: {refusal}"
            ),
            EditTarget::Unfocused => anyhow::bail!(
                "the caret did not land on creation affordance {slot_id} — nothing to birth"
            ),
        };

        // Wait for the newborn to exist before writing into it. This is not a
        // test-only nicety: in the real UI the newborn's editor mounts only
        // when its row arrives, so the first keystroke is BY CONSTRUCTION after
        // the create. A driver that writes the instant focus moves would race
        // ahead of the create and see "Block not found".
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            use holon_api::ReactiveRowProvider;
            if self
                .engine
                .ensure_watching(&born)
                .row_mutable(&born)
                .is_some()
            {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                anyhow::bail!(
                    "creation-affordance birth of {born} under {parent} did not land within 3s — \
                     the block.create dispatched by the focus edge never produced a row"
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // The typed text lands the same way any first keystroke does: the
        // content write against the now-real block.
        if !content.is_empty() {
            let mut params = std::collections::HashMap::new();
            params.insert("id".into(), holon_api::Value::String(born.to_string()));
            params.insert(
                "field".into(),
                holon_api::Value::String("content".to_string()),
            );
            params.insert(
                "value".into(),
                holon_api::Value::String(content.to_string()),
            );
            self.engine.ephemeral_newborns_handle().retire(&born);
            self.engine
                .dispatch_intent_sync(crate::operations::OperationIntent::new(
                    holon_api::EntityName::new("block"),
                    "set_field".to_string(),
                    params,
                ))
                .await?;
        }
        self.editor_mirror.note_newborn(born.clone());
        Ok(born)
    }

    /// Create a block under `parent` with an explicit, born-equal `id` — the
    /// counterpart to [`commit_creation_slot`] for the case where the caller
    /// already owns the id (no slot gesture applies to an explicit id). Builds
    /// the production `block.create{id, parent_id, content}` intent and
    /// dispatches it through the same `dispatch_intent_sync` seam GPUI uses.
    /// Unlike `commit_creation_slot` it does NOT re-resolve the parent from the
    /// live rowset — the caller passes the resolved focus root directly.
    pub async fn create_block_with_id(
        &self,
        parent: &EntityUri,
        content: &str,
        id: &EntityUri,
    ) -> Result<()> {
        let mut params = HashMap::new();
        params.insert("id".to_string(), Value::String(id.to_string()));
        params.insert("parent_id".to_string(), Value::String(parent.to_string()));
        params.insert("content".to_string(), Value::String(content.to_string()));
        let intent = OperationIntent::new(EntityName::new("block"), "create".to_string(), params);
        self.engine
            .dispatch_intent_sync(intent)
            .await
            .with_context(|| format!("create_block_with_id({id}) under {parent} failed"))
    }

    /// Ensure the router is warmed for `root_block_id`. Idempotent — safe to
    /// call before every chord. Used by per-frontend drivers that route input
    /// through the real UI pipeline but still need the engine-quiescence
    /// barrier (`tui` `TuiUserDriver`).
    pub async fn warm_for_block(&self, root_block_id: &EntityUri) -> Result<()> {
        self.router.ensure_block_watch(root_block_id);
        self.router
            .wait_until_ready(Duration::from_secs(2))
            .await
            .context("block contents not populated within timeout")
    }

    /// Snapshot the engine's emission tick. Pair with [`settle_after`]
    /// to barrier on a gesture's effect, as `send_key_chord` does.
    pub fn snapshot_emission_tick(&self) -> u64 {
        self.router.current_tick()
    }

    /// Wait until the emission tick has advanced past `snapshot` (the gesture
    /// had an effect), then until the engine owes no CDC delivery and the
    /// router has drained every emission.
    pub async fn settle_after(&self, snapshot: u64) -> Result<()> {
        self.router
            .settle_after(snapshot)
            .await
            .context("the router did not settle after dispatch")
    }

    /// Wait until the engine owes no CDC delivery and the router has drained
    /// every emission.
    pub async fn settle_delivery(&self) -> Result<()> {
        self.router
            .settle_delivery(Instant::now() + SETTLE_HANG_DEADLINE)
            .await
            .context("the router did not settle")
    }
}

impl ReactiveEngineDriver {
    /// Mirror GPUI's `selectable` + `render_entity` click priority:
    /// dispatch the node's click intent bound for exactly `modifiers` if one
    /// exists; otherwise fall through to cursor placement.
    ///
    /// `modifiers` is the set held down at mouse-down. `ClickModifiers::none()`
    /// selects the widget's `action:` wiring, `shift()` its `shift_action:`,
    /// and so on — the same lookup GPUI's `selectable` performs against its
    /// `HashMap<ClickModifiers, OperationIntent>`
    /// (`frontends/gpui/src/render/builders/selectable.rs`).
    /// `BuilderServices::snapshot_resolved` recursively interprets every
    /// nested `live_block` so the resolved tree contains the sidebar/panel
    /// children where the bound action lives.
    ///
    /// The click reads a DELIVERED tree: first every `live_block` in it gets
    /// its first rowset (`ReactiveRenderedRows::wait_until_ready`, released by
    /// the watcher's first data batch) and the engine owes no CDC delivery
    /// ([`Self::settle_delivery`]); the tree is read again until its
    /// `live_block` set stops growing. No timer decides the outcome; a hang
    /// is bounded by the caller and disclosed with the region and the id.
    /// An entity absent from the delivered tree still gets the bare focus
    /// (no navigate) with a warning, as GPUI focuses when nothing intercepts
    /// the click.
    pub async fn click_entity_with_modifiers(
        &self,
        entity_id: &EntityUri,
        region: &str,
        modifiers: holon_api::ClickModifiers,
    ) -> Result<()> {
        fn live_blocks(node: &crate::view_model::ViewModel, out: &mut BTreeSet<EntityUri>) {
            if let crate::view_model::ViewKind::LiveBlock { .. } = &node.kind {
                out.insert(node.entity_id().expect("a live_block names its block"));
            }
            for child in node.children() {
                live_blocks(child, out);
            }
        }
        /// Discloses a click wait that its caller abandoned (the harness wedge
        /// drops the future), naming what it waited for.
        struct Waiting<'a> {
            entity_id: &'a EntityUri,
            region: &'a str,
            on: Option<EntityUri>,
        }
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                if let Some(on) = &self.on {
                    tracing::error!(
                        entity_id = %self.entity_id,
                        region = self.region,
                        live_block = %on,
                        "click_entity: abandoned while a live_block of the resolved tree had \
                         not delivered its rowset"
                    );
                }
            }
        }

        let root_uri = holon_api::root_layout_block_uri();
        let services: &dyn BuilderServices = self.engine.as_ref();
        let mut delivered: Option<BTreeSet<EntityUri>> = None;
        let resolved = loop {
            let resolved = self.engine.snapshot_resolved(&root_uri);
            let mut seen = BTreeSet::new();
            live_blocks(&resolved, &mut seen);
            if delivered.as_ref().is_some_and(|d| seen.is_subset(d)) {
                break resolved;
            }
            let delivered = delivered.get_or_insert_default();
            let mut waiting = Waiting {
                entity_id,
                region,
                on: None,
            };
            for block in seen.difference(delivered) {
                waiting.on = Some(block.clone());
                services.await_ready(block).await;
            }
            waiting.on = None;
            self.settle_delivery()
                .await
                .with_context(|| format!("click_entity({region}, {entity_id})"))?;
            delivered.extend(seen);
        };
        // Scope the intent lookup to the clicked region. The same
        // entity_id can appear in multiple panels (e.g. `block:journals`
        // is both a LeftSidebar list item and a Main-panel doc), and the
        // wrappers bind different actions per region. The unscoped
        // walker would return the LeftSidebar's `navigation.focus` for a
        // Main click and diverge from production GPUI semantics. See
        // FU-15 in `devlog/2026-05-07-164740-logseq-sidebar-followups.md`.
        if let Some(intent) =
            crate::focus_path::find_click_intent_in_region(&resolved, entity_id, region, modifiers)
        {
            return self.apply_intent(intent).await;
        }
        if !crate::focus_path::region_contains_entity(&resolved, entity_id, region) {
            tracing::warn!(
                entity_id = %entity_id,
                region,
                "click_entity: entity absent from the delivered resolved tree; the click binds \
                 no intent and degrades to bare focus (no navigate)."
            );
        }
        // No bound action — fall through to focusing the block, matching
        // GPUI's `render_entity` click handler. Focus is pure in-memory state
        // (ADR 0010): set the authority directly instead of dispatching
        // `navigation.editor_focus`.
        //
        // A real click also RE-PLACES the caret: GPUI re-mounts the block's
        // editor at the click position (modeled as end-of-text, see
        // `model_chord_click_focus` in the PBT ref). Seed the headless caret
        // mirror the same way `send_key_chord` does, or a cursor tracked
        // during an earlier editor session on this block — or a stale armed
        // caret seed (split → 0) that `set_focus` keeps for the same block —
        // survives the click and diverges from the freshly-mounted editor.
        // Clicking the already-focused block is a no-op on the caret, like
        // the already-active early-return in the ref model.
        if self.engine.focused_block().as_ref() != Some(entity_id) {
            self.editor_mirror
                .seed_for_click(&self.engine, entity_id)
                .await
                .with_context(|| format!("click_entity: caret seed for clicked {entity_id}"))?;
        }
        self.engine.set_focus(Some(entity_id.clone()));
        Ok(())
    }
}

/// A rendered caret the headless driver can act on: either a dispatched
/// `expand_toggle` node or a `tree_item`'s row-drawn chevron.
enum CaretTarget {
    Node(crate::reactive_view_model::ExpandToggleTarget),
    TreeChevron(crate::reactive_view_model::TreeChevronTarget),
}

impl ReactiveEngineDriver {
    /// Search the router's live per-block trees for `target`'s caret. Live
    /// rows (main panel, sidebars) exist only there — a one-shot
    /// `snapshot_reactive` stops at live slots, so this is the headless
    /// equivalent of the windowed geometry lookup under
    /// `expand_toggle_id_for`.
    fn find_caret(&self, target_str: &str) -> Option<CaretTarget> {
        let contents = self.router.block_contents.lock().unwrap();
        for tree in contents.values() {
            if let Some(found) = tree.find_expand_toggle(target_str) {
                return Some(CaretTarget::Node(found));
            }
            if let Some(chevron) = tree.find_tree_chevron(target_str) {
                return Some(CaretTarget::TreeChevron(chevron));
            }
        }
        None
    }

    /// Census of every caret-bearing widget the live trees DO hold, so a
    /// caret miss names the actual trees instead of guessing.
    fn caret_census(&self) -> Vec<String> {
        let mut seen: Vec<String> = Vec::new();
        let contents = self.router.block_contents.lock().unwrap();
        for tree in contents.values() {
            crate::focus_path::walk_tree(tree, &mut |node| match node.widget_name().as_deref() {
                Some("tree_item") => {
                    let id = node
                        .prop_str("target_id")
                        .or_else(|| node.row_id().map(|uri| uri.to_string()))
                        .unwrap_or_else(|| "<no id>".into());
                    seen.push(format!(
                        "tree_item({id}, has_children={:?}, show_chevron={:?}, gate={})",
                        node.prop_bool("has_children"),
                        node.prop_bool("show_chevron"),
                        node.expanded.is_some(),
                    ));
                }
                Some("expand_toggle") => {
                    seen.push(format!(
                        "expand_toggle({})",
                        node.prop_str("target_id").unwrap_or_default()
                    ));
                }
                _ => {}
            });
        }
        seen
    }

    /// Mirror the `expand_toggle` builder's chevron `on_mouse_down` for a
    /// mounted node: flip the gate to `expanded`, then perform exactly the
    /// writes `expand_toggle_effects` decides off that node's wiring — a node
    /// the production handler would leave view-local stays view-local here
    /// too.
    async fn flip_expand_toggle_node(
        &self,
        target_str: &str,
        found: &crate::reactive_view_model::ExpandToggleTarget,
        expanded: bool,
    ) -> Result<()> {
        found.gate.set(expanded);
        let fx = crate::expand_toggle::expand_toggle_effects(
            target_str,
            expanded,
            &found.operations,
            found.entity_name.as_ref(),
            found.row_id.as_ref(),
        );
        self.engine
            .ui_state()
            .set_block_expanded_view(&fx.view_store.0, fx.view_store.1);
        match fx.intent {
            Some(intent) => self.engine.dispatch_intent_sync(intent).await,
            None => {
                tracing::warn!(
                    target_id = %target_str,
                    "no set_field(collapsed) wiring or row id on the expand_toggle node — the \
                     fold is view-local and will not persist"
                );
                Ok(())
            }
        }
    }

    /// Mirror the `tree_item` chevron's `on_mouse_down` (`collapse_chevron` in
    /// the GPUI builder): flip the row's `expanded` gate, then dispatch the
    /// same `set_field(collapsed)` write it builds — decided by the shared
    /// `tree_chevron_persist_intent`, which warns and skips the write when the
    /// row's profile carries no `set_field` (the fold is then view-local,
    /// exactly as in production).
    async fn flip_tree_chevron(
        &self,
        chevron: &crate::reactive_view_model::TreeChevronTarget,
        expanded: bool,
    ) -> Result<()> {
        chevron.expanded.set(expanded);
        match crate::expand_toggle::tree_chevron_persist_intent(
            self.engine.as_ref(),
            &chevron.row,
            &chevron.row_id,
            expanded,
        ) {
            Some(intent) => self.engine.dispatch_intent_sync(intent).await,
            None => Ok(()),
        }
    }
}

#[async_trait::async_trait]
impl UserDriver for ReactiveEngineDriver {
    async fn synthetic_dispatch(
        &self,
        entity: &str,
        op: &str,
        params: HashMap<String, Value>,
    ) -> Result<()> {
        let intent = OperationIntent::new(entity.parse::<EntityName>()?, op.into(), params);
        self.engine.dispatch_intent_sync(intent).await
    }

    /// Primary (no-modifier) click. The general gesture — including
    /// modifier-carrying clicks — is
    /// [`ReactiveEngineDriver::click_entity_with_modifiers`].
    async fn click_entity(&self, entity_id: &EntityUri, region: &str) -> Result<()> {
        self.click_entity_with_modifiers(entity_id, region, holon_api::ClickModifiers::none())
            .await
    }

    /// Headless `state_toggle` click. `click_entity` cannot disambiguate the
    /// glyph from the row without geometry, so resolve the glyph's dispatch
    /// straight from the resolved view tree — the exact `set_field` intent the
    /// GPUI `state_toggle` `on_mouse_down` builds (next cycle value) — and
    /// dispatch it. Fails loud if the target renders no `state_toggle` (a
    /// caller drove `ToggleState` on a non-task/non-visible row).
    async fn cycle_state_toggle(
        &self,
        entity_id: &EntityUri,
        region: &str,
    ) -> Result<StateToggleVerb> {
        let root_uri = holon_api::root_layout_block_uri();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let resolved = self.engine.snapshot_resolved(&root_uri);
            if let Some(intent) =
                crate::focus_path::state_toggle_cycle_intent(&resolved, entity_id, region)
            {
                self.apply_intent(intent?).await?;
                return Ok(StateToggleVerb::Idempotent);
            }
            if Instant::now() >= deadline {
                anyhow::bail!(
                    "cycle_state_toggle: could not resolve the state_toggle cycle intent for \
                     {entity_id} in region {region} within 2s. {}",
                    crate::focus_path::state_toggle_miss_reason(&resolved, entity_id, region)
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Headless expand/collapse: find the `expand_toggle` node in a reactive
    /// snapshot and `gate.set(expanded)`, THEN dispatch the same
    /// `set_field(collapsed)` intent the production GPUI chevron handler
    /// dispatches (collapse is document state since the 2026-07-11 ruling —
    /// the gate poke alone would leave the SUT's `collapsed` column stale and
    /// diverge from a ref model that tracks it). Shares the tree walk with
    /// the headless test gate (`set_expand_toggle_gate`). Fails loud if no
    /// matching node exists (a shadow_builder / interpret regression). The
    /// flipped `Mutable` is reborn on the next `snapshot_reactive` (the tree
    /// is rebuilt per call), so BOTH paths below record the same view-local
    /// expansion store the production chevron handler writes — the store the
    /// gate is seeded from. Anything this driver writes that production does
    /// not is a harness/production divergence at the affordance under test.
    async fn set_block_expanded(&self, target: &EntityUri, expanded: bool) -> Result<()> {
        let root_uri = holon_api::root_layout_block_uri();
        // SCHEMED throughout: the `expand_toggle` builder stores `target_id`
        // from the row's `id` column, which carries the scheme, so a stripped
        // key matches no real node. The expansion store normalizes either form.
        let target_str = target.as_str();

        // Explicit / mounted toggle: a block whose render expr carries
        // `expand_toggle` renders a live gate directly in the one-shot
        // root-layout snapshot AND collapse is DOCUMENT state (2026-07-11
        // ruling). Flip the node gate for an immediate mounted re-render, then
        // perform exactly the writes `expand_toggle_effects` decides off that
        // node's wiring — the same call the GPUI chevron handler makes, so a
        // node the production handler would leave view-local stays view-local
        // here too.
        if let Some(found) = self
            .engine
            .snapshot_reactive(&root_uri)
            .find_expand_toggle(target_str)
        {
            return self
                .flip_expand_toggle_node(target_str, &found, expanded)
                .await;
        }

        // Live-tree carets: main-panel/sidebar rows exist only in the
        // router's per-block trees (a one-shot snapshot stops at live
        // slots). A `tree_item` row draws its own caret (`collapse_chevron`
        // in the GPUI builder) instead of dispatching an `expand_toggle`
        // node; mirror that handler via the shared
        // `tree_chevron_persist_intent`.
        match self.find_caret(target_str) {
            Some(CaretTarget::Node(found)) => {
                return self
                    .flip_expand_toggle_node(target_str, &found, expanded)
                    .await;
            }
            Some(CaretTarget::TreeChevron(chevron)) => {
                return self.flip_tree_chevron(&chevron, expanded).await;
            }
            None => {}
        }

        // Profile-driven embedded page: the `expand_toggle` is synthesized
        // during recursive resolve (no gate in a one-shot snapshot), so there
        // is no `Mutable` to poke and the view store is the whole gesture
        // (RATIFIED 2026-07-16, Option B). The `expand_toggle` builder seeds
        // its gate from it on the next (re)build; the write bumps the render
        // generation.
        self.engine
            .ui_state()
            .set_block_expanded_view(target_str, expanded);

        // Fail loud: force the render pipeline to rebuild (recursive `snapshot`
        // warms one nested level per call, so loop to a short deadline like the
        // SUT's fixed-point re-snapshot) and warn if the target renders no
        // `expand_toggle` at all — the write would otherwise be silently
        // absorbed.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let _ = self.engine.snapshot(&root_uri);
            if self.engine.ui_state().expand_toggle_observed(target_str) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                tracing::warn!(
                    target_id = %target_str,
                    %root_uri,
                    "set_block_expanded: recorded view-local expansion for a target that renders \
                     no expand_toggle; the flip will not be visible (view-state write absorbed)."
                );
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
    }

    /// Headless caret CLICK: locate the caret the way a user's eye does —
    /// either an `expand_toggle` node or a `tree_item` chevron — read its
    /// CURRENT gate and flip it, running the same handler body the production
    /// chevron's `on_mouse_down` runs. No direction argument: the click owns
    /// the toggle, exactly like a mouse press on the glyph. Fails loud when
    /// the target renders no caret at all — a caret that isn't rendered
    /// cannot be clicked.
    async fn click_expand_toggle(&self, target: &EntityUri) -> Result<()> {
        let root_uri = holon_api::root_layout_block_uri();
        let target_str = target.as_str();
        // Live rows (main panel, sidebars) exist only in the router's
        // per-block trees — a one-shot `snapshot_reactive` stops at live
        // slots. Bootstrap the router exactly like `drop_entity` does.
        self.router.ensure_block_watch(&root_uri);
        self.router
            .wait_until_ready(Duration::from_secs(2))
            .await
            .context("router not ready before click_expand_toggle")?;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match self.find_caret(target_str) {
                Some(CaretTarget::Node(found)) => {
                    let expanded = !found.gate.get();
                    return self
                        .flip_expand_toggle_node(target_str, &found, expanded)
                        .await;
                }
                Some(CaretTarget::TreeChevron(chevron)) => {
                    let expanded = !chevron.expanded.get();
                    return self.flip_tree_chevron(&chevron, expanded).await;
                }
                None => {}
            }
            if Instant::now() >= deadline {
                anyhow::bail!(
                    "click_expand_toggle: {target_str} renders neither an `expand_toggle` node \
                     nor a tree_item chevron within 2s — there is no caret to click (leaf row, \
                     `show_chevron: false`, or the row is not mounted). Caret-bearing widgets \
                     in the live trees: [{}]",
                    self.caret_census().join(", ")
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn send_key_chord(
        &self,
        root_block_id: &EntityUri,
        _: &ReactiveViewModel,
        entity_id: &EntityUri,
        chord: &KeyChord,
        extra_params: HashMap<String, Value>,
    ) -> Result<bool> {
        // Establish the router's drain tasks (root + recursively-watched
        // descendants) and wait for the first emission to land BEFORE
        // building the focus path. The router warms `block_contents` as
        // each `live_block` becomes visible; without this barrier, fresh
        // descendant watchers return empty rows from `snapshot_reactive`
        // and the focus path can't find blocks rendered through nested
        // queries (main panel rows, sidebar items).
        self.router.ensure_block_watch(root_block_id);
        self.router
            .wait_until_ready(Duration::from_secs(2))
            .await
            .context("block contents not populated within timeout")?;

        // Chord dispatch clicks the entity before pressing the chord (see
        // the GPUI driver), and that click re-opens the block's editor. Seed
        // the caret mirror like the resulting editor mount would — a cursor
        // tracked during an earlier editor session on this block is stale.
        // When the entity is ALREADY the focused editor no click happens
        // (the chord goes straight to the open editor, like a real user),
        // so the tracked caret must be left untouched — mirrors the
        // already-active early-return in the PBT ref's
        // `model_chord_click_focus`.
        if self.engine.focused_block().as_ref() != Some(entity_id) {
            self.editor_mirror
                .seed_for_click(&self.engine, entity_id)
                .await
                .with_context(|| format!("send_key_chord: caret seed for clicked {entity_id}"))?;
        }

        let input = WidgetInput::KeyChord {
            keys: chord.0.clone(),
        };

        // Poll the router's cross-block focus path until either the entity
        // is reachable or we time out. The router auto-extends watches to
        // nested live_blocks via `process_emission`, but those emissions
        // are async — root emits first, then sidebars/main panel, then
        // their descendants. A bulk-added block (`block:bulk-0-7` in the
        // PBT) may live three levels deep, and `wait_until_ready` only
        // confirms root populated. Without the poll we race the chord
        // against the descendant fan-out.
        let deadline = Instant::now() + Duration::from_secs(2);
        let action = loop {
            if let Some(action) = self.router.bubble_input(entity_id, &input) {
                break Some(action);
            }
            if Instant::now() >= deadline {
                break None;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };

        // ALLOW(fallback): pre-existing one-shot DFS escape hatch with explicit
        // warn Final fallback: if the router never saw the entity within the
        // poll window, build a fresh engine-snapshot focus path. This is
        // the same pattern GPUI uses for chord resolution when its router
        // is mid-fan-out, and it forces `ensure_watching` for every
        // live_block on the descent.
        let action = match action {
            Some(action) => Some(action),
            None => {
                let engine_for_resolver = self.engine.clone();
                let resolver: crate::focus_path::LiveBlockResolver =
                    Arc::new(move |block_id: &EntityUri| {
                        Some(Arc::new(engine_for_resolver.snapshot_reactive(block_id)))
                    });

                let root_tree = Arc::new(self.engine.snapshot_reactive(root_block_id));
                let fp = crate::focus_path::build_focus_path_with_resolver(
                    &root_tree,
                    entity_id,
                    resolver.as_ref(),
                );
                if std::env::var("HOLON_DEBUG_CHORD").is_ok() {
                    eprintln!(
                        // ALLOW(fallback): debug message describing existing
                        // fallback path
                        "[CHORD-FALLBACK] router timeout for entity={} chord={:?}; engine \
                         fp_found={}",
                        entity_id,
                        chord,
                        fp.is_some(),
                    );
                    if let Some(fp) = &fp {
                        eprintln!("  engine path ids: {:?}", fp.entity_ids());
                    }
                    eprintln!("  router state:\n{}", self.router.diagnostic_snapshot());
                }
                fp.and_then(|fp| fp.bubble_input(entity_id, &input))
            }
        };

        match action {
            Some(InputAction::ExecuteOperation {
                entity_name,
                operation,
                entity_id,
            }) => {
                let mut params = HashMap::new();
                params.insert("id".into(), Value::String(entity_id.to_string()));
                params.extend(extra_params);
                let tick_snapshot = self.router.current_tick();
                self.synthetic_dispatch(&entity_name, &operation.name, params)
                    .await?;
                self.settle_after(tick_snapshot).await?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn resolve_key_chord(
        &self,
        // Part of the UserDriver contract (callers pass the layout root); no
        // resolve impl consumes it — they key off the router / root_tree.
        _: &EntityUri,
        root_tree: &ReactiveViewModel,
        entity_id: &EntityUri,
        chord: &KeyChord,
    ) -> Option<String> {
        // If the router's index is populated, use it; otherwise fall back to
        // the trait default (build a fresh index from root_tree).
        if self.router.is_ready() {
            let input = WidgetInput::KeyChord {
                keys: chord.0.clone(),
            };
            match self.router.bubble_input(entity_id, &input) {
                Some(InputAction::ExecuteOperation { operation, .. }) => {
                    return Some(operation.name);
                }
                _ => return None,
            }
        }
        // ALLOW(fallback): pre-existing one-shot escape hatch when router has
        // no path Fallback: one-shot DFS+bubble from the tree snapshot.
        let input = WidgetInput::KeyChord {
            keys: chord.0.clone(),
        };
        match crate::focus_path::bubble_input_oneshot(root_tree, entity_id, &input) {
            Some(InputAction::ExecuteOperation { operation, .. }) => Some(operation.name),
            _ => None,
        }
    }

    /// Override walks the router's per-block content store rather than the
    /// passed `root_tree`. `snapshot_reactive` only resolves the root level —
    /// drop_zone / draggable widgets live inside nested blocks, which the
    /// router has been keeping warm since `ensure_block_watch`.
    ///
    /// Lazy population: `block_contents` fills incrementally as `live_block`
    /// slots resolve their nested trees. The reference state may pick a
    /// source block that exists in the focus tree before its router entry
    /// has populated. Poll until the Draggable for `source_id` AND the
    /// DropZone for `target_id` appear, then dispatch. Bail loud on
    /// timeout — that means the source/target was never rendered and the
    /// gesture would have been impossible for a real user.
    async fn drop_entity(
        &self,
        root_block_id: &EntityUri,
        source_id: &EntityUri,
        target_id: &EntityUri,
    ) -> Result<bool> {
        // Bootstrap router on the layout root. `send_key_chord` does this
        // too — without it, drop_entity sees an empty router when it's the
        // first user verb after StartApp.
        self.router.ensure_block_watch(root_block_id);
        self.router
            .wait_until_ready(Duration::from_secs(2))
            .await
            .context("router not ready before drop_entity")?;

        let deadline = Instant::now() + drop_widget_timeout();
        let operation = loop {
            let mut found_source = false;
            let mut target_op: Option<holon_api::render_types::OperationDescriptor> = None;
            {
                let contents = self.router.block_contents.lock().unwrap();
                for tree in contents.values() {
                    walk_tree(tree, &mut |n| {
                        if !found_source
                            && n.widget_name().as_deref() == Some("draggable")
                            && n.row_id().map(|uri| uri.to_string()).as_deref()
                                == Some(source_id.as_str())
                            && node_drag_drop_operation(n).is_some()
                        {
                            found_source = true;
                        }
                        if target_op.is_none()
                            && n.widget_name().as_deref() == Some("drop_zone")
                            && n.row_id().map(|uri| uri.to_string()).as_deref()
                                == Some(target_id.as_str())
                        {
                            target_op = node_drag_drop_operation(n).map(|w| w.descriptor.clone());
                        }
                    });
                    if found_source && target_op.is_some() {
                        break;
                    }
                }
            }
            if let (true, Some(operation)) = (found_source, target_op) {
                break operation;
            }
            if Instant::now() >= deadline {
                let diag = self.router.diagnostic_snapshot();
                if !found_source {
                    anyhow::bail!(
                        "drop_entity: no Draggable widget offering a drag covers source block \
                         {source_id} after {:?} — the source's block tree never populated in the \
                         router (live_block slot didn't resolve), the block's render template \
                         doesn't include `draggable(...)`, or the row is not offered the drag's \
                         operation (the write tier refuses it).\nRouter diagnostic:\n{diag}",
                        drop_widget_timeout()
                    );
                }
                anyhow::bail!(
                    "drop_entity: no DropZone widget offering a drop renders for target block \
                     {target_id} after {:?} — the target's block tree never populated in the \
                     router (live_block slot didn't resolve), the block's render template \
                     doesn't include `drop_zone(...)`, or the row is not offered the drop's \
                     operation (the write tier refuses it).\nRouter diagnostic:\n{diag}",
                    drop_widget_timeout()
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };

        let tick_snapshot = self.router.current_tick();
        let Some(intent) = build_drop_intent(source_id, target_id, &operation) else {
            anyhow::bail!(
                "drop_entity: {source_id} dropped on itself — a block cannot become its own \
                 parent, and the production drop zones refuse this dispatch too"
            );
        };
        self.apply_intent(intent).await?;
        self.settle_after(tick_snapshot)
            .await
            .context("drop dispatch")?;
        Ok(true)
    }

    /// Headless per-keystroke routing. Mirrors the production GPUI editor:
    /// char keys mutate the focused block's `MutableText` in Loro one
    /// codepoint at a time; Enter / Backspace-at-0 / Tab / Shift+Tab
    /// dispatch their structural intents at the live cursor (same path
    /// `editor_view.rs:548-619` takes from `capture_action`).
    ///
    /// Without this override, atomic editor PBT primitives (`TypeChars`,
    /// `PressKey`, `DeleteBackward`, `MoveCursor`) bail at the trait
    /// default and the keystroke-driven bug surface — sync race between
    /// MutableText writes and `block.content` SQL projection — never
    /// reaches the headless pipeline.
    async fn send_raw_keystroke(&self, keystroke: &str, modifiers: &[&str]) -> Result<()> {
        self.editor_mirror
            .handle_keystroke(&self.engine, keystroke, modifiers)
            .await
    }

    /// Headless caret observation: read the `HeadlessEditorMirror`'s tracked
    /// byte cursor (same map `send_raw_keystroke` advances). Keyed by the
    /// full URI string, matching `handle_keystroke`'s `block_uri.to_string()`.
    fn editor_cursor_byte(&self, block_id: &EntityUri) -> Result<Option<usize>, String> {
        Ok(self.editor_mirror.tracked_cursor(&block_id.to_string()))
    }

    fn surface_chars_before_content(
        &self,
        block_id: &EntityUri,
        content_byte: usize,
    ) -> Result<usize, String> {
        self.editor_mirror
            .surface_chars_before_content(&block_id.to_string(), content_byte)
            .map_err(|e| format!("{e:#}"))
    }

    /// Tree-aware click: dispatch the bound `click_intent()` if the node has
    /// one, else fall through to `click_entity` (cursor placement). Headless
    /// — synchronous resolution against the passed `root_tree`, no router
    /// warm-up needed because the caller already produced the tree.
    async fn click_entity_with_tree(
        &self,
        _: &EntityUri,
        root_tree: &ReactiveViewModel,
        entity_id: &EntityUri,
        region: &str,
    ) -> Result<bool> {
        if let Some(intent) = crate::focus_path::find_click_intent_oneshot(root_tree, entity_id) {
            self.apply_intent(intent).await?;
            return Ok(true);
        }
        self.click_entity(entity_id, region).await?;
        Ok(false)
    }

    // ── Observation verbs ──────────────────────────────────────────────
    //
    // Headless answers via VM-tree walk over the router's per-block
    // snapshots. The router warms watches as nested `live_block`s
    // resolve, so the panel's tree may take a moment to populate after
    // app start — callers that need synchronous answers must
    // `warm_for_block` first.

    fn is_widget_visible(&self, entity_id: &EntityUri) -> bool {
        let contents = self.router.block_contents.lock().unwrap();
        contents.values().any(|tree| {
            let mut found = false;
            walk_tree(tree, &mut |n| {
                if !found && n.entity_id().as_ref() == Some(entity_id) {
                    found = true;
                }
            });
            found
        })
    }

    fn is_in_region(&self, entity_id: &EntityUri, region: holon_api::Region) -> bool {
        self.entities_in_region(region)
            .iter()
            .any(|uri| uri == entity_id)
    }

    fn entities_in_region(&self, region: holon_api::Region) -> Vec<holon_api::EntityUri> {
        let panel_id = region_panel_block_id(region);
        let contents = self.router.block_contents.lock().unwrap();
        let Some(tree) = contents.get(&panel_id) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        walk_tree(tree, &mut |n| {
            if let Some(uri) = n.entity_id() {
                out.push(uri);
            }
        });
        out
    }

    /// Headless has no viewport, so "reachable by scrolling" == "in tree".
    /// Same answer as `entities_in_region`.
    fn reachable_entities_in_region(&self, region: holon_api::Region) -> Vec<holon_api::EntityUri> {
        self.entities_in_region(region)
    }

    /// No-op: headless has no viewport. Tests that exercise scrolling as
    /// a user verb must run against a screen driver.
    async fn scroll_to_entity(&self, _: &EntityUri) -> Result<()> {
        Ok(())
    }

    fn click_intent_of(&self, entity_id: &EntityUri) -> Option<OperationIntent> {
        let contents = self.router.block_contents.lock().unwrap();
        for tree in contents.values() {
            if let Some(intent) = crate::focus_path::find_click_intent_oneshot(tree, entity_id) {
                return Some(intent);
            }
        }
        None
    }

    fn displayed_text(&self, entity_id: &EntityUri) -> Option<String> {
        let contents = self.router.block_contents.lock().unwrap();
        for tree in contents.values() {
            let mut result: Option<String> = None;
            walk_tree(tree, &mut |n| {
                if result.is_some() {
                    return;
                }
                if n.entity_id().as_ref() == Some(entity_id) {
                    result = n.prop_str("content");
                }
            });
            if result.is_some() {
                return result;
            }
        }
        None
    }
}

/// Map a `Region` to the block id of the default-layout panel that hosts
/// it. The PBT seeds the default layout (`assets/default/index.org`); custom
/// layouts that move panels to other block ids would need this map updated
/// — but the PBT generators that drive `Region`-based queries are scoped to
/// the default layout for exactly that reason.
fn region_panel_block_id(region: holon_api::Region) -> EntityUri {
    let key = match region {
        holon_api::Region::LeftSidebar => "block:default-left-sidebar",
        holon_api::Region::Main => "block:default-main-panel",
        holon_api::Region::RightSidebar => "block:default-right-sidebar",
    };
    EntityUri::parse(key).expect("static panel-key literals are valid EntityUris")
}

// ── HeadlessInputRouter ───────────────────────────────────────────────

/// Per-block content store for headless tests.
///
/// Stores a `HashMap<block_id, Arc<ReactiveViewModel>>` updated by
/// per-block drain tasks. Uses `build_focus_path_cross_block` for
/// `bubble_input` — no flattened index, no splice/shift bookkeeping.
struct HeadlessInputRouter {
    engine: Arc<ReactiveEngine>,
    /// `None` in a session without Turso: it has no CDC to wait for.
    query_engine: Option<Arc<dyn holon_api::QueryEngine>>,
    /// Per-block content snapshots. Updated by drain tasks on each emission.
    block_contents: Arc<Mutex<HashMap<EntityUri, Arc<ReactiveViewModel>>>>,
    /// block_id → its drain task's barrier.
    watches: Arc<Mutex<HashMap<EntityUri, DrainBarrier>>>,
    /// Set when the first emission has been applied.
    ready: Arc<tokio::sync::Notify>,
    /// Root block id, established on the first `ensure_block_watch` call.
    root_block_id: OnceLock<EntityUri>,
    /// Bumped after every emission. Readers snapshot it before a dispatch to
    /// see that the dispatch had an effect.
    last_patch_tick: AtomicU64,
    /// F_drop: cancellation notifier for drain tasks.
    cancel: Arc<tokio::sync::Notify>,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
}

/// Only detects a hang: `settle_after` returns as soon as its targets hold.
const SETTLE_HANG_DEADLINE: Duration = Duration::from_secs(120);

/// Asks a drain task to apply every emission its stream holds ready and to
/// answer with how many it applied.
type DrainBarrier = tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<usize>>;

/// How long `drop_entity` polls `block_contents` for the source/target
/// widgets before bailing. Override via `HOLON_PBT_DROP_TIMEOUT_MS`.
const DEFAULT_DROP_WIDGET_TIMEOUT_MS: u64 = 5000;

fn drop_widget_timeout() -> Duration {
    let ms = std::env::var("HOLON_PBT_DROP_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse().ok()) // ALLOW(ok): malformed env var → use default
        .unwrap_or(DEFAULT_DROP_WIDGET_TIMEOUT_MS);
    Duration::from_millis(ms)
}

impl HeadlessInputRouter {
    fn new(engine: Arc<ReactiveEngine>) -> Arc<Self> {
        let query_engine = engine.session().query_engine();
        Arc::new(Self {
            engine,
            query_engine,
            block_contents: Arc::new(Mutex::new(HashMap::new())),
            watches: Arc::new(Mutex::new(HashMap::new())),
            ready: Arc::new(tokio::sync::Notify::new()),
            root_block_id: OnceLock::new(),
            last_patch_tick: AtomicU64::new(0),
            cancel: Arc::new(tokio::sync::Notify::new()),
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        })
    }

    fn is_ready(&self) -> bool {
        let contents = self.block_contents.lock().unwrap();
        self.root_block_id
            .get()
            .map(|r| contents.contains_key(r))
            .unwrap_or(false)
    }

    fn current_tick(&self) -> u64 {
        self.last_patch_tick.load(Ordering::Acquire)
    }

    async fn wait_until_ready(&self, timeout: Duration) -> Result<()> {
        if self.is_ready() {
            return Ok(());
        }
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                anyhow::bail!("timed out waiting for block contents to populate");
            }
            let notified = self.ready.notified();
            tokio::select! {
                _ = notified => {
                    if self.is_ready() {
                        return Ok(());
                    }
                }
                _ = tokio::time::sleep(remaining) => {
                    anyhow::bail!("timed out waiting for block contents to populate");
                }
            }
        }
    }

    async fn settle_after(&self, snapshot: u64) -> Result<()> {
        let deadline = Instant::now() + SETTLE_HANG_DEADLINE;
        while self.current_tick() == snapshot {
            if Instant::now() >= deadline {
                anyhow::bail!(
                    "the gesture had no effect: emission tick still at {snapshot} after \
                     {SETTLE_HANG_DEADLINE:?}"
                );
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        self.settle_delivery(deadline).await
    }

    async fn settle_delivery(&self, deadline: Instant) -> Result<()> {
        loop {
            let owed = match &self.query_engine {
                Some(engine) => engine.delivery_owed().await?,
                None => Vec::new(),
            };
            let drained = if owed.is_empty() {
                let drained = self.drain_round().await;
                if drained == 0 {
                    return Ok(());
                }
                drained
            } else {
                0
            };
            if Instant::now() >= deadline {
                if owed.is_empty() {
                    anyhow::bail!(
                        "not settled within {SETTLE_HANG_DEADLINE:?}; stage router-drain at \
                         {drained} emissions applied in the last round, target 0"
                    );
                }
                anyhow::bail!(
                    "not settled within {SETTLE_HANG_DEADLINE:?}; owed: [{}]",
                    owed.iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join("; ")
                );
            }
            if !owed.is_empty() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
    }

    /// Ask every drain task to apply what its stream holds ready; the sum of
    /// emissions they applied.
    async fn drain_round(&self) -> usize {
        let acks: Vec<_> = {
            let watches = self.watches.lock().unwrap();
            watches
                .values()
                .filter_map(|barrier| {
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    // A closed barrier is a task whose stream ended: it has
                    // nothing left to apply.
                    barrier.send(tx).is_ok().then_some(rx)
                })
                .collect()
        };
        let mut drained = 0;
        for ack in acks {
            drained += ack.await.unwrap_or(0); // ALLOW(fallback): a task that ended while asked has nothing left to apply
        }
        drained
    }

    /// Human-readable summary of what the router has populated. Used by
    /// `drop_entity`'s timeout error so the test log shows exactly which
    /// blocks resolved, which widgets they contain, and what was missing.
    fn diagnostic_snapshot(&self) -> String {
        let contents = self.block_contents.lock().unwrap();
        let watches = self.watches.lock().unwrap();
        let watched: Vec<_> = watches.keys().cloned().collect();
        let populated: Vec<_> = contents.keys().cloned().collect();
        let mut row_ids_per_widget: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for (block_id, tree) in contents.iter() {
            walk_tree(tree, &mut |n| {
                let Some(name) = n.widget_name() else { return };
                if matches!(name.as_str(), "draggable" | "drop_zone" | "live_block") {
                    let row = n
                        .row_id()
                        .map(|uri| uri.to_string())
                        .unwrap_or_else(|| "<no row_id>".into());
                    row_ids_per_widget
                        .entry(name)
                        .or_default()
                        .push((block_id.to_string(), row));
                }
            });
        }
        let mut s = String::new();
        s.push_str(&format!(
            "  watches      ({}): {watched:?}\n",
            watched.len()
        ));
        s.push_str(&format!(
            "  populated    ({}): {populated:?}\n",
            populated.len()
        ));
        for (widget, entries) in &row_ids_per_widget {
            s.push_str(&format!(
                "  widget {widget:>11} ({}): {entries:?}\n",
                entries.len()
            ));
        }
        s
    }

    fn bubble_input(&self, entity_id: &EntityUri, input: &WidgetInput) -> Option<InputAction> {
        let contents = self.block_contents.lock().unwrap();
        let root_id = self.root_block_id.get()?;
        let root_content = contents.get(root_id)?;
        let fp =
            crate::focus_path::build_focus_path_cross_block(root_content, &contents, entity_id)?;
        fp.bubble_input(entity_id, input)
    }

    fn ensure_block_watch(self: &Arc<Self>, block_id: &EntityUri) {
        let _ = self.root_block_id.set(block_id.clone());

        {
            let watches = self.watches.lock().unwrap();
            if watches.contains_key(block_id) {
                return;
            }
        }

        let stream = self.engine.watch(block_id);
        let router_weak = Arc::downgrade(self);
        let cancel = self.cancel.clone();
        let cancelled = self.cancelled.clone();
        let bid = block_id.clone();
        let (barrier, mut barrier_rx) =
            tokio::sync::mpsc::unbounded_channel::<tokio::sync::oneshot::Sender<usize>>();

        tokio::spawn(async move {
            use futures::FutureExt;
            use futures::StreamExt;
            let mut stream = stream;
            let apply = |rvm| {
                let Some(router) = router_weak.upgrade() else {
                    return false;
                };
                router.process_emission(&bid, Arc::new(rvm));
                true
            };
            loop {
                if cancelled.load(Ordering::Acquire) {
                    break;
                }
                let notified = cancel.notified();
                tokio::select! {
                    maybe_rvm = stream.next() => {
                        let Some(rvm) = maybe_rvm else { break };
                        if !apply(rvm) { break }
                    }
                    Some(ack) = barrier_rx.recv() => {
                        let mut applied = 0;
                        let mut ended = false;
                        loop {
                            match stream.next().now_or_never() {
                                Some(Some(rvm)) => {
                                    if !apply(rvm) { ended = true; break }
                                    applied += 1;
                                }
                                Some(None) => { ended = true; break }
                                None => break,
                            }
                        }
                        let _ = ack.send(applied); // ALLOW(fallback): the asker gave up waiting
                        if ended { break }
                    }
                    _ = notified => break,
                }
            }
        });

        self.watches
            .lock()
            .unwrap()
            .insert(block_id.clone(), barrier);
    }

    fn process_emission(self: &Arc<Self>, block_id: &EntityUri, rvm: Arc<ReactiveViewModel>) {
        let was_first_root = {
            let mut contents = self.block_contents.lock().unwrap();
            let is_root = self
                .root_block_id
                .get()
                .map(|r| r == block_id)
                .unwrap_or(false);

            if contents.is_empty() && !is_root {
                tracing::debug!(
                    block_id = %block_id,
                    "process_emission: dropping pre-root nested emission"
                );
                return;
            }

            let was_empty = contents.is_empty();
            contents.insert(block_id.clone(), rvm.clone());
            was_empty
        };

        self.last_patch_tick.fetch_add(1, Ordering::AcqRel);

        let mut nested = HashSet::new();
        collect_nested_block_refs(&rvm, &mut nested);
        for nested_id in &nested {
            if nested_id == block_id {
                continue;
            }
            self.ensure_block_watch(nested_id);
        }

        if was_first_root {
            self.ready.notify_waiters();
        }
    }
}

impl Drop for HeadlessInputRouter {
    fn drop(&mut self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Release);
        self.cancel.notify_waiters();
        self.watches.lock().unwrap().clear();
    }
}

/// Walk a `ReactiveViewModel` tree to discover direct `LiveBlock` children
/// (stops at LiveBlock boundaries — does not recurse into their slots).
fn collect_nested_block_refs(node: &ReactiveViewModel, out: &mut HashSet<EntityUri>) {
    if node.widget_name().as_deref() == Some("live_block") {
        if let Some(block_id) = node.prop_str("block_id") {
            out.insert(
                EntityUri::parse(&block_id)
                    .expect("live_block props[\"block_id\"] must be a schemed EntityUri"),
            );
        }
        return;
    }

    for child in &node.children {
        collect_nested_block_refs(child, out);
    }

    if let Some(ref view) = node.collection {
        let items: Vec<_> = view.items.lock_ref().iter().cloned().collect();
        for item in &items {
            collect_nested_block_refs(item, out);
        }
    }

    if let Some(ref slot) = node.slot {
        let guard = slot.content.lock_ref();
        collect_nested_block_refs(&guard, out);
    }
}
