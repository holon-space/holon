use std::sync::Arc;
use std::sync::Mutex;

use futures_signals::signal::ReadOnlyMutable;
use futures_signals::signal::SignalExt;
use gpui::prelude::*;
use gpui::*;
use gpui_component::RopeExt;
use gpui_component::input::Backspace;
use gpui_component::input::Enter;
use gpui_component::input::Escape;
use gpui_component::input::IndentInline;
use gpui_component::input::Input;
use gpui_component::input::InputEvent;
use gpui_component::input::InputState;
use gpui_component::input::MoveDown;
use gpui_component::input::MoveUp;
use gpui_component::input::OutdentInline;
use gpui_component::input::Paste;
use gpui_component::menu::PopupMenuItem;
use holon_api::widget_spec::DataRow;
use holon_frontend::cell::CursorBias;
use holon_frontend::cell::TextOp;
use holon_frontend::cell::compute_text_delta;
use holon_frontend::editor_source::SurfaceSeed;
use holon_frontend::editor_view_model::ConvergeDirective;
use holon_frontend::editor_view_model::EditorAction;
use holon_frontend::editor_view_model::EditorKey;
use holon_frontend::editor_view_model::EditorViewModel;
use holon_frontend::editor_view_model::StructuralCaret;
use holon_frontend::editor_view_model::structural_block_action;
use holon_frontend::input::InputAction;
use holon_frontend::input::WidgetInput;
use holon_frontend::navigation::Boundary;
use holon_frontend::navigation::CursorHint;
use holon_frontend::navigation::NavDirection;
use holon_frontend::own_writes::RowVerdict;
use holon_frontend::popup_menu::PopupState;
use holon_frontend::reactive::BuilderServices;

use crate::geometry::BoundsRegistry;
use crate::navigation_state::NavigationState;
use crate::render::builders::style::LayoutStyle;
use crate::share_ui::ShareTrigger;

/// A persistent GPUI view for an editable text field.
///
/// Thin render/IO adapter, NOT a buffer owner. `EditorView` translates GPUI
/// input events into `EditorViewModel` calls and reflects the VM's decisions
/// back into the `InputState` entity it drives — it holds no buffer text and
/// no sequence counter of its own (the `previous_text` / `last_local_seq`
/// authority fields were removed in Increment 2).
///
/// Authority split:
/// - `EditorViewModel` (framework-agnostic) owns the buffer, the local write
///   sequence, and the echo/convergence policy that decides when an incoming
///   external value is adopted, converged, or ignored as a self-echo.
/// - `EditorView` owns only GPUI/window state: the `InputState` entity, GPUI
///   action capture, IME (`EntityInputHandler`) wiring, window focus, the
///   slash/link popup overlay, and the subscriptions that splice external
///   row/peer/remote-delta updates into `InputState` off the render path.
///
/// The render path never mutates the buffer: it reads VM decisions and applies
/// them to `InputState`, keeping the VM the single source of truth for text.
pub struct EditorView {
    input: Entity<InputState>,
    controller: Arc<Mutex<EditorViewModel>>,
    row_id: String,
    services: Arc<dyn BuilderServices>,
    nav: NavigationState,
    /// The row cell of the node painted last (see [`Self::bind_row`]). A node
    /// can carry a copy that nobody writes again, so a kept editor must follow
    /// the node it is painted with, not the one it was made with.
    row: Option<ReadOnlyMutable<Arc<DataRow>>>,
    /// Converges the editor to each value of `row`. Cancelled on drop and when
    /// `bind_row` takes another cell.
    _row_subscription: Option<Task<()>>,
    field: String,
    /// Cancelled on drop. Subscribes to the in-memory `focused_block` signal
    /// and grabs window focus when focus becomes this editor's `row_id`
    /// (ADR 0010: window focus follows the signal, never a Turso matview).
    _focus_subscription: Option<Task<()>>,
    /// Cancelled on drop. Subscribes to `MutableText.remote_deltas()`
    /// and splices remote edits into InputState via
    /// `replace_text_in_range_silent`.
    _remote_delta_subscription: Option<Task<()>>,
    /// Bounds registry threaded from `GpuiRenderContext` so the popup
    /// overlay can register each item as a tracked widget. Lets the PBT
    /// driver observe the popup state via `wait_for_widget_kind` instead
    /// of poking the EditorViewModel directly.
    bounds_registry: BoundsRegistry,
    /// Persistent scroll state for the slash/link popup overlay. Kept on the
    /// view (not rebuilt per render) so `scroll_to_item` can keep the
    /// keyboard-selected entry in view and the user's manual scroll survives
    /// re-renders while the menu is open.
    popup_scroll: ScrollHandle,
    /// Last popup `selected_index` we programmatically scrolled into view.
    /// `scroll_to_item` must run ONLY when the keyboard selection actually
    /// moves — calling it every render (as the first cut of the 07-18 fix did)
    /// re-snaps the viewport to the selected row on every unrelated re-render
    /// (cursor blink, data-sync notify, signal ticks), which silently defeats
    /// the user's own mouse-wheel scroll: the menu appears to cap at the first
    /// screenful with "no scroll" (dogfood 2026-07-19). `None` while the popup
    /// is closed so the next open scrolls back to the top.
    popup_scrolled_index: std::cell::Cell<Option<usize>>,
    /// Last window-focus state observed by the render-path reconcile gate
    /// (`focus_transition`). Used to detect the frame where focus first arrives
    /// (false→true), the moment the builder may converge a focused editor
    /// before the user has typed. The focus binding clears it when the focus
    /// authority comes back, because an editor that is not painted meanwhile
    /// sees no frame without focus.
    prev_focused: std::cell::Cell<bool>,
    /// The soft-keyboard focus generation this editor claimed on its last
    /// focus-gain (see `crate::soft_keyboard::editor_focus_gained`). Passed
    /// back on blur so a stale editor's late-arriving blur cannot hide the
    /// keyboard after a successor already claimed focus. Zero = never gained
    /// focus.
    focus_gen: std::cell::Cell<u64>,
}

/// A context-menu label registered in the bounds registry, so a test can find
/// where the item is painted and that the menu is open.
fn menu_item_label(
    el_id: String,
    text: &'static str,
    row_id: &str,
    registry: &BoundsRegistry,
) -> impl Fn(&mut Window, &mut App) -> gpui::AnyElement + 'static {
    let row_id = row_id.to_string();
    let registry = registry.clone();
    move |_window, _cx| {
        crate::geometry::tracked(
            el_id.clone(),
            gpui::div().child(text).into_any_element(),
            &registry,
            "editor_menu_item",
            Some(&row_id),
            true,
            Some(Arc::from(text)),
        )
        .into_any_element()
    }
}

/// The `source` of a converge onto the person's own undo or redo.
pub(crate) const UNDO_RESEED: &str = "undo_reseed";

/// The `source` of a converge onto the line read after the last answer.
const OWN_WRITE_READ: &str = "own_write_read";

impl EditorView {
    // Renders from many independently-owned pieces of view state; grouping them
    // is a view refactor, not a lint fix.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        _: String,
        content: String,
        field: String,
        row_id: String,
        row_uri: holon_api::EntityUri,
        operations: Vec<holon_api::render_types::OperationWiring>,
        triggers: Vec<holon_frontend::input_trigger::InputTrigger>,
        services: Arc<dyn BuilderServices>,
        nav: NavigationState,
        // Shared per-row data cell from `ReactiveRowSet`. When `Some`, the
        // editor subscribes to it and keeps `InputState` in sync with
        // backend updates. When `None` (snapshot/test paths), the editor
        // shows the initial `content` and never updates from data.
        data: Option<ReadOnlyMutable<Arc<DataRow>>>,
        bounds_registry: BoundsRegistry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let context_params = std::collections::HashMap::from([(
            "id".into(),
            holon_api::Value::String(row_id.clone()),
        )]);
        let field_for_subscription = field.clone();
        let mut controller =
            EditorViewModel::new(operations, triggers, context_params, field, content.clone());
        controller.set_async_context(services.clone());
        // The keystroke sink is where an empty-born block stops being reapable.
        if let Some(newborns) = services.ephemeral_newborns() {
            controller.set_ephemeral_newborns(newborns);
        }
        // Attach a `Cell<String>` if the cell registry can resolve one.
        // Headless / stub / test paths leave it unattached and the VM's
        // pass-through CRDT methods become no-ops.
        match services.editable_text(&row_uri, &field_for_subscription) {
            Ok(cell) => controller.attach_cell(cell),
            // No registry at all: after start-up installs one this is an
            // impossible state with the CRDT enabled, and it silently demotes
            // EVERY keystroke to the on-blur funnel — so it is shouted about
            // rather than swallowed. It stays reachable, and quiet, in a
            // deliberately CRDT-less wiring.
            Err(e) if !services.cell_registry_wired() => {
                tracing::error!(
                    "no editor-cell registry for {row_id}: every keystroke will write through \
                     the on-blur funnel instead of the per-keystroke CRDT cell ({e:#})"
                );
            }
            // This ONE row has no node yet — a creation slot before its first
            // keystroke. Ordinary, and the slot's own path creates the node.
            Err(e) => {
                tracing::debug!("no cell for {row_id} yet: {e:#}");
            }
        }

        // Increment G — seed `InputState` from the cell authority when a cell
        // is attached. `remote_deltas()` delivers only FUTURE deltas, so
        // without this seed a freshly-mounted cell-attached editor would
        // display the SQL-projected `content` prop until the first delta — the
        // transient staleness the removed just-focused render backstop used to
        // cure. The cell text is synchronously readable here (`current_text()`
        // is a synchronous borrow, already used below to seed the VM buffer).
        // Building `input` AFTER `attach_cell` means no stale value ever
        // exists. No cell (unwired / headless) → seed from `content`, exactly
        // as before.
        let cell_attached = controller.has_cell();
        let seed_value = if cell_attached {
            controller.current_text().unwrap_or_default()
        } else {
            content.clone()
        };
        let controller = Arc::new(Mutex::new(controller));

        let input = cx.new(|cx| {
            let row_id_for_menu = row_id.clone();
            let registry_for_menu = bounds_registry.clone();
            // Bare block UUID (no `block:` scheme) — the form org files store
            // and the form the user pastes into org refs / hands to agents.
            let bare_block_id = row_uri.id().to_string();
            InputState::new(window, cx)
                .auto_grow(1, usize::MAX)
                .default_value(&seed_value)
                .context_menu_extender(move |menu, _window, _cx| {
                    let row_id_for_click = row_id_for_menu.clone();
                    let bare_for_copy = bare_block_id.clone();
                    let label = |id: &str, text: &'static str| {
                        menu_item_label(
                            format!("{id}-{row_id_for_menu}"),
                            text,
                            &row_id_for_menu,
                            &registry_for_menu,
                        )
                    };
                    menu.separator()
                        .item(
                            PopupMenuItem::element(label(
                                "editor-menu-copy-block-id",
                                "Copy block ID",
                            ))
                            .on_click(move |_, _window, cx| {
                                let copied = crate::clipboard::copy(bare_for_copy.clone(), cx);
                                crate::clipboard::say(
                                    copied.map(|()| format!("Copied block ID {bare_for_copy}")),
                                    cx,
                                );
                            }),
                        )
                        .item(
                            PopupMenuItem::element(label(
                                "editor-menu-share-subtree",
                                "Share subtree…",
                            ))
                            .on_click(move |_, _window, cx| {
                                ShareTrigger::trigger(row_id_for_click.clone(), cx);
                            }),
                        )
                })
        });

        // Resolve the owning document's `#+TODO:` vocabulary ONCE for this
        // editing session and converge the surface when it lands. Until it
        // does, the surface shows stored content — safe by construction,
        // because a buffer that is not keyword-headed commits on the content
        // channel and can never change a task state.
        {
            let services_for_vocab = services.clone();
            let block_for_vocab = row_uri.clone();
            let ctrl_for_vocab = controller.clone();
            // A key typed before this task ends commits on the vocabulary-free
            // channel. The watermark owes the check until the task drops it.
            let vocabulary_check = services.ui_watermark().map(|watermark| {
                watermark.register_check(format!("task vocabulary of {row_uri}"), || true)
            });
            cx.spawn(async move |this, cx| {
                let _vocabulary_check = vocabulary_check;
                let vocabulary = holon_frontend::editor_source::vocabulary_for_block(
                    services_for_vocab.as_ref(),
                    &block_for_vocab,
                )
                .await;
                #[cfg(feature = "pbt")]
                crate::bridge_hold::wait_while_answers_held().await;
                let vocabulary = match vocabulary {
                    Ok(Some(v)) => v,
                    // No query capability: nothing to read, so the surface
                    // stays UNCLASSIFIED (`Surface::Pending`) and its commits
                    // stay on the channel that cannot change a task state.
                    // Classifying under the parser's defaults instead would
                    // fabricate the one fact this whole seam exists to get
                    // right.
                    Ok(None) => {
                        tracing::debug!(
                            target: "editor.source_projection",
                            block = %block_for_vocab,
                            "no query capability; the editable surface stays the content column"
                        );
                        return;
                    }
                    Err(e) => {
                        tracing::error!(
                            target: "editor.source_projection",
                            block = %block_for_vocab,
                            "cannot resolve this document's task-keyword vocabulary ({e:#}); the \
                             editable surface shows stored content and the keyword is not editable"
                        );
                        return;
                    }
                };
                ctrl_for_vocab
                    .lock()
                    .unwrap()
                    .set_task_vocabulary(vocabulary);
                cx.update(|cx| {
                    let Some(view) = this.upgrade() else {
                        return;
                    };
                    for window_handle in cx.windows() {
                        let _ = window_handle.update(cx, |_, window, cx| {
                            view.update(cx, |this, cx| {
                                let Some(row) = this.row.as_ref().map(|row| row.get_cloned())
                                else {
                                    return;
                                };
                                this.follow_row("vocabulary_resolved", &row, window, cx);
                            });
                        });
                    }
                });
            })
            .detach();
        }

        // Subscribe to blur and change events.
        {
            let ctrl = controller.clone();
            let services_clone = services.clone();
            // The key an undo/redo arms its authority re-seed under.
            let row_uri_for_blur = row_uri.clone();
            let row_uri_for_reseed = row_uri.clone();
            cx.subscribe_in(
                &input,
                window,
                move |this, entity, event, window, cx| match event {
                    InputEvent::Focus => {
                        this.note_focus_gained();

                        // Promote this block to be the UiState.focused_block.
                        // Without this, clicking inside an editable_text gives
                        // the underlying Input gpui-focus but `focused_block`
                        // stays on whatever was focused before — chord keys and
                        // operations then dispatch against the wrong block. PBT
                        // inv-focus-matches-ref and the GeometryDriver read the
                        // focus from the engine's `focused_block_mutable()`
                        // Mutable, so this single write is the only update
                        // needed.
                        let my_uri = row_uri_for_blur.clone();
                        if services_clone.focused_block().as_ref() != Some(&my_uri) {
                            if caret_probe() {
                                eprintln!(
                                    "[focus-promote] gpui Focus event on row={my_uri} STEALS \
                                     focused_block from {:?}",
                                    services_clone.focused_block()
                                );
                            }
                            services_clone.set_focus(Some(my_uri));
                        }
                        let _ = entity;
                    }
                    InputEvent::Blur => {
                        this.note_blur_event(entity, window, cx);

                        let value = entity.read(cx).value().to_string();
                        let action = ctrl.lock().unwrap().on_blur(&value);
                        execute_action(action, &services_clone, this.input.entity_id(), cx);
                        // Cursor position is no longer persisted on blur:
                        // editor focus + caret are pure
                        // in-memory UI state (ADR 0010),
                        // not round-tripped through the Turso `editor_cursor`
                        // matview. The old persist-on-blur existed only to feed
                        // that matview's CDC back into window focus, which is
                        // exactly the steal-back path this removes.
                    }
                    InputEvent::Change => {
                        // The end of an IME composition: a row that waited for
                        // it comes in below the finished letter, so the write
                        // carries that row's keyword, marks and text.
                        let text = this.replay_pending_directive(window, cx);
                        let cursor_pos = entity.read(cx).cursor_position();
                        let cursor_line = cursor_pos.line as usize;
                        let current_line = text.lines().nth(cursor_line).unwrap_or("");
                        // `cursor_position().character` is a CHARACTER column;
                        // `on_text_changed` (→ `check_triggers`) slices the
                        // line by BYTE offset — convert here or multibyte
                        // content panics on a non-char-boundary slice.
                        let cursor_column = cursor_pos.character as usize;
                        let cursor_byte = current_line
                            .char_indices()
                            .nth(cursor_column)
                            .map(|(b, _)| b)
                            .unwrap_or(current_line.len());

                        let action = {
                            let mut vm = ctrl.lock().unwrap();
                            // A text that came from outside is in the buffer
                            // already. It may move or close an open menu, but
                            // only the person's own edit opens one.
                            if vm.buffer() == text && !vm.is_popup_active() {
                                EditorAction::None
                            } else {
                                vm.on_text_changed(current_line, cursor_byte)
                            }
                        };
                        // Route through the SAME applier the key handlers use:
                        // a keystroke can end a picker phase, and that carries
                        // text surgery `execute_action`'s no-window arm cannot
                        // do. Nothing here consumes a key — the change event
                        // has already happened.
                        let editor_id = this.input.entity_id();
                        let handle = window.window_handle();
                        let action = match apply_popup_action(
                            action,
                            &ctrl,
                            &entity.clone(),
                            &services_clone,
                            handle,
                            editor_id,
                            cx,
                        ) {
                            PopupActionOutcome::Handled => EditorAction::None,
                            PopupActionOutcome::NotPopup(action) => action,
                        };
                        execute_action(action, &services_clone, editor_id, cx);

                        // Local edit routes through the VM buffer — the write
                        // authority (buffer-ownership inversion).
                        // `apply_local_edit` mutates the authoritative buffer,
                        // and:
                        //   - cell mode: applies the delta through the CRDT;
                        //   - no-cell (SqlOnly) real block: stamps `write_seq`,
                        //     records it as the VM's `last_local_seq`, and
                        //     returns the `set_field("content")` intent the
                        //     adapter dispatches (its sole commit funnel) so
                        //     the typed text lands before the next transition;
                        //   - unchanged: returns `None`.
                        // A caret on a creation affordance births its block
                        // first (`ViewEventHandler::edit_target_id`), so the
                        // intent names the newborn, never the affordance.
                        // The write_seq stamp happens INSIDE `apply_local_edit`
                        // before this dispatch, so a fast CDC echo cannot race
                        // a not-yet-recorded seq.
                        // A genuine keystroke makes this editor the authority
                        // again, so an armed undo re-seed must never reach it.
                        if ctrl.lock().unwrap().buffer() != text {
                            services_clone.consume_authority_reseed(&row_uri_for_reseed);
                        }
                        // The buffer is VAULT SYNTAX, so the VM routes the
                        // write to `source_text` when the text is (or has
                        // stopped being) keyword-headed and to `content`
                        // otherwise. The adapter does not need to know which —
                        // both are plain fire-and-forget `set_field`s, and the
                        // store's parse is the only thing that reads a keyword.
                        if caret_probe() {
                            eprintln!(
                                "[probe typed] buffer {:?} -> input {:?}",
                                ctrl.lock().unwrap().buffer(),
                                text
                            );
                        }
                        match holon_frontend::editor_view_model::dispatch_text_change(
                            &mut ctrl.lock().unwrap(),
                            services_clone.as_ref(),
                            &text,
                        ) {
                            Ok(Some(sent)) => {
                                // The span ends when the next frame starts,
                                // before its draw.
                                let echo = tracing::info_span!(
                                    parent: &sent.key,
                                    "editor.local_echo_frame"
                                );
                                window.on_next_frame(move |_, _| drop(echo));
                                this.await_answer(sent.block, sent.answer, window, cx);
                            }
                            Ok(None) => {}
                            Err(e) => {
                                tracing::error!("apply_local_edit failed: {e}");
                            }
                        }

                        cx.notify();
                    }
                    _ => {}
                },
            )
            .detach();
        }

        // Letters of an input method emit no `InputEvent::Change` until they
        // are final, and they too make the person the author of the text.
        {
            let services = services.clone();
            let row_uri = row_uri.clone();
            let mut composed = None;
            cx.observe_in(&input, window, move |this, input, window, cx| {
                this.close_left_menu(window, cx);
                let input = input.read(cx);
                let now = input.ime_marked_range().map(|_| input.value());
                if now.is_some() && now != composed {
                    services.consume_authority_reseed(&row_uri);
                }
                composed = now;
            })
            .detach();
        }

        // Window focus follows the in-memory `focused_block` authority
        // (ADR 0010): grab window focus whenever focus becomes this row.
        // Editor focus is never read back from Turso, so a late SQL
        // re-emission can't steal focus. Handles focus arriving at an
        // already-mounted (cache-reused) editor; the synchronous first-mount
        // grab below covers the fast path. RAII-scoped to this EditorView.
        let row_uri_for_focus = row_uri.clone();
        let _focus_subscription =
            spawn_focus_binding(cx, services.clone(), controller.clone(), row_uri_for_focus);

        // ── CRDT-backed remote delta subscription ──────
        //
        // When the view model has an attached `Cell<String>`, seed the
        // diff baseline from its current text and subscribe to remote
        // deltas. Cursor preservation uses Loro's `Cursor` anchoring via
        // the VM's `anchor_cursor` / `resolve_cursor` pass-throughs.
        let cell_for_remote = controller.lock().unwrap().cell().cloned();
        let _remote_delta_subscription: Option<Task<()>> = cell_for_remote.map(|cell| {
            let mut stream = holon_frontend::render_epoch::hand_off(
                services.ui_watermark(),
                format!("editor remote deltas of {row_uri}"),
                cell.remote_deltas(),
            );
            cx.spawn(async move |this, cx| {
                use futures::StreamExt;
                // Each remote delta is a WAKEUP only. The payload is discarded
                // STRUCTURALLY — `stream.next().await.is_some()` never binds
                // the `TextDelta`, so its `ops` are unreachable and cannot be
                // applied even by accident. We converge absolutely to
                // `cell.current()` (the authority) instead of replaying the
                // delta. This structural discard is a STRONGER guarantee than a
                // runtime `debug_assert!(ops.is_empty())` (the Step-0
                // alternative): it holds in release builds and for EVERY
                // backing — including the SqlOnly wakeup-only `remote_deltas()`
                // derived from `signal()` (see `Cell::remote_deltas`), whose
                // empty-`ops` deltas carry no payload by construction.
                // Out-of-order / coalesced deltas therefore all land on the
                // same string, and the prior delta-replay sibling-flip (a stale
                // splice landing on the wrong block) is impossible.
                while stream.next().await.is_some() {
                    if this.upgrade().is_none() {
                        break;
                    }
                    cx.update(|cx| {
                        let Some(view) = this.upgrade() else {
                            return;
                        };
                        for window_handle in cx.windows() {
                            let _ = window_handle.update(cx, |_, window, cx| {
                                view.update(cx, |this, cx| {
                                    let input = this.input.clone();
                                    let (current, focused) = {
                                        let state = input.read(cx);
                                        (
                                            state.value().to_string(),
                                            state.focus_handle(cx).is_focused(window),
                                        )
                                    };
                                    // Focus/idle gate (mirrors the data path):
                                    // a focused, actively-typing editor keeps
                                    // its in-flight text; a focused-but-idle
                                    // editor — e.g. the just-focused merge
                                    // target after a join — DOES converge, and
                                    // that is how it receives the merged
                                    // content. `user_idle` := no unflushed
                                    // keystroke (VM buffer == InputState).
                                    let user_idle =
                                        this.controller.lock().unwrap().buffer() == current;
                                    if focused && !user_idle {
                                        return;
                                    }
                                    // Same apply-or-defer path as the row
                                    // subscription, behind the adapter-side IME
                                    // guard (Amendment 3). The structural
                                    // payload of the delta stays discarded
                                    // above.
                                    let row = this
                                        .row
                                        .as_ref()
                                        .expect("an editor with a live text cell has a row")
                                        .get_cloned();
                                    let (target, _) = this.surface_of(&row);
                                    let seq = this.controller.lock().unwrap().last_local_seq();
                                    this.converge_or_defer(
                                        "remote_delta",
                                        ConvergeDirective { target, seq },
                                        window,
                                        cx,
                                    );
                                });
                            });
                        }
                    });
                }
            })
        });

        // First-mount focus grab. The block_profile.yaml variant switch
        // ("editing" vs "default") mounts this editor only when
        // `is_focused == true`, so by the time we're constructed the
        // intended-focused block is already this one. The async focus
        // subscription is too slow for the PBT click-then-keystroke pipeline
        // (`SplitBlock` sends `home` immediately after focus matches), so
        // grab synchronously here when `focused_block` already matches. The
        // caret seed (split → 0, join → boundary, nav → placement) is applied
        // by the shared helper; with no armed seed, a genuinely fresh editor
        // has no meaningful caret and defaults to end-of-text. Keystrokes the
        // driver/user pressed before this mount cannot have landed in this
        // editor: blur-on-focus-leave releases the stale editor's window
        // focus, so pre-mount keys are dropped (and retried by the driver),
        // never consumed at the wrong caret — the end default cannot yank a
        // caret the user already placed, because no user interaction can have
        // reached a not-yet-mounted InputState.
        if services.focused_block().as_ref() == Some(&row_uri) {
            grab_focus_and_seed_caret(
                &input,
                window,
                cx,
                services.as_ref(),
                &controller,
                &row_uri,
                true,
            );
        }

        let mut view = Self {
            input,
            controller,
            row_id,
            services,
            nav,
            row: None,
            _row_subscription: None,
            field: field_for_subscription,
            bounds_registry,
            popup_scroll: ScrollHandle::new(),
            popup_scrolled_index: std::cell::Cell::new(None),
            _focus_subscription,
            _remote_delta_subscription,
            prev_focused: std::cell::Cell::new(false),
            focus_gen: std::cell::Cell::new(0),
        };
        if let Some(data) = data {
            view.bind_row(data, cx);
        }
        view
    }

    /// Follow the row cell of the node painted now. The builder calls it at
    /// each paint before anything else; the cell it follows already costs one
    /// comparison, and an equal row in another cell asks for no paint.
    pub fn bind_row(&mut self, row: ReadOnlyMutable<Arc<DataRow>>, cx: &mut Context<Self>) {
        let place = |cell: &ReadOnlyMutable<Arc<DataRow>>| std::ptr::from_ref(&*cell.lock_ref());
        if self.row.as_ref().map(place) == Some(place(&row)) {
            return;
        }
        let mut stream = holon_frontend::render_epoch::hand_off(
            self.services.ui_watermark(),
            format!("editor row of {}", self.row_id),
            row.signal_cloned().dedupe_cloned().to_stream(),
        );
        self.row = Some(row);
        self._row_subscription = Some(cx.spawn(async move |this, cx| {
            use futures::StreamExt;
            while let Some(row) = stream.next().await {
                let Some(view) = this.upgrade() else { break };
                cx.update(|cx| {
                    for window_handle in cx.windows() {
                        let _ = window_handle.update(cx, |_, window, cx| {
                            view.update(cx, |this, cx| {
                                this.follow_row("data_sync", &row, window, cx);
                            });
                        });
                    }
                });
            }
        }));
    }

    /// Soft-keyboard focus hooks, keeping `focus_gen` in lockstep with the
    /// generation claimed on gain so blur can prove it is not stale.
    pub fn note_focus_gained(&self) {
        self.focus_gen
            .set(crate::soft_keyboard::editor_focus_gained());
    }

    /// A gpui focus-out event reached this editor's input. Routed through
    /// `editor_blur_event`, which re-reads the authoritative window focus:
    /// gpui also emits this when the focused element merely dropped out of
    /// the rendered frame or the window went inactive.
    pub fn note_blur_event(&self, input: &gpui::Entity<InputState>, window: &Window, cx: &mut App) {
        let focus = input.read(cx).focus_handle(cx);
        crate::soft_keyboard::editor_blur_event(window, &focus, cx, self.focus_gen.get());
    }

    /// The soft-keyboard focus generation this editor last claimed (0 if never
    /// focused). Callers that hold a live `entity.read(cx)` borrow — which
    /// blocks the `&mut cx` that `editor_focus_lost` needs — read this and pass
    /// it to `crate::soft_keyboard::editor_focus_lost` directly.
    pub fn focus_gen(&self) -> u64 {
        self.focus_gen.get()
    }

    /// Render-path focus-edge detector. Returns `(just_focused, just_blurred)`
    /// — the false→true and true→false window-focus transitions since the last
    /// call. On iOS/Android the gpui focus-change events never reach the
    /// editor's `InputEvent::Focus`/`Blur` subscription, so this render-path
    /// edge is the *only* reliable focus signal on mobile; the soft-keyboard
    /// raise/hide is driven from it (see `editable_text` builder).
    pub fn focus_transition(&self, is_focused: bool) -> (bool, bool) {
        let prev = self.prev_focused.get();
        let just_focused = is_focused && !prev;
        let just_blurred = !is_focused && prev;
        self.prev_focused.set(is_focused);
        (just_focused, just_blurred)
    }

    /// Show a version of the row under the echo rule of the VM: a row older
    /// than the typed letters changes nothing, the next row carries them.
    fn follow_row(
        &mut self,
        source: &'static str,
        row: &DataRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (surface, write_seq) = self.surface_of(row);
        {
            let vm = self.controller.lock().unwrap();
            let decision = holon_frontend::echo::evaluate_data_sync_echo(
                vm.buffer(),
                &surface.text,
                write_seq,
                vm.last_local_seq(),
            );
            if matches!(
                decision,
                holon_frontend::echo::EchoDecision::DropStale
                    | holon_frontend::echo::EchoDecision::DropNoSeq
            ) {
                eprintln!(
                    "[probe follow_row] {source}: row {:?} write_seq {write_seq:?} dropped by                      {decision:?}, last_local_seq {}, buffer {:?}",
                    surface.text,
                    vm.last_local_seq(),
                    vm.buffer()
                );
            }
        }
        // Rows of one line come in write order; while own writes are on their
        // way `converge_to` holds rows back, so no row counts as older here.
        let directive = {
            let mut vm = self.controller.lock().unwrap();
            let own = vm.last_local_seq();
            vm.converge_from_data_sync(surface, Some(own))
        };
        if let Some(directive) = directive {
            self.converge_or_defer(source, directive, window, cx);
        }
    }

    /// Apply a convergence `ConvergeDirective` now, or defer it on the view
    /// model when an IME composition is in progress (`ime_marked_range()` is
    /// `Some`). A deferred directive is taken when the composition ends by
    /// `replay_pending_directive` (Amendment 3) — a converge that lands
    /// mid-composition must never overwrite the in-flight composed text, but it
    /// also must not be silently dropped, or the buffer stays stale until an
    /// unrelated later echo.
    fn converge_or_defer(
        &mut self,
        source: &'static str,
        directive: ConvergeDirective,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.input.read(cx).ime_marked_range().is_some() {
            self.controller
                .lock()
                .unwrap()
                .set_pending_directive(directive);
            return;
        }
        self.converge_to(source, &directive.target, window, cx);
    }

    /// The text of the input, once no IME composition is under way. A row that
    /// waited for that end becomes the text below it: the person's finished
    /// letters go where they would have gone had the row been shown before the
    /// first of them.
    fn replay_pending_directive(&mut self, window: &mut Window, cx: &mut Context<Self>) -> String {
        let input = self.input.clone();
        let (typed, cursor, composing) = {
            let state = input.read(cx);
            (
                state.value().to_string(),
                state.cursor(),
                state.ime_marked_range().is_some(),
            )
        };
        if composing {
            return typed;
        }
        let text = {
            let mut vm = self.controller.lock().unwrap();
            let Some(ConvergeDirective { target, seq }) = vm.take_pending_directive() else {
                return typed;
            };
            let text = typed_into(vm.buffer(), &typed, &target.text);
            vm.set_buffer_from_authority(&target, seq);
            text
        };
        if text != typed {
            input.update(cx, |state, cx| {
                state.set_value(&text, window, cx);
                state.set_cursor_offset(caret_after_converge(cursor, &typed, &text), cx);
            });
        }
        text
    }

    /// The single convergence entry point: set this editor's `InputState` to
    /// the surface of the bound row, absolutely and idempotently. No row bound
    /// (a snapshot editor): nothing to converge to.
    ///
    /// `source` names the caller (`"render_backstop"`, `"focus_reload"`,
    /// `"undo_reseed"`) on the `editor.converge_input` trace event.
    pub(crate) fn converge_input(
        &mut self,
        source: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(row) = self.row.as_ref().map(|row| row.get_cloned()) else {
            return;
        };
        let (target, _) = self.surface_of(&row);
        self.converge_to(source, &target, window, cx);
    }

    /// Wait for the answer of one sent write. After the last answer the line
    /// is read once, and shown if nothing was typed since.
    fn await_answer(
        &mut self,
        block: holon_api::EntityUri,
        answer: tokio::task::JoinHandle<anyhow::Result<holon_core::Delivery>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.spawn_in(window, async move |this, cx| {
            let answer = answer
                .await
                .expect("the write task of a key ran to its end");
            // A closed editor has nothing to show.
            let _ = this.update_in(cx, |this, window, cx| {
                if let Err(e) = &answer {
                    this.services.surface_op_failure("block", "set_field", e);
                }
                let ticket = this
                    .controller
                    .lock()
                    .unwrap()
                    .own_writes()
                    .answered(answer.is_ok());
                if let Some(ticket) = ticket {
                    this.read_line(block, ticket, window, cx);
                }
            });
        })
        .detach();
    }

    fn read_line(
        &mut self,
        block: holon_api::EntityUri,
        ticket: holon_frontend::own_writes::ReadTicket,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let query = self
            .services
            .query_engine()
            .expect("an editor that writes its line has a query engine");
        let read = self
            .services
            .runtime_handle()
            .spawn(async move { query.block_editor_source_of_authority(&block).await });
        cx.spawn_in(window, async move |this, cx| {
            let read = read.await.expect("the read of a line ran to its end");
            // A closed editor has nothing to show.
            let _ = this.update_in(cx, |this, window, cx| {
                let source = match read {
                    Ok(Some(source)) => source,
                    Ok(None) => return,
                    Err(e) => {
                        this.services.surface_op_failure("block", "read_line", &e);
                        return;
                    }
                };
                let seed = {
                    let mut vm = this.controller.lock().unwrap();
                    let seed = vm.project_authority(
                        source.content.as_deref().unwrap_or_default(),
                        &source.marks,
                        source.task_state.as_deref(),
                    );
                    let shown = vm.own_writes().read(ticket, &seed.text);
                    if caret_probe() {
                        eprintln!(
                            "[probe read] {:?}, shown {shown}, buffer {:?}",
                            seed.text,
                            vm.buffer()
                        );
                    }
                    if !shown {
                        return;
                    }
                    seed
                };
                this.converge_to(OWN_WRITE_READ, &seed, window, cx);
            });
        })
        .detach();
    }

    /// Close an open menu when the caret has left the command typed for it.
    fn close_left_menu(&mut self, window: &Window, cx: &mut Context<Self>) {
        let action = {
            let mut vm = self.controller.lock().unwrap();
            let input = self.input.read(cx);
            // A text that is not in the buffer yet still reports its change.
            if !vm.is_popup_active() || input.value().as_ref() != vm.buffer() {
                return;
            }
            let (text, cursor) = (input.value(), input.cursor());
            let (line_start, line_end) = line_bounds(&text, cursor);
            vm.on_caret_moved(&text[line_start..line_end], cursor - line_start)
        };
        apply_popup_action(
            action,
            &self.controller,
            &self.input,
            &self.services,
            window.window_handle(),
            self.input.entity_id(),
            cx,
        );
    }

    /// Set the caret that an operation armed for this row, once the editor
    /// shows the present row.
    pub(crate) fn seed_caret(
        &mut self,
        row: &holon_api::EntityUri,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        apply_caret_seed(
            &self.input,
            window,
            cx,
            self.services.as_ref(),
            &self.controller,
            row,
        );
    }

    /// The editable surface of ONE stored version of the block, with its write
    /// number: the org source its content and marks reconstruct, under the
    /// task-keyword projection. With a live text cell the text is the cell's,
    /// and the row's marks apply only while the row holds that same text.
    fn surface_of(&self, row: &DataRow) -> (SurfaceSeed, Option<i64>) {
        let stored = row
            .get(self.field.as_str())
            .and_then(|v| v.as_string())
            .unwrap_or("");
        let cell = self.controller.lock().unwrap().current_text();
        let (content, marks) = match cell {
            Some(cell) if cell != stored => (cell, Vec::new()),
            _ => (
                stored.to_string(),
                holon_frontend::link_segments::marks_of(row),
            ),
        };
        let task_state = row.get("task_state").and_then(|v| v.as_string());
        let surface = self
            .controller
            .lock()
            .unwrap()
            .project_authority(&content, &marks, task_state);
        (surface, row.get("write_seq").and_then(|v| v.as_i64()))
    }

    /// Set `InputState` to an editor-surface `seed` that a caller has already
    /// projected. Every row reaches the editor here, so here the editor's own
    /// writes keep a row out while they are on their way; undo, an order of
    /// the person, and the read after the last answer pass.
    pub(crate) fn converge_to(
        &mut self,
        source: &'static str,
        seed: &SurfaceSeed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if source != UNDO_RESEED {
            let vm = self.controller.lock().unwrap();
            let typed = vm.buffer();
            // The store cuts blanks at the ends; the person goes on typing
            // after them.
            if typed != seed.text
                && holon_api::content_canonical::canonicalize_stored_content(typed, false)
                    == seed.text
            {
                tracing::debug!(
                    target: "editor.converge_input",
                    source,
                    row_id = %self.row_id,
                    "the typed text without its end blanks: typed text kept"
                );
                return;
            }
        }
        if source != UNDO_RESEED && source != OWN_WRITE_READ {
            let verdict = self.controller.lock().unwrap().own_writes().row(&seed.text);
            if caret_probe() {
                eprintln!(
                    "[probe row] {source}: row {:?} -> {verdict:?}, buffer {:?}",
                    seed.text,
                    self.controller.lock().unwrap().buffer()
                );
            }
            if verdict != RowVerdict::Show {
                tracing::debug!(
                    target: "editor.converge_input",
                    source,
                    row_id = %self.row_id,
                    ?verdict,
                    "row while own writes are on their way: not shown"
                );
                return;
            }
        }
        let target = seed.text.clone();
        // Re-baseline the blur-commit change tracking to the authority we are
        // converging onto. `converge_input` is the single convergence entry
        // point and only fires at safe (non-mid-typing) points, so the buffer
        // is never a pending user edit here — it either already mirrors the
        // authority (early-return below) or is about to be re-seeded to it.
        // Without this, a re-seed leaves `original_value` at a stale
        // (mark-reconstructed) form and the NEXT blur diffs the re-seeded
        // (stripped) buffer as "changed", firing a spurious identical-content
        // `set_field("content")` that nulls live link marks and pollutes the
        // undo stack (BugFunnel 2026-07-13 defect (a)). Pure baseline update:
        // it dispatches nothing and does NOT advance `last_local_seq`.
        // Sync the VM buffer to the authority we are converging onto (the
        // write-authority buffer is also the self-echo sentinel: setting it
        // BEFORE `set_value` below makes the re-entrant Change a no-op, since
        // `apply_local_edit` sees `new_text == buffer`). Folds in the former
        // `rebaseline` — a pure baseline update that dispatches nothing and
        // does not advance the write-seq (passes the current high-water
        // unchanged).
        {
            let mut vm = self.controller.lock().unwrap();
            if caret_probe() {
                eprintln!(
                    "[probe converge] {source}: buffer {:?} -> {:?}",
                    vm.buffer(),
                    seed.text
                );
            }
            let seq = vm.last_local_seq();
            vm.set_buffer_from_authority(seed, seq);
        }
        let input = self.input.clone();
        let current = input.read(cx).value().to_string();
        if current == target {
            return; // idempotent — nothing to converge
        }
        tracing::debug!(
            target: "editor.converge_input",
            source,
            row_id = %self.row_id,
            "converge InputState to authority"
        );
        // Capture the pre-set caret (UTF-8 byte offset) and anchor it on the
        // authority before the absolute set — the fork's `set_value` forces the
        // caret to text-end. The Loro-anchor path (cells only) is the refined
        // restore: it tracks concurrent edits. Without a cell the caret follows
        // its letter from the old text into the new one.
        let prior_cursor = input.read(cx).cursor();
        let anchor = {
            let state = input.read(cx);
            let cursor_codepoint = state.text().offset_to_char_index(state.cursor());
            self.controller
                .lock()
                .unwrap()
                .anchor_cursor(cursor_codepoint, CursorBias::Left)
        };
        input.update(cx, |state, cx| {
            state.set_value(&target, window, cx);
        });
        let restored = anchor
            .as_ref()
            .and_then(|anchor| self.controller.lock().unwrap().resolve_cursor(anchor));
        // The Loro anchor resolves against the CELL text — the content column —
        // while the buffer holds the source projection, so an anchored offset
        // has to cross the same keyword prefix every other offset crosses.
        let anchor_prefix_chars = self
            .controller
            .lock()
            .unwrap()
            .current_text()
            .map(|cell| prepended_chars(&cell, &target))
            .unwrap_or(0);
        input.update(cx, |state, cx| {
            let byte_offset = match restored {
                Some(new_codepoint) => state
                    .text()
                    .char_index_to_offset(new_codepoint + anchor_prefix_chars),
                None if source == UNDO_RESEED => {
                    caret_after_own_replay(prior_cursor, &current, &target)
                }
                None => caret_after_converge(prior_cursor, &current, &target),
            };
            // `set_cursor_position` would also take the window focus.
            state.set_cursor_offset(byte_offset, cx);
        });
        // The VM buffer was already synced to `target` above, so the deferred
        // re-entrant Change sees `new_text == buffer` → `apply_local_edit`
        // returns an empty edit → no spurious write-back.
    }
}

/// Split at an Enter unless the last typed write of the line was refused: the
/// store then has not the typed text the caret was measured on. The split
/// carries the content it was measured on, so a store that cut its end
/// blanks can tell them from a stale caret.
fn split_on_enter(
    ctrl: &Mutex<EditorViewModel>,
    services: &Arc<dyn BuilderServices>,
    target_id: &str,
    live_text: &str,
    caret: StructuralCaret,
) -> anyhow::Result<()> {
    let typed = {
        let mut vm = ctrl.lock().unwrap();
        if vm.own_writes().refused() {
            anyhow::bail!("{target_id} is not split: its last typed change was refused");
        }
        vm.typed_content(live_text)?
    };
    let mut intent =
        structural_block_action(EditorKey::Enter, target_id, caret).expect("Enter is a split");
    intent
        .params
        .insert("typed".into(), holon_api::Value::String(typed));
    holon_frontend::editor_view_model::dispatch_structural_key(ctrl, services, live_text, intent);
    Ok(())
}

/// The edit that made `typed` out of `before`, made in `target`: the new
/// letters stand where a caret at their place in `before` stands in `target`,
/// and only letters of `before` go.
fn typed_into(before: &str, typed: &str, target: &str) -> String {
    let (mut at, mut gone, mut put) = (0, 0..0, String::new());
    for op in compute_text_delta(before, typed) {
        match op {
            TextOp::Delete {
                pos_codepoint,
                len_codepoint,
            } => (at, gone) = (pos_codepoint, pos_codepoint..pos_codepoint + len_codepoint),
            TextOp::Insert {
                pos_codepoint,
                text,
            } => (at, put) = (pos_codepoint, text),
        }
    }
    let place = before
        .char_indices()
        .nth(at)
        .map_or(before.len(), |(byte, _)| byte);
    let caret = caret_after_converge(place, before, target);
    let places = holon_loro::typed_splice::places(before, target);
    let kept = |from: usize, to: usize| -> String {
        target
            .char_indices()
            .enumerate()
            .filter(|(i, (byte, _))| {
                (from..to).contains(byte) && !places[gone.clone()].contains(&Some(*i))
            })
            .map(|(_, (_, c))| c)
            .collect()
    };
    format!("{}{put}{}", kept(0, caret), kept(caret, target.len()))
}

/// Where the caret at byte `prior` of `old` stands in `new`: at the same letter
/// when text came in or went at one place only, or of its word when the word is
/// still there. A changed word lies between the kept words and the unchanged
/// ends of the text: there the caret stands behind the same letter, else behind
/// the nearest letter to its left that is still there, else before the next one
/// to its right. Of several equal words or letters it is the one where the text
/// beside it fits best. When no letter of `old` is left there is nothing to
/// follow, and the byte offset is clamped.
fn caret_after_converge(prior: usize, old: &str, new: &str) -> usize {
    use holon_loro::typed_splice::places;
    let at = preserved_caret(prior, old);
    let start_letters = common(old.chars(), new.chars());
    let end_letters = common(old.chars().rev(), new.chars().rev());
    let start = bytes(old.chars().take(start_letters));
    let end = bytes(old.chars().rev().take(end_letters));
    let shifted = at + new.len();
    if end == old.len() {
        return shifted - old.len();
    }
    if start + end >= old.len().min(new.len()) {
        return match at {
            _ if at <= start => at,
            _ if at >= old.len() - end => shifted - old.len(),
            _ => start,
        };
    }
    // Where the caret is when one change between the unchanged ends is all.
    let ends = start_letters + end_letters;
    let (single, ends) = match at {
        _ if at <= start => (at..=at, ends),
        _ if at > old.len() - end => (shifted - old.len()..=shifted - old.len(), ends),
        _ => (start..=new.len() - end, 0),
    };
    let mut low = if at > start { start } else { 0 };
    let mut high = new.len() - if at > old.len() - end { 0 } else { end };
    let (from, to) = (words(old), words(new));
    let mut seen = std::collections::HashMap::new();
    let mut coded = |words: &[(usize, &str)]| -> String {
        let mut code = |word: &str| {
            let next = 0x1_0000 + seen.len() as u32;
            let code = *seen.entry(word.to_string()).or_insert(next);
            char::from_u32(code).expect("a text has fewer words than there are codes")
        };
        words.iter().map(|(_, word)| code(word)).collect()
    };
    let kept = places(&coded(&from), &coded(&to));
    let mut same_word = Vec::new();
    for (i, (start, word)) in from.iter().enumerate() {
        let there = kept[i].map(|place| to[place].0);
        if *start < at && at <= start + word.len() {
            // An equal word that another old word has is not the caret's.
            let free = |place: &usize| !kept.contains(&Some(*place)) || kept[i] == Some(*place);
            let equal = (0..to.len()).filter(|place| to[*place].1 == *word && free(place));
            same_word = equal.map(|place| to[place].0 + at - start).collect();
        } else if *start < at {
            low = low.max(there.map_or(0, |there| there + word.len()));
        } else {
            high = high.min(there.unwrap_or(high));
        }
    }
    let high = high.max(low);
    let (front, rest) = old.split_at(at);
    // How much text around a place is the text around the caret. The end of the
    // text counts as one more letter.
    let fit = |caret: &usize| {
        let (new_front, new_rest) = new.split_at(*caret);
        let left = common(front.chars().rev(), new_front.chars().rev());
        let right = common(rest.chars().chain(['\n']), new_rest.chars().chain(['\n']));
        let ends = if single.contains(caret) { ends } else { 0 };
        (left > 0).then_some(ends.max(left + right))
    };
    let best = |carets: Vec<usize>| {
        let nearer = |caret: &usize| std::cmp::Reverse(caret.abs_diff(at));
        let fitting = carets.into_iter().filter(|caret| fit(caret).is_some());
        fitting.max_by_key(|caret| (fit(caret), single.contains(caret), nearer(caret)))
    };
    let between = (low + 1..=high).filter(|caret| new.is_char_boundary(*caret));
    if let Some(caret) = best(same_word).or_else(|| best(between.collect())) {
        return caret;
    }
    let letters = places(old, new);
    let chars = front.chars().count();
    let behind_left = letters[..chars].iter().flatten().next_back().map(|i| i + 1);
    let before_right = letters[chars..].iter().flatten().next().copied();
    match behind_left.or(before_right) {
        Some(letters) => bytes(new.chars().take(letters)).clamp(low, high),
        None => preserved_caret(prior, new),
    }
}

fn bytes(letters: impl Iterator<Item = char>) -> usize {
    letters.map(char::len_utf8).sum()
}

/// How many letters both texts start with.
fn common(a: impl Iterator<Item = char>, b: impl Iterator<Item = char>) -> usize {
    a.zip(b).take_while(|(a, b)| a == b).count()
}

/// The words of `text`, each with the byte where it starts.
fn words(text: &str) -> Vec<(usize, &str)> {
    let mut words: Vec<(usize, &str)> = Vec::new();
    for (start, c) in text.char_indices().filter(|(_, c)| c.is_alphanumeric()) {
        let end = start + c.len_utf8();
        match words.last_mut() {
            Some((first, word)) if *first + word.len() == start => *word = &text[*first..end],
            _ => words.push((start, &text[start..end])),
        }
    }
    words
}

/// Carry a caret across a piece of the person's own undo or redo: it stays
/// before the text that followed it, so the next key lands behind letters that
/// came back. When the piece changed that text, the caret stays with the text
/// in front of it.
fn caret_after_own_replay(prior: usize, old: &str, new: &str) -> usize {
    let behind = &old[prior..];
    if new.ends_with(behind) {
        return new.len() - behind.len();
    }
    let unchanged = old
        .bytes()
        .zip(new.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    preserved_caret(prior.min(unchanged), new)
}

/// How many CHARACTERS `new` prepends to `old`, `0` when it does not simply
/// prepend. Codepoints, not bytes: the Loro anchor speaks codepoint indices.
fn prepended_chars(old: &str, new: &str) -> usize {
    if new.len() > old.len() && new.ends_with(old) {
        return new.chars().count() - old.chars().count();
    }
    0
}

/// `old_offset` capped at the end of `new_text` and at a char boundary.
fn preserved_caret(old_offset: usize, new_text: &str) -> usize {
    let mut offset = old_offset.min(new_text.len());
    while !new_text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

/// Bind this editor's window focus to the in-memory `focused_block` signal:
/// whenever focus becomes `row`, grab window focus and seed the caret. This is
/// the single place the signal→`window.focus` bridge lives — gpui has no
/// declarative focus binding, so the spawn is irreducible, but it is contained
/// here. Returns `None` when there is no focus authority (headless/stub
/// services). The returned `Task` is RAII-scoped to the storing `EditorView`
/// and cancels on drop, so there is no manual unsubscribe.
fn spawn_focus_binding(
    cx: &mut Context<EditorView>,
    services: Arc<dyn BuilderServices>,
    controller: Arc<Mutex<EditorViewModel>>,
    row: holon_api::EntityUri,
) -> Option<Task<()>> {
    use futures_signals::signal::SignalExt;
    let focus_mutable = services.focused_block_mutable()?;
    // Reduce the focus signal to a deduped "am I focused?" boolean so the
    // effect only fires when focus actually arrives at (or leaves) this row —
    // never on unrelated focus churn, and never mid-typing.
    let row_for_signal = row.clone();
    let is_focused = focus_mutable
        .signal_cloned()
        .map(move |f| f.as_ref() == Some(&row_for_signal))
        .dedupe();
    Some(cx.spawn(async move |this, cx| {
        use futures::StreamExt;
        let mut stream = is_focused.to_stream();
        while let Some(focused) = stream.next().await {
            if this.upgrade().is_none() {
                break;
            }
            cx.update(|cx| {
                let Some(view) = this.upgrade() else {
                    return;
                };
                let input = view.read(cx).input.clone();
                if !focused {
                    // The focus authority left this editor: commit its
                    // user-authored pending text NOW. gpui's on_blur event
                    // only fires reliably when the window is key/active — in
                    // a non-key window pending SqlOnly text otherwise stays
                    // uncommitted indefinitely (activation-dependent data
                    // loss, 2026-06-11). The authority move is the
                    // deterministic commit boundary; the gpui blur event is
                    // just a hint (docs/Architecture/UI.md). Idempotent with
                    // the on_blur path: whichever runs first re-baselines,
                    // the second sees no pending change.
                    let live_text = input.read(cx).value().to_string();
                    let ctrl = view.read(cx).controller.clone();
                    let commit = ctrl.lock().unwrap().pending_commit_intent(&live_text);
                    if let Some(commit) = commit {
                        // ALLOW(admit-in-spawn): a focus change is the event
                        // that commits pending text, so the commit is admitted
                        // when it arrives.
                        services.dispatch_intent(commit);
                    }
                }
                for window_handle in cx.windows() {
                    let _ = window_handle.update(cx, |_, window, cx| {
                        let has_focus = input.read(cx).focus_handle(cx).is_focused(window);
                        if focused && !has_focus {
                            // The next paint reads the present row before it
                            // sets the caret of an armed seed: this editor may
                            // show the text it had when it was last painted.
                            view.read(cx).prev_focused.set(false);
                            crate::focus_line_editor(&input.read(cx).focus_handle(cx), window, cx);
                        } else if focused {
                            // Fires on every focus arrival, including after the
                            // user/driver already positioned the caret —
                            // applies only an armed seed, never resets an
                            // unseeded caret.
                            grab_focus_and_seed_caret(
                                &input,
                                window,
                                cx,
                                services.as_ref(),
                                &controller,
                                &row,
                                false,
                            );
                        } else if blur_on_focus_leave() && has_focus {
                            // The authority moved away (split/join op response,
                            // navigation) but this editor still holds WINDOW
                            // focus — the new block's editor may not have
                            // mounted yet, so its grab can't have happened. A
                            // keystroke landing in this gap would be consumed
                            // by the stale editor and mutate the WRONG block
                            // (the zombie-editor race). Releasing focus now
                            // means such a keystroke is dropped, not
                            // misdelivered; the new editor's first-mount grab /
                            // focus binding picks focus up.
                            //
                            window.blur(cx);
                        }
                    });
                }
            });
        }
    }))
}

/// Blur the window when the focus authority leaves a still-window-focused
/// editor (the zombie-editor fix; see the call site in
/// [`spawn_focus_binding`]). Default ON; `HOLON_GPUI_BLUR_ON_FOCUS_LEAVE=0`
/// is the kill-switch (used to A/B the behavior under PBT — the 2026-06-10
/// causality test showed the PBT gate failures occur identically with it
/// off, exonerating this fix).
fn blur_on_focus_leave() -> bool {
    static FLAG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FLAG.get_or_init(|| std::env::var("HOLON_GPUI_BLUR_ON_FOCUS_LEAVE").as_deref() != Ok("0"))
}

/// `HOLON_GPUI_CARET_PROBE=1` logs every caret-seed decision (armed seed vs
/// end-default vs leave-alone) with the editor text and window activation
/// state — the discriminator for split-at-wrong-position divergences.
fn caret_probe() -> bool {
    static FLAG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FLAG.get_or_init(|| std::env::var("HOLON_GPUI_CARET_PROBE").as_deref() == Ok("1"))
}

/// The block a structural key acts on for the editor mounted on `row_id`.
///
/// When this row IS the caret, resolve through the birth chokepoint: the caret
/// may sit on a creation affordance, which has to become a real block before a
/// structural op can name it. Otherwise the capture fired on an editor that
/// does not hold the caret, and the row is its own target.
///
/// `None` means the caret could not be resolved, or the write tier refused
/// birthing it — the caller must not dispatch.
fn structural_target(services: &Arc<dyn BuilderServices>, row_id: &str) -> Option<String> {
    if services
        .focused_block()
        .is_none_or(|caret| caret.as_str() != row_id)
    {
        return Some(row_id.to_string());
    }
    use holon_frontend::creation_slot::EditTarget;
    match services.caret_block_for_edit() {
        Ok(EditTarget::Unfocused) => Some(row_id.to_string()),
        Ok(EditTarget::Block(u)) => Some(u.as_str().to_string()),
        Ok(EditTarget::Refused(_)) => None,
        Err(e) => {
            tracing::error!(error = %e, row = %row_id, "structural key: cannot resolve the caret");
            None
        }
    }
}

/// Grab window keyboard focus for `input` (if it doesn't already own it) and
/// place the caret at the pending seed offset armed for `row`.
///
/// An explicitly armed seed (split → 0, join → boundary, nav → placement)
/// always wins. With no seed, the caret's owner depends on the caller:
///
/// - `default_caret_to_end = true` — the synchronous first-mount grab. A
///   genuinely fresh editor has no meaningful caret, so default end-of-text
///   (matches the PBT ref's `model_chord_click_focus` and the headless mirror's
///   `seed_for_click`). Pre-mount keystrokes can't have placed a caret here:
///   blur-on-focus-leave drops them and the driver retries, so nothing
///   user-placed exists to be yanked.
/// - `default_caret_to_end = false` — the async focus subscription, which
///   re-fires on every focus arrival, *after* `home`+arrow keys may already
///   have moved the caret. An end-default there yanked the caret back to the
///   end, so `Enter` split at the end (source kept its full content, new block
///   empty — the SplitBlock-at-wrong-position bug). Leave an unseeded caret
///   alone.
///
/// `peek_caret_seed` is non-destructive, but this fn CONSUMES the seed after
/// applying it (see the tail). The seed is single-use: whichever of the sync
/// first-mount grab or the async focus-subscription runs first applies it and
/// clears it; the other sees no seed and leaves the placed caret alone. This is
/// what stops a later user click from re-applying a stale split/join offset.
fn grab_focus_and_seed_caret(
    input: &Entity<InputState>,
    window: &mut Window,
    cx: &mut App,
    services: &dyn BuilderServices,
    controller: &Arc<Mutex<EditorViewModel>>,
    row: &holon_api::EntityUri,
    default_caret_to_end: bool,
) {
    crate::focus_line_editor(&input.read(cx).focus_handle(cx), window, cx);
    let seeded = apply_caret_seed(input, window, cx, services, controller, row);
    if !seeded && default_caret_to_end {
        input.update(cx, |state, cx| {
            let end = state.text().len();
            state.set_cursor_offset(end, cx);
        });
    }
}

/// Set the caret that a split, a join or a navigation armed for `row`, in the
/// text the editor shows now. Returns whether there was one.
fn apply_caret_seed(
    input: &Entity<InputState>,
    window: &mut Window,
    cx: &mut App,
    services: &dyn BuilderServices,
    controller: &Arc<Mutex<EditorViewModel>>,
    row: &holon_api::EntityUri,
) -> bool {
    // The seed arrives in CONTENT coordinates (`join_block` reports the merge
    // boundary, `split_block` reports 0) while this buffer holds the SURFACE,
    // so it crosses the keyword prefix on any tasked target (task #93).
    let seed = services.peek_caret_seed(row).and_then(|offset| {
        match controller.lock().unwrap().content_offset_to_surface(offset) {
            Ok(surface) => Some(surface),
            // The seed was armed against content this buffer no longer shows.
            // Leaving the caret where it is beats placing it somewhere the op
            // did not ask for, but it is a divergence, not a normal path.
            Err(e) => {
                tracing::error!(
                    target: "editor.caret_seed",
                    block = %row,
                    "caret seed {offset} dropped: {e}"
                );
                None
            }
        }
    });
    input.update(cx, |state, cx| {
        if caret_probe() {
            eprintln!(
                "[caret-seed] row={row} seed={seed:?} text={:?} window_active={}",
                state.text().to_string(),
                window.is_window_active(),
            );
        }
        if let Some(offset) = seed {
            state.set_cursor_offset(offset, cx);
        }
    });
    // Single-use: once applied, drop the seed so a LATER user click on this
    // same block derives its caret from the click position, not the stale
    // op-follow-up offset. Without this the split/join seed lingered in
    // `pending_caret_seed` (aged only by a focus MOVE to a different block) and
    // a re-click after a "failed click elsewhere" re-applied it, yanking the
    // caret to 0 → typing prepended (BugFunnel 2026-07-11 row 80). Consuming
    // here (not in the non-destructive `peek`) keeps the sync first-mount grab
    // and the async focus-subscription idempotent: whichever runs first applies
    // and clears; the other sees no seed and leaves the placed caret alone.
    if seed.is_some() {
        services.consume_caret_seed(row);
    }
    seed.is_some()
}

impl EditorView {
    pub fn row_id(&self) -> &str {
        &self.row_id
    }

    pub fn input_entity(&self) -> &Entity<InputState> {
        &self.input
    }

    /// Whether this editor has an attached content `Cell` (the stable-identity
    /// authority). Delegates to the same `EditorViewModel::has_cell()` the
    /// per-keystroke `InputEvent::Change` handler gates on, so "cell-attached"
    /// has exactly ONE definition across the write path and the render
    /// backstop gate.
    pub fn has_cell(&self) -> bool {
        self.controller.lock().unwrap().has_cell()
    }

    /// Whether a popup overlay is open right now. Read from the controller, not
    /// from painted bounds: the bounds registry holds the LAST frame that
    /// recorded rows, so a closed menu still reads as open until something
    /// forces a repaint.
    pub fn is_popup_active(&self) -> bool {
        self.controller.lock().unwrap().is_popup_active()
    }
}

impl Render for EditorView {
    #[tracing::instrument(
        level = "trace",
        skip_all,
        name = "frontend.render",
        fields(component = "editor")
    )]
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let editor_entity_id = self.input.entity_id();
        let window_handle = window.window_handle();
        let focus = self.input.read(cx).focus_handle(cx);
        if focus.is_focused(window) {
            crate::line_has_focus(&focus, window, cx);
        }
        // Everything a popup row's mouse handler needs to run its command
        // through the same path the Enter key uses.
        let click_target = PopupClickTarget {
            controller: self.controller.clone(),
            input: self.input.clone(),
            services: self.services.clone(),
            window_handle,
            editor_entity_id,
        };
        let popup_overlay = {
            let ctrl = self.controller.lock().unwrap();
            let max_h = popup_max_height_px(window.viewport_size().height.into());
            match ctrl.popup_state() {
                Some(s) => {
                    // Drive `scroll_to_item` ONLY on the frame the keyboard
                    // selection actually moved. Doing it every render re-snaps
                    // the viewport to the selected row on unrelated notifies
                    // and eats the user's mouse-wheel scroll (the "no scroll"
                    // cap).
                    let scroll_to_selection = popup_should_scroll_to_selection(
                        self.popup_scrolled_index.get(),
                        s.selected_index,
                    );
                    self.popup_scrolled_index.set(Some(s.selected_index));
                    Some(render_popup(
                        &s,
                        &self.bounds_registry,
                        &self.popup_scroll,
                        max_h,
                        scroll_to_selection,
                        &click_target,
                        cx,
                    ))
                }
                None => {
                    // Popup closed — forget the scrolled row so the next open
                    // starts at the top instead of a stale mid-list offset.
                    self.popup_scrolled_index.set(None);
                    None
                }
            }
        };

        let _editor_entity = cx.entity();

        div()
            .w_full()
            .relative()
            .capture_action({
                let ctrl = self.controller.clone();
                move |_: &MoveUp, _window, cx: &mut App| {
                    let action = ctrl.lock().unwrap().on_key(EditorKey::Up);
                    if !matches!(action, EditorAction::Propagate | EditorAction::None) {
                        cx.stop_propagation();
                        cx.notify(editor_entity_id);
                    }
                }
            })
            .capture_action({
                let ctrl = self.controller.clone();
                move |_: &MoveDown, _window, cx: &mut App| {
                    let action = ctrl.lock().unwrap().on_key(EditorKey::Down);
                    if !matches!(action, EditorAction::Propagate | EditorAction::None) {
                        cx.stop_propagation();
                        cx.notify(editor_entity_id);
                    }
                }
            })
            .capture_action({
                let ctrl = self.controller.clone();
                let input = self.input.clone();
                let services = self.services.clone();
                let row_id = self.row_id.clone();
                move |enter: &Enter, window, cx: &mut App| {
                    // Two layered guards keep Enter on a Page-level editor
                    // from acting on behalf of a focused child:
                    //   1. only the editor whose own InputState owns keyboard
                    //      focus runs the capture body, and
                    //   2. the operation targets `services.focused_block()`
                    //      (UiState's notion of focus), not this editor's own
                    //      `row_id` — so even if the capture fires on a
                    //      shared/ancestor editor, the split lands on the
                    //      logically focused leaf.
                    if !input.read(cx).focus_handle(cx).is_focused(window) {
                        if caret_probe() {
                            eprintln!("[enter probe] {row_id}: its input has no focus");
                        }
                        return;
                    }
                    // Births the caret's creation affordance if that is where
                    // the caret sits, so Enter in an empty destination splits a
                    // real block instead of an id nothing answers to.
                    let target_id = match services.caret_block_for_edit() {
                        Ok(holon_frontend::creation_slot::EditTarget::Unfocused) => row_id.clone(),
                        Ok(holon_frontend::creation_slot::EditTarget::Block(u)) => {
                            u.as_str().to_string()
                        }
                        // Already disclosed; there is no block to split.
                        Ok(holon_frontend::creation_slot::EditTarget::Refused(refusal)) => {
                            if caret_probe() {
                                eprintln!("[enter probe] {row_id}: no block to split: {refusal:?}");
                            }
                            return;
                        }
                        Err(e) => {
                            tracing::error!(error = %e, "Enter: cannot resolve the caret's block");
                            return;
                        }
                    };
                    // Cmd+Enter → cycle_task_state. `enter`, `shift-enter` and
                    // `secondary-enter` all resolve to this one action, so the
                    // chord is discriminated by the action's own `secondary`
                    // flag — the modifier GPUI parsed off THIS keystroke.
                    // `window.modifiers()` is ambient state maintained by
                    // separate ModifiersChanged events and does not describe
                    // the key that got us here.
                    //
                    // RESIDUAL for a platform lane: GPUI's `secondary` is cmd
                    // on macOS and ctrl elsewhere, while the structural
                    // registry publishes this chord as Cmd+Enter on every
                    // platform. On Linux/Windows ctrl+enter therefore cycles
                    // while the advertised chord does not.
                    if enter.secondary {
                        let mut params = std::collections::HashMap::new();
                        params.insert("id".into(), holon_api::Value::String(target_id.clone()));
                        services.dispatch_intent(holon_frontend::operations::OperationIntent::new(
                            "block".into(),
                            "cycle_task_state".into(),
                            params,
                        ));
                        cx.stop_propagation();
                        return;
                    }
                    let action = ctrl.lock().unwrap().on_key(EditorKey::Enter);
                    let action = match apply_popup_action(
                        action,
                        &ctrl,
                        &input,
                        &services,
                        window_handle,
                        editor_entity_id,
                        cx,
                    ) {
                        PopupActionOutcome::Handled => {
                            if caret_probe() {
                                eprintln!("[enter probe] {target_id}: a popup took the Enter");
                            }
                            cx.stop_propagation();
                            return;
                        }
                        PopupActionOutcome::NotPopup(action) => action,
                    };
                    if caret_probe() {
                        eprintln!(
                            "[enter probe] {target_id}: split asked: {}",
                            matches!(action, EditorAction::None)
                        );
                    }
                    match action {
                        EditorAction::None => {
                            // No popup active → split the block at the cursor.
                            // We can't rely on Enter bubbling to lib.rs's chord
                            // resolver: gpui-component's InputState consumes
                            // Enter for multi-line newline insertion (auto_grow
                            // sets max_rows > 1, making is_multi_line() true),
                            // so the bubble-phase on_action never fires. The
                            // Enter→split decision is shared with the headless
                            // test mirror via `structural_block_action`.
                            let cursor_byte = input.read(cx).cursor();
                            let live_text = input.read(cx).value().to_string();
                            if caret_probe() {
                                eprintln!(
                                    "[split-dispatch] target={target_id} cursor={cursor_byte} \
                                     editor_text={live_text:?}"
                                );
                            }
                            // The caret is measured on the vault syntax the
                            // widget shows; the split cuts the content column
                            // under it. Crossing that seam is the VM's job and
                            // it can REFUSE — a caret that does not land on the
                            // buffer it was measured on is a routing bug, and
                            // splitting somewhere else would silently rewrite
                            // the user's text.
                            let caret = match ctrl
                                .lock()
                                .unwrap()
                                .structural_caret(&live_text, cursor_byte)
                            {
                                Ok(caret) => caret,
                                Err(e) => {
                                    tracing::error!(
                                        target: "editor.split",
                                        block = %target_id,
                                        "Enter dropped: {e}"
                                    );
                                    cx.stop_propagation();
                                    return;
                                }
                            };
                            let split =
                                split_on_enter(&ctrl, &services, &target_id, &live_text, caret);
                            if caret_probe() {
                                eprintln!("[enter probe] {target_id}: split sent: {split:?}");
                            }
                            if let Err(e) = split {
                                services.surface_op_failure("block", "split_block", &e);
                            }
                            cx.stop_propagation();
                        }
                        EditorAction::Propagate => {
                            cx.propagate();
                        }
                        // `apply_popup_action` hands back only `None` and
                        // `Propagate`; every popup outcome was applied there.
                        _ => cx.propagate(),
                    }
                }
            })
            .capture_action({
                let ctrl = self.controller.clone();
                let input = self.input.clone();
                let services = self.services.clone();
                move |_: &Escape, _window, cx: &mut App| {
                    let action = ctrl.lock().unwrap().on_key(EditorKey::Escape);
                    // Escape out of a picker phase carries the command text
                    // back into the block, so it needs the same text surgery
                    // the other popup outcomes do.
                    if let PopupActionOutcome::NotPopup(action) = apply_popup_action(
                        action,
                        &ctrl,
                        &input,
                        &services,
                        window_handle,
                        editor_entity_id,
                        cx,
                    ) {
                        if !matches!(action, EditorAction::Propagate | EditorAction::None) {
                            cx.stop_propagation();
                            cx.notify(editor_entity_id);
                        }
                    } else {
                        // The Escape cancelled a picker phase; it is spent.
                        cx.stop_propagation();
                    }
                }
            })
            // A layer came over the page: the popup goes as with Escape.
            .on_action({
                let ctrl = self.controller.clone();
                let input = self.input.clone();
                let services = self.services.clone();
                move |_: &crate::CloseLinePopup, _window, cx: &mut App| {
                    let action = ctrl.lock().unwrap().on_key(EditorKey::Escape);
                    let _ = apply_popup_action(
                        action,
                        &ctrl,
                        &input,
                        &services,
                        window_handle,
                        editor_entity_id,
                        cx,
                    );
                    cx.notify(editor_entity_id);
                }
            })
            // Intercept Backspace at cursor position 0 → join_block.
            // Anywhere else (cursor > 0), let `InputState` consume it for
            // its normal char-delete. The chord pipeline can't decide
            // this — only the live editor knows the cursor offset — so
            // GPUI dispatches the intent directly here, mirroring the
            // Enter → split_block pattern below.
            .capture_action({
                let services = self.services.clone();
                let row_id = self.row_id.clone();
                let input = self.input.clone();
                let ctrl = self.controller.clone();
                move |_: &Backspace, _window, cx: &mut App| {
                    let cursor_byte = input.read(cx).cursor();
                    // A picker phase whose command text is hidden owns the
                    // backspace at its anchor: it cancels the phase and puts
                    // the text back. Letting the delete run first would eat
                    // into the very region the anchor addresses, which is how a
                    // hide-time offset ends up indexing past the end of the
                    // buffer.
                    let text = input.read(cx).value().to_string();
                    let (line_start, line_end) = line_bounds(&text, cursor_byte);
                    let cancel = ctrl.lock().unwrap().cancel_hidden_phase_at_anchor(
                        &text[line_start..line_end],
                        cursor_byte - line_start,
                    );
                    if let Some(action) = cancel {
                        apply_popup_action(
                            action,
                            &ctrl,
                            &input,
                            &services,
                            window_handle,
                            editor_entity_id,
                            cx,
                        );
                        cx.stop_propagation();
                        return;
                    }
                    if cursor_byte != 0 {
                        // Not at start — let InputState handle char delete.
                        return;
                    }
                    // Backspace-at-0 → join. Decision shared with the headless
                    // mirror via `structural_block_action`.
                    let Some(target_id) = structural_target(&services, &row_id) else {
                        cx.stop_propagation();
                        return;
                    };
                    if let Some(intent) = structural_block_action(
                        EditorKey::Backspace,
                        &target_id,
                        StructuralCaret::on_plain_text(0),
                    ) {
                        let live_text = input.read(cx).value().to_string();
                        holon_frontend::editor_view_model::dispatch_structural_key(
                            &ctrl, &services, &live_text, intent,
                        );
                    }
                    cx.stop_propagation();
                }
            })
            // Intercept Tab/Shift+Tab before InputState consumes them for
            // tab-character insertion. Dispatch indent/outdent directly,
            // matching the Enter → split_block pattern above.
            .capture_action({
                let services = self.services.clone();
                let row_id = self.row_id.clone();
                let input = self.input.clone();
                let ctrl = self.controller.clone();
                move |_: &IndentInline, _window, cx: &mut App| {
                    let Some(target_id) = structural_target(&services, &row_id) else {
                        cx.stop_propagation();
                        return;
                    };
                    if let Some(intent) = structural_block_action(
                        EditorKey::Tab,
                        &target_id,
                        StructuralCaret::on_plain_text(0),
                    ) {
                        let live_text = input.read(cx).value().to_string();
                        holon_frontend::editor_view_model::dispatch_structural_key(
                            &ctrl, &services, &live_text, intent,
                        );
                    }
                    cx.stop_propagation();
                }
            })
            .capture_action({
                let services = self.services.clone();
                let row_id = self.row_id.clone();
                let input = self.input.clone();
                let ctrl = self.controller.clone();
                move |_: &OutdentInline, _window, cx: &mut App| {
                    let Some(target_id) = structural_target(&services, &row_id) else {
                        cx.stop_propagation();
                        return;
                    };
                    if let Some(intent) = structural_block_action(
                        EditorKey::BackTab,
                        &target_id,
                        StructuralCaret::on_plain_text(0),
                    ) {
                        let live_text = input.read(cx).value().to_string();
                        // ADR 0028 D1: outdent of a direct page child is
                        // REJECTED by the op engine (it would escape the page
                        // container). Route through the awaitable path — same
                        // as the slash-menu ops (commit abfbed92) — so the
                        // rejection surfaces as a visible CommandFailed toast,
                        // not just a `tracing::error!`. Commit any pending text
                        // edit FIRST (structural commit point), then dispatch
                        // outdent and await its result.
                        let commit = ctrl.lock().unwrap().chord_commit_intent(&live_text);
                        let commit = commit.map(|c| services.dispatch_intent_awaitable(c));
                        let outdent = services.dispatch_intent_awaitable(intent);
                        let rt = services.runtime_handle();
                        let owed = services
                            .ui_watermark()
                            .map(|w| w.register_check("outdent result", || true));
                        cx.spawn(async move |cx| {
                            let _owed = owed;
                            let (tx, rx) = tokio::sync::oneshot::channel::<Option<String>>();
                            rt.spawn(async move {
                                if let Some(commit) = commit {
                                    let _ = commit.await;
                                }
                                let outcome = outdent.await.err().map(|e| format!("{e:#}"));
                                let _ = tx.send(outcome);
                            });
                            if let Ok(Some(detail)) = rx.await {
                                let _ = cx.update_window(window_handle, |_, _window, cx| {
                                    crate::share_ui::DegradedToastSink::push(
                                        crate::share_ui::DegradedToast {
                                            kind: crate::share_ui::ToastKind::Local(
                                                crate::share_ui::LocalToastKind::CommandFailed,
                                            ),
                                            subject: "command".into(),
                                            detail: detail.into(),
                                            condition: None,
                                            refusals: None,
                                            question: None,
                                        },
                                        cx,
                                    );
                                });
                            }
                        })
                        .detach();
                    }
                    cx.stop_propagation();
                }
            })
            .capture_action({
                let services = self.services.clone();
                let row_id = self.row_id.clone();
                let input = self.input.clone();
                let ctrl = self.controller.clone();
                move |_: &crate::TurnIntoPage, _window, cx: &mut App| {
                    // Same op the slash-menu "Turn into page" entry runs
                    // (`execute_operation` with the `convert_block_to_page`
                    // descriptor). The descriptor maps `id -> target`; here we
                    // supply `target` directly (the focused block id). Commit
                    // any pending edit first (structural commit point) so the
                    // planner reads up-to-date content.
                    let mut params = std::collections::HashMap::new();
                    params.insert(
                        "target".to_string(),
                        holon_api::Value::String(row_id.clone()),
                    );
                    let intent = holon_frontend::operations::OperationIntent::new(
                        holon_api::EntityName::new("block"),
                        "convert_block_to_page".to_string(),
                        params,
                    );
                    // Registry name for the chord, beside the intent it
                    // causes: a reply matching on `turn_into_page` would
                    // otherwise see only `convert_block_to_page` and call the
                    // press a different action. Settled Ok because dispatching
                    // IS this handler's job — the intent's own journal entry
                    // carries the operation's outcome.
                    if let Some(journal) = services.dispatch_journal() {
                        let seq = journal.record_window_action("turn_into_page");
                        journal.settle(seq, Ok(()));
                    }
                    let live_text = input.read(cx).value().to_string();
                    holon_frontend::editor_view_model::dispatch_structural_key(
                        &ctrl, &services, &live_text, intent,
                    );
                    cx.stop_propagation();
                }
            })
            .capture_action({
                let services = self.services.clone();
                let row_id = self.row_id.clone();
                move |_: &Paste, _window, cx: &mut App| {
                    if let Some(clipboard) = cx.read_from_clipboard() {
                        for entry in clipboard.entries() {
                            if let ClipboardEntry::Image(image) = entry {
                                let ext = match image.format {
                                    ImageFormat::Png => "png",
                                    ImageFormat::Jpeg => "jpeg",
                                    ImageFormat::Gif => "gif",
                                    ImageFormat::Webp => "webp",
                                    ImageFormat::Svg => "svg",
                                    ImageFormat::Bmp => "bmp",
                                    ImageFormat::Tiff => "tiff",
                                    ImageFormat::Ico => "ico",
                                    ImageFormat::Pnm => "pnm",
                                };
                                match save_clipboard_image(&image.bytes, ext) {
                                    Ok(relative_path) => {
                                        let new_id = holon_api::EntityUri::block_random();
                                        let mut params = std::collections::HashMap::new();
                                        params.insert(
                                            "id".into(),
                                            holon_api::Value::String(new_id.to_string()),
                                        );
                                        params.insert(
                                            "content".into(),
                                            holon_api::Value::String(relative_path),
                                        );
                                        params.insert(
                                            "content_type".into(),
                                            holon_api::Value::String("image".into()),
                                        );
                                        params.insert(
                                            "after".into(),
                                            holon_api::Value::String(row_id.clone()),
                                        );
                                        services.dispatch_intent(
                                            holon_frontend::operations::OperationIntent::new(
                                                "block".into(),
                                                "create".into(),
                                                params,
                                            ),
                                        );
                                    }
                                    Err(e) => {
                                        tracing::error!("Failed to save pasted image: {e}");
                                    }
                                }
                                cx.stop_propagation();
                                return;
                            }
                        }
                    }
                }
            })
            // Cross-block navigation. InputState consumes MoveUp/MoveDown for
            // cursor movement; at the top/bottom boundary it `cx.propagate()`s
            // them. The bubble-phase handlers below catch that boundary
            // bubble and ask the input router for the next focusable block.
            .on_action({
                let nav = self.nav.clone();
                let services = self.services.clone();
                let input = self.input.clone();
                let row_id = self.row_id.clone();
                move |_: &MoveUp, _window, cx: &mut App| {
                    handle_cross_block_nav(
                        &nav,
                        &services,
                        &row_id,
                        &input,
                        NavDirection::Up,
                        Boundary::Top,
                        cx,
                    );
                }
            })
            .on_action({
                let nav = self.nav.clone();
                let services = self.services.clone();
                let input = self.input.clone();
                let row_id = self.row_id.clone();
                move |_: &MoveDown, _window, cx: &mut App| {
                    handle_cross_block_nav(
                        &nav,
                        &services,
                        &row_id,
                        &input,
                        NavDirection::Down,
                        Boundary::Bottom,
                        cx,
                    );
                }
            })
            .child(
                Input::new(&self.input)
                    .appearance(false)
                    .py(px(LayoutStyle::for_window(&*self.services).block_text_py)),
            )
            .when_some(popup_overlay, |d, overlay| d.child(overlay))
    }
}

/// Handle a MoveUp/MoveDown that bubbled up from this editor's `InputState`
/// at its top/bottom boundary. Asks the input router for the next focusable
/// block, then dispatches a `navigation::editor_focus` operation. The target
/// editor's own cursor-signal subscription receives the resulting CDC fire
/// and applies focus + cursor offset against its own `InputState`.
///
/// Reads the target's current text from the engine snapshot (not from the
/// target's `InputState`) so we don't need a global registry of editors.
#[tracing::instrument(level = "debug", skip_all, fields(?direction, source = %row_id))]
fn handle_cross_block_nav(
    nav: &NavigationState,
    services: &Arc<dyn BuilderServices>,
    row_id: &str,
    input: &Entity<InputState>,
    direction: NavDirection,
    boundary: Boundary,
    cx: &mut App,
) {
    let column = input.read(cx).cursor_position().character as usize;
    let hint = CursorHint { column, boundary };
    let widget_input = WidgetInput::Navigate { direction, hint };

    // Editor row ids are schemed (set from the rendered row's `id`) — a
    // non-URI here is a programming error, fail loud.
    let row_uri =
        holon_api::EntityUri::parse(row_id).expect("editor row_id must be a schemed EntityUri");
    match nav.bubble_input(&row_uri, &widget_input) {
        Some(InputAction::Focus {
            block_id,
            placement,
        }) => {
            // Resolve the target's current text from the engine so we can
            // turn `placement` into a byte offset without poking at the
            // target's `InputState`. Content in the matview is the same
            // text the target editor renders (it propagates via the
            // per-editor data subscription on every `Change`).
            let target_uri = block_id;
            let (_render, rows) = services.get_block_data(&target_uri);
            let target_text = rows
                .first()
                .and_then(|r| r.get("content"))
                .and_then(|v| v.as_string())
                .unwrap_or("")
                .to_string();
            let offset = holon_frontend::navigation::placement_to_offset(&target_text, placement);

            // Move focus to the target at the placement offset, in memory
            // (ADR 0010). `set_focus_with_caret` arms the caret seed the
            // target editor reads on mount — no `editor_cursor` write, no CDC
            // round-trip. The target may be a cache-reused editor, so the
            // async focus subscription (not the first-mount grab) applies it.
            services.set_focus_with_caret(target_uri, offset);
            cx.stop_propagation();
        }
        Some(other) => {
            tracing::debug!("cross_block_nav: bubble_input returned non-Focus action: {other:?}");
        }
        None => {
            tracing::debug!(
                "cross_block_nav: bubble_input returned None for row_id={row_id}, \
                 direction={direction:?} (router={})",
                nav.describe()
            );
        }
    }
}

/// Render the unified popup overlay.
///
/// Each visible popup item is wrapped in `crate::geometry::tracked` so it
/// registers in `BoundsRegistry` as `widget_type="popup_item"` with
/// `entity_id = item.id` (and `el_id = "popup-item-{item.id}"`). Lets PBT
/// drivers observe the popup via `wait_for_widget_kind` / element lookups
/// instead of poking the EditorViewModel directly. The currently-
/// highlighted item is also tagged `widget_type="popup_item_selected"`
/// so a precondition can confirm Enter would fire the expected op.
/// Preferred content height of the slash/link popup, in px, when the window
/// is tall enough (see [`POPUP_MARGIN_PX`]).
const POPUP_DESIRED_HEIGHT_PX: f32 = 240.0;
/// Smallest content height we will ever cap the popup to. A window shorter
/// than this shows a popup that overruns it, but that is degenerate (the popup
/// is still scrollable and snaps into the window via `anchored`).
const POPUP_MIN_HEIGHT_PX: f32 = 48.0;
/// Gap kept between the popup and the window edge so it never sits flush.
const POPUP_MARGIN_PX: f32 = 16.0;

/// Cap the popup's max content height so it fits within the window viewport.
///
/// The popup opens below (or, via `anchored`, above) the caret and scrolls
/// internally once entries exceed this height. Bounding the height to the
/// viewport is what stops the menu from running past the window bottom with
/// its lower entries unreachable — the reported truncation bug.
///
/// Pure so the height policy is unit-tested without a live gpui window.
fn popup_max_height_px(viewport_height: f32) -> f32 {
    (viewport_height - POPUP_MARGIN_PX).clamp(POPUP_MIN_HEIGHT_PX, POPUP_DESIRED_HEIGHT_PX)
}

/// Whether this render should re-drive `scroll_to_item` to reveal the
/// keyboard-selected popup row.
///
/// Returns true only when the selection has actually MOVED since the last
/// programmatic scroll. Scrolling every render re-snaps the viewport to the
/// selected row on unrelated re-renders (cursor blink, data-sync notify,
/// signal ticks), which cancels the user's own mouse-wheel scroll and makes a
/// long menu look capped with "no scroll" (dogfood 2026-07-19). `prev` is
/// `None` while the popup is closed, so the first frame of a fresh open always
/// scrolls (to the top, index 0).
///
/// Pure so the scroll-gating policy is unit-tested without a live gpui window.
fn popup_should_scroll_to_selection(prev: Option<usize>, selected: usize) -> bool {
    prev != Some(selected)
}

/// Byte range of the line `cursor` sits on, as `(start, end)` — end exclusive
/// of the newline. Slash-command spans are line-relative, so every arm that
/// edits one needs both edges to stay inside the line it was typed on.
fn line_bounds(text: &str, cursor: usize) -> (usize, usize) {
    let start = text[..cursor].rfind('\n').map(|p| p + 1).unwrap_or(0);
    let end = text[start..]
        .find('\n')
        .map(|p| start + p)
        .unwrap_or(text.len());
    (start, end)
}

/// Replace the typed `command` at byte `start` of the live buffer with
/// `replacement`. Callers `defer` it: the window is leased while the gesture
/// dispatches, and the next queued key must see the spliced buffer.
fn splice_command(
    state: &mut InputState,
    controller: &Mutex<EditorViewModel>,
    start: usize,
    command: &str,
    replacement: &str,
    window: &mut Window,
    cx: &mut Context<InputState>,
) {
    let text = state.value().to_string();
    let end = start + command.len();
    assert_eq!(
        text.get(start..end),
        Some(command),
        "the command span {start}..{end} changed between the menu gesture and its deferred splice: {text:?}"
    );
    let cursor = state.cursor();
    let caret = if cursor >= end {
        cursor - command.len() + replacement.len()
    } else {
        start + replacement.len()
    };
    let mut new_text = String::with_capacity(text.len() + replacement.len());
    new_text.push_str(&text[..start]);
    new_text.push_str(replacement);
    new_text.push_str(&text[end..]);
    let (line_start, line_end) = line_bounds(&new_text, caret);
    controller
        .lock()
        .unwrap()
        .line_written(new_text[line_start..line_end].to_string());
    state.set_value(&new_text, window, cx);
    let pos = state.text().offset_to_position(caret);
    state.set_cursor_position(pos, window, cx);
}

/// What [`apply_popup_action`] did with an `EditorAction`.
enum PopupActionOutcome {
    /// The action was a popup outcome and has been fully applied.
    Handled,
    /// Not applied here (`None`, `Propagate`, `PopupActivated`). Only the
    /// caller knows what the gesture means with no menu open, and only the
    /// change handler can spawn a popup's item-signal watcher.
    NotPopup(EditorAction),
}

/// Apply a popup-originated `EditorAction` to the live editor: the text
/// surgery, the dispatch, and the toast.
///
/// Shared by the Enter key handler, the popup row click handler, the Escape
/// handler and the per-keystroke change handler so all four do byte-identical
/// work (task #45). Forking a second dispatch path here is what left every
/// command mouse-dead in the first place.
///
/// Applies editor state only — CONSUMING the gesture is the caller's call,
/// since the change handler has no key to consume.
fn apply_popup_action(
    action: EditorAction,
    controller: &Arc<Mutex<EditorViewModel>>,
    input: &Entity<InputState>,
    services: &Arc<dyn BuilderServices>,
    window_handle: gpui::AnyWindowHandle,
    editor_entity_id: gpui::EntityId,
    cx: &mut App,
) -> PopupActionOutcome {
    match action {
        EditorAction::InsertText {
            replacement,
            prefix_start,
        } => {
            let text = input.read(cx).value().to_string();
            let cursor = input.read(cx).cursor();
            let (line_start, _) = line_bounds(&text, cursor);
            let abs_start = line_start + prefix_start;
            let abs_end = line_start + controller.lock().unwrap().command_end();
            let command = text[abs_start..abs_end].to_string();

            let input = input.clone();
            let controller = controller.clone();
            cx.defer(move |cx| {
                let _ = cx.update_window(window_handle, |_, window, cx| {
                    input.update(cx, |state, cx| {
                        splice_command(
                            state,
                            &controller,
                            abs_start,
                            &command,
                            &replacement,
                            window,
                            cx,
                        );
                    });
                });
            });
            cx.notify(editor_entity_id);
        }
        EditorAction::Execute(intent) => {
            services.dispatch_intent(intent);
            cx.notify(editor_entity_id);
        }
        EditorAction::ExecuteAndStripCommand {
            intent,
            strip_prefix_start,
        } => {
            // Remove the typed slash-command text ("/delete")
            // before dispatching — same span arithmetic as the
            // InsertText arm, with an empty replacement.
            // Without this the command text stays in the
            // editor and is committed to the block at the
            // next commit point (Loro-twin PBT face,
            // 2026-06-11: ref "😀" vs SUT "😀/delete").
            let text = input.read(cx).value().to_string();
            let cursor = input.read(cx).cursor();
            // BYTE offset of line start (cursor_position().
            // character is a CHAR column — subtracting it from
            // the byte cursor breaks on multibyte content).
            let line_start = text[..cursor].rfind('\n').map(|p| p + 1).unwrap_or(0);
            let abs_start = line_start + strip_prefix_start;
            if caret_probe() {
                eprintln!(
                    "[slash-strip] windowed arm: text={text:?} cursor={cursor} \
                     abs_start={abs_start}"
                );
            }
            let abs_end = line_start + controller.lock().unwrap().command_end();
            let command = text[abs_start..abs_end].to_string();

            let input = input.clone();
            let controller = controller.clone();
            let services_for_dispatch = services.clone();
            let rt = services.runtime_handle();
            let owed = services
                .ui_watermark()
                .map(|w| w.register_check("command result", || true));
            // The strip writes before the dispatch: ops such as
            // `convert_block_to_page` read the origin's content.
            // The awaitable path turns a backend failure into a toast.
            cx.defer(move |cx| {
                let _ = cx.update_window(window_handle, |_, window, cx| {
                    input.update(cx, |state, cx| {
                        splice_command(state, &controller, abs_start, &command, "", window, cx);
                    });
                });
                // ALLOW(admit-in-defer): the strip and the dispatch must follow
                // each other, and the deferral ends before the next queued key.
                let run = services_for_dispatch.dispatch_intent_awaitable(intent);
                let (tx, rx) = tokio::sync::oneshot::channel::<Option<String>>();
                rt.spawn(async move {
                    let outcome = run.await.err().map(|e| format!("{e:#}"));
                    let _ = tx.send(outcome);
                });
                cx.spawn(async move |cx| {
                    let _owed = owed;
                    if let Ok(Some(detail)) = rx.await {
                        let _ = cx.update_window(window_handle, |_, _window, cx| {
                            crate::share_ui::DegradedToastSink::push(
                                crate::share_ui::DegradedToast {
                                    kind: crate::share_ui::ToastKind::Local(
                                        crate::share_ui::LocalToastKind::CommandFailed,
                                    ),
                                    subject: "command".into(),
                                    detail: detail.into(),
                                    condition: None,
                                    refusals: None,
                                    question: None,
                                },
                                cx,
                            );
                        });
                    }
                })
                .detach();
            });
            cx.notify(editor_entity_id);
        }
        EditorAction::CommandFailed {
            message,
            strip_prefix_start,
        } => {
            // A menu selection was handled but failed. Fail-loud:
            // (1) strip the typed "/command" text (same span
            // arithmetic as ExecuteAndStripCommand), (2) surface a
            // visible toast, (3) consume the Enter so it does NOT
            // fall through to split_block (the selection already
            // consumed the key — a stray split would be silent
            // corruption). This is the fix for the live-drive
            // regression where a failed template insert split the
            // block instead of reporting the failure.
            if let Some(strip_prefix_start) = strip_prefix_start {
                let text = input.read(cx).value().to_string();
                let cursor = input.read(cx).cursor();
                let line_start = text[..cursor].rfind('\n').map(|p| p + 1).unwrap_or(0);
                let abs_start = line_start + strip_prefix_start;
                let abs_end = line_start + controller.lock().unwrap().command_end();
                let command = text[abs_start..abs_end].to_string();
                let input = input.clone();
                let controller = controller.clone();
                cx.defer(move |cx| {
                    let _ = cx.update_window(window_handle, |_, window, cx| {
                        input.update(cx, |state, cx| {
                            splice_command(state, &controller, abs_start, &command, "", window, cx);
                        });
                    });
                });
            }
            crate::share_ui::DegradedToastSink::push(
                crate::share_ui::DegradedToast {
                    kind: crate::share_ui::ToastKind::Local(
                        crate::share_ui::LocalToastKind::CommandFailed,
                    ),
                    subject: "command".into(),
                    detail: message.into(),
                    condition: None,
                    refusals: None,
                    question: None,
                },
                cx,
            );
            cx.notify(editor_entity_id);
        }
        EditorAction::HideCommandText { prefix_start, len } => {
            // Lift the typed command out of the visible block for as long as
            // the picker phase lasts (ruling D1.b) and hand it, plus the text
            // that stood before it, to the controller — which owns putting it
            // back on a cancel.
            let text = input.read(cx).value().to_string();
            let cursor = input.read(cx).cursor();
            let (line_start, line_end) = line_bounds(&text, cursor);
            let abs_start = line_start + prefix_start;
            let abs_end = abs_start + len;
            if abs_end > line_end
                || !text.is_char_boundary(abs_start)
                || !text.is_char_boundary(abs_end)
            {
                // The menu's idea of the command no longer fits the line it was
                // typed on. Leave the text visible rather than cutting a span
                // that means nothing — degraded, but disclosed and not corrupt.
                tracing::error!(
                    abs_start,
                    abs_end,
                    line_end,
                    "slash-command hide span does not fit its line; leaving the command text visible"
                );
                cx.notify(editor_entity_id);
                return PopupActionOutcome::Handled;
            }
            let hidden = text[abs_start..abs_end].to_string();
            let line_prefix = text[line_start..abs_start].to_string();
            let mut new_text = String::with_capacity(text.len());
            new_text.push_str(&text[..abs_start]);
            new_text.push_str(&text[abs_end..]);
            controller
                .lock()
                .unwrap()
                .command_text_hidden(line_prefix, hidden);

            let input = input.clone();
            cx.defer(move |cx| {
                let _ = cx.update_window(window_handle, |_, window, cx| {
                    input.update(cx, |state, cx| {
                        state.set_value(&new_text, window, cx);
                        let pos = state.text().offset_to_position(abs_start);
                        state.set_cursor_position(pos, window, cx);
                    });
                });
            });
            cx.notify(editor_entity_id);
        }
        EditorAction::RestoreCommandText {
            line_prefix,
            text: restored,
        } => {
            // The picker was cancelled: put the command text back verbatim, in
            // front of whatever search term the user had typed.
            //
            // The anchor is RE-DERIVED from the live line rather than taken as
            // a hide-time offset. An offset captured when the text was hidden
            // stops addressing the same place the moment the line changes under
            // it, and slicing with it either panics or reinserts the command
            // somewhere the user never typed it.
            let text = input.read(cx).value().to_string();
            let cursor = input.read(cx).cursor();
            let (line_start, line_end) = line_bounds(&text, cursor);
            if !text[line_start..line_end].starts_with(line_prefix.as_str()) {
                tracing::warn!(
                    line_prefix = %line_prefix,
                    restored = %restored,
                    "the line no longer starts with the hidden command's prefix; not restoring it"
                );
                cx.notify(editor_entity_id);
                return PopupActionOutcome::Handled;
            }
            let abs_start = line_start + line_prefix.len();
            let mut new_text = String::with_capacity(text.len() + restored.len());
            new_text.push_str(&text[..abs_start]);
            new_text.push_str(&restored);
            new_text.push_str(&text[abs_start..]);
            let new_cursor = if cursor < abs_start {
                cursor
            } else {
                cursor + restored.len()
            };
            let restored_line = new_text[line_start..line_end + restored.len()].to_string();
            controller.lock().unwrap().line_written(restored_line);

            let input = input.clone();
            cx.defer(move |cx| {
                let _ = cx.update_window(window_handle, |_, window, cx| {
                    input.update(cx, |state, cx| {
                        state.set_value(&new_text, window, cx);
                        let pos = state.text().offset_to_position(new_cursor);
                        state.set_cursor_position(pos, window, cx);
                    });
                });
            });
            cx.notify(editor_entity_id);
        }
        EditorAction::PopupDismissed | EditorAction::UpdatePopup => {
            cx.notify(editor_entity_id);
        }
        // `PopupActivated` is a SUBSCRIPTION to set up, not editor text to
        // edit, and only the change handler's context can spawn the item-signal
        // watcher. Swallowing it here left the menu permanently empty.
        action @ (EditorAction::None
        | EditorAction::Propagate
        | EditorAction::PopupActivated { .. }) => {
            return PopupActionOutcome::NotPopup(action);
        }
    }
    PopupActionOutcome::Handled
}

/// Everything a popup row's mouse handler needs to run the picked command.
/// Cloned per render pass and moved into each row's `on_mouse_down`.
#[derive(Clone)]
struct PopupClickTarget {
    controller: Arc<Mutex<EditorViewModel>>,
    input: Entity<InputState>,
    services: Arc<dyn BuilderServices>,
    window_handle: gpui::AnyWindowHandle,
    editor_entity_id: gpui::EntityId,
}

fn render_popup(
    state: &PopupState,
    bounds_registry: &BoundsRegistry,
    scroll: &ScrollHandle,
    max_height_px: f32,
    scroll_to_selection: bool,
    click_target: &PopupClickTarget,
    cx: &App,
) -> Deferred {
    use gpui::div;
    use gpui::prelude::*;
    use gpui::px;
    use gpui_component::theme::ActiveTheme;

    let theme = cx.theme().colors;
    let bg = theme.popover;
    let border = theme.border;
    let text_color = theme.foreground;
    let selected_bg = theme.accent;
    let selected_text = theme.accent_foreground;
    let muted = theme.muted_foreground;

    let mut container = div()
        .id("popup-scroll")
        .w(px(280.0))
        .max_h(px(max_height_px))
        .overflow_y_scroll()
        .track_scroll(scroll)
        .bg(bg)
        .border_1()
        .border_color(border)
        .rounded(px(6.0))
        .shadow_md()
        .p_1()
        .flex_col()
        .text_color(text_color)
        .text_sm();

    if state.items.is_empty() {
        container = container.child(
            div()
                .px_2()
                .py_1()
                .text_color(muted)
                .child("Type to search..."),
        );
    } else {
        for (i, item) in state.items.iter().enumerate() {
            let is_selected = i == state.selected_index;
            let mut row = div()
                .px_2()
                .py_1()
                .rounded(px(4.0))
                .when(is_selected, |d| d.bg(selected_bg).text_color(selected_text))
                // A pointer pick runs the SAME `select_current` an Enter on
                // this row would (task #45: the rows carried no handler at
                // all, so every slash command was mouse-dead). Mouse-DOWN,
                // not click: the press must beat the editor's own focus
                // handling, and the menu is gone by the time the button
                // comes back up.
                .on_mouse_down(gpui::MouseButton::Left, {
                    let target = click_target.clone();
                    // The id this row PAINTED. Items refill asynchronously, so
                    // the index alone can address a different command by the
                    // time the click lands; the controller runs the row only
                    // while the index still holds this id.
                    let clicked_id = item.id.clone();
                    move |_event, _window, cx: &mut App| {
                        let action = target
                            .controller
                            .lock()
                            .unwrap()
                            .on_popup_item_clicked(i, &clicked_id);
                        apply_popup_action(
                            action,
                            &target.controller,
                            &target.input,
                            &target.services,
                            target.window_handle,
                            target.editor_entity_id,
                            cx,
                        );
                        cx.stop_propagation();
                        cx.notify(target.editor_entity_id);
                    }
                });

            if let Some(icon) = &item.icon {
                row = row.child(
                    div()
                        .flex()
                        .gap_2()
                        .child(icon.clone())
                        .child(item.label.clone()),
                );
            } else {
                row = row.child(item.label.clone());
            }
            let widget_type = if is_selected {
                "popup_item_selected"
            } else {
                "popup_item"
            };
            // `PopupItem.id` is a raw token (op name for slash commands, bare
            // block id for link candidates), while waits compare against
            // schemed `EntityUri` strings — registering the raw token made
            // `wait_for_widget_kind(EntityUri::block("delete"), ...)` unable to
            // ever match ("delete" vs "block:delete", 4/4 deterministic
            // Loro-twin red, 2026-06-11). A token that names no entity is
            // tracked bare.
            let entity_uri = holon_api::row_id_of_str(&item.id).entity();
            let tracked = crate::geometry::tracked(
                format!("popup-item-{}", item.id),
                row.into_any_element(),
                bounds_registry,
                widget_type,
                entity_uri.as_ref().map(|uri| uri.as_str()),
                true,
                Some(std::sync::Arc::from(item.label.as_str())),
            );
            container = container.child(tracked);
        }
    }

    // Keep the keyboard-selected entry inside the scroll viewport as the user
    // arrows through a list longer than `max_height_px`. Gated on an actual
    // selection change (see `EditorView.popup_scrolled_index`) so unrelated
    // re-renders don't re-snap the viewport and eat the user's mouse-wheel
    // scroll — the "caps at one screenful, no scroll" dogfood bug.
    if scroll_to_selection {
        scroll.scroll_to_item(state.selected_index);
    }

    // `anchored` positions the popup one line below the caret and, when that
    // would overrun the window bottom, flips it above / snaps it back inside
    // the viewport (default `SwitchAnchor` fit) — so lower entries are never
    // clipped off-screen and unreachable.
    deferred(
        anchored()
            .anchor(Anchor::TopLeft)
            .offset(point(px(0.0), px(20.0)))
            .child(container),
    )
    .with_priority(1)
}

/// Save clipboard image bytes to the org attachments directory.
/// Returns the relative path (e.g. "attachments/a1b2c3d4.png").
fn save_clipboard_image(bytes: &[u8], extension: &str) -> Result<String, std::io::Error> {
    let root = org_root_dir();
    let attachments = root.join("attachments");
    std::fs::create_dir_all(&attachments)?;

    use std::hash::Hash;
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    let hash = hasher.finish();
    let filename = format!("{hash:016x}.{extension}");
    let abs_path = attachments.join(&filename);

    if !abs_path.exists() {
        std::fs::write(&abs_path, bytes)?;
        tracing::info!("Saved pasted image to {}", abs_path.display());
    }
    Ok(format!("attachments/{filename}"))
}

fn org_root_dir() -> std::path::PathBuf {
    if let Ok(root) = std::env::var("HOLON_VAULT_ROOT") {
        return std::path::PathBuf::from(root);
    }
    if let Ok(root) = std::env::var("HOLON_WORKSPACE_ROOT") {
        return std::path::PathBuf::from(root);
    }
    if let Ok(manifest) = std::env::var("CARGO_MANIFEST_DIR") {
        return std::path::PathBuf::from(manifest);
    }
    std::path::PathBuf::from(".")
}

/// Execute an EditorAction in a context without window access (subscribe
/// callbacks).
fn execute_action<T: 'static>(
    action: EditorAction,
    services: &Arc<dyn BuilderServices>,
    editor_entity_id: EntityId,
    cx: &mut Context<T>,
) {
    match action {
        EditorAction::PopupActivated { signal } => {
            cx.spawn(async move |_this, cx| {
                use futures_signals::signal::SignalExt;
                signal
                    .for_each(|_items| {
                        cx.update(|cx| {
                            cx.notify(editor_entity_id);
                        });
                        async {}
                    })
                    .await;
            })
            .detach();
        }
        EditorAction::Execute(intent) => {
            services.dispatch_intent(intent);
        }
        EditorAction::ExecuteAndStripCommand { intent, .. } => {
            // No-window context: dispatch only; the strip (if any) is handled
            // by the windowed Enter arm, which is where popup Enter arrives.
            // If this probe fires, popup Enter took THIS path and the strip
            // was skipped — that's the bug to chase.
            if caret_probe() {
                eprintln!("[slash-strip] NO-WINDOW arm hit — strip SKIPPED");
            }
            services.dispatch_intent(intent);
        }
        // UpdatePopup, Dismissed, InsertText, None, Propagate — no action
        // needed in the no-window context (subscribe callbacks). The caller
        // handles cx.notify().
        _ => {}
    }
}

#[cfg(test)]
mod popup_layout {
    //! Height policy for the slash/link popup overlay. The layout/scroll wiring
    //! itself (`overflow_y_scroll` + `track_scroll` + `anchored` flip) needs a
    //! live gpui window to exercise and is structurally invisible to the
    //! headless keystone PBT — see docs/Testing/BugFunnel.md. What *is* pure
    //! and testable is the cap that stops the menu running past the window
    //! bottom.

    use super::POPUP_DESIRED_HEIGHT_PX;
    use super::POPUP_MARGIN_PX;
    use super::POPUP_MIN_HEIGHT_PX;
    use super::popup_max_height_px;
    use super::popup_should_scroll_to_selection;

    #[test]
    fn fresh_open_scrolls_to_top() {
        // Popup closed (`None`) → first frame scrolls (to index 0).
        assert!(popup_should_scroll_to_selection(None, 0));
    }

    #[test]
    fn unchanged_selection_does_not_rescroll() {
        // The regression: an unrelated re-render (same selection) must NOT
        // re-drive scroll_to_item, or it cancels the user's mouse-wheel scroll
        // and the menu looks capped with no scroll.
        assert!(!popup_should_scroll_to_selection(Some(3), 3));
    }

    #[test]
    fn moved_selection_scrolls_into_view() {
        // Arrowing down to a new row re-drives scroll-into-view.
        assert!(popup_should_scroll_to_selection(Some(3), 4));
        assert!(popup_should_scroll_to_selection(Some(4), 3));
    }

    #[test]
    fn tall_window_caps_at_desired_height() {
        // A roomy window must not let the popup grow unbounded; it caps at the
        // preferred height and scrolls internally beyond that.
        assert_eq!(popup_max_height_px(1000.0), POPUP_DESIRED_HEIGHT_PX);
    }

    #[test]
    fn short_window_shrinks_to_fit_minus_margin() {
        // The regression: a window shorter than the desired height must shrink
        // the popup to the available space (leaving a margin) instead of
        // overrunning the bottom edge with unreachable entries.
        let vh = 150.0;
        assert_eq!(popup_max_height_px(vh), vh - POPUP_MARGIN_PX);
        assert!(popup_max_height_px(vh) < POPUP_DESIRED_HEIGHT_PX);
    }

    #[test]
    fn degenerate_tiny_window_floors_at_min() {
        // Below the floor we stop shrinking (a popup with no usable rows is
        // useless); `anchored` still snaps it into the window.
        assert_eq!(popup_max_height_px(10.0), POPUP_MIN_HEIGHT_PX);
    }
}

#[cfg(test)]
mod caret_preservation {
    //! Directed regression tests for [`preserved_caret`], the clamp of a caret
    //! that has no letter to follow.

    use super::preserved_caret;

    #[test]
    fn mid_text_offset_is_preserved() {
        // The clicked byte offset lands inside the unchanged converged text.
        assert_eq!(preserved_caret(3, "hello world"), 3);
    }

    #[test]
    fn offset_past_end_pins_to_length() {
        // New (converged) text is shorter than where the caret was — pin to end
        // rather than produce an out-of-bounds offset.
        assert_eq!(preserved_caret(20, "hello"), 5);
    }

    #[test]
    fn offset_equal_to_length_is_end() {
        assert_eq!(preserved_caret(5, "hello"), 5);
    }

    #[test]
    fn zero_offset_stays_at_start() {
        assert_eq!(preserved_caret(0, "hello"), 0);
    }

    #[test]
    fn multibyte_boundary_snaps_down() {
        // "café" — 'é' is 2 bytes (indices 3..5); an offset landing mid-'é' (4)
        // must snap down to the char boundary 3, never a raw byte min that
        // would panic in `offset_to_position`.
        let text = "café";
        assert_eq!(text.len(), 5);
        assert_eq!(preserved_caret(4, text), 3);
    }

    #[test]
    fn multibyte_valid_boundary_is_kept() {
        // An offset already on a char boundary of a multibyte string is kept.
        assert_eq!(preserved_caret(3, "café"), 3);
    }
}

#[cfg(test)]
mod source_projection_caret {
    //! Inc 2 — focus seeds the SOURCE PROJECTION, which grows the buffer at the
    //! FRONT by the task keyword. Every offset the user placed against the
    //! displayed text has to cross that prefix, or a mid-word click lands
    //! `keyword.len() + 1` bytes to the left of the character it was aimed at.
    use super::caret_after_converge;
    use super::prepended_chars;

    #[test]
    fn a_mid_word_caret_follows_the_keyword_prefix() {
        // Clicked between `mi` and `lk` of the displayed `milk`, then focus
        // seeds `TODO milk`: the caret must still sit between `mi` and `lk`.
        assert_eq!(caret_after_converge(2, "milk", "TODO milk"), 7);
    }

    #[test]
    fn a_caret_at_the_start_of_the_content_stays_at_its_start() {
        assert_eq!(caret_after_converge(0, "milk", "TODO milk"), 5);
        assert_eq!(caret_after_converge(4, "milk", "TODO milk"), 9);
    }

    #[test]
    fn a_genuine_external_rewrite_keeps_the_plain_clamp() {
        // Not a prepend — the text was replaced, and there is no evidence for
        // where the caret "should" go, so it clamps as before.
        assert_eq!(caret_after_converge(3, "milk", "bread"), 3);
        assert_eq!(caret_after_converge(9, "milk", "oat"), 3);
    }

    proptest::proptest! {
        /// Each letter of the old text stays or goes, and other text comes in at
        /// each place.
        #[test]
        fn a_caret_follows_the_nearest_kept_letter(
            stays in proptest::collection::vec(proptest::prelude::any::<bool>(), 1..12),
            comes in proptest::collection::vec("[0-9\u{20ac}*]{0,3}", 12),
            at in 0usize..12,
        ) {
            let letters: Vec<char> = "ab\u{e4}cd\u{2014}efghi".chars().take(stays.len()).collect();
            let at = at.min(letters.len());
            let old: String = letters.iter().collect();
            let prior = letters[..at].iter().map(|c| c.len_utf8()).sum();
            let mut new = comes[0].clone();
            let (mut behind_left, mut before_right) = (None, None);
            for (i, letter) in letters.iter().enumerate() {
                if stays[i] && i >= at && before_right.is_none() {
                    before_right = Some(new.len());
                }
                if stays[i] {
                    new.push(*letter);
                }
                if stays[i] && i < at {
                    behind_left = Some(new.len());
                }
                new.push_str(comes.get(i + 1).map_or("", String::as_str));
            }
            let caret = caret_after_converge(prior, &old, &new);
            match behind_left.or(before_right) {
                Some(wanted) => proptest::prop_assert_eq!(caret, wanted, "{} -> {}", old, new),
                None => proptest::prop_assert!(new.is_char_boundary(caret)),
            }
        }

        /// Words come in at several places at once, also the caret's word a second
        /// time, and words go: the caret stays at the same letter of its word. The
        /// texts cannot tell which of two equal words is the old one.
        #[test]
        fn a_caret_stays_in_its_word(
            stays in proptest::collection::vec(proptest::prelude::any::<bool>(), 4),
            comes in proptest::collection::vec(proptest::prelude::any::<bool>(), 5),
            word in 0usize..4,
            twice in proptest::option::of(0usize..5),
            letter in 1usize..=5,
        ) {
            let (old, added) = (["alpha", "beta", "delta", "zeta"], ["TODO", "gamma", "eta", "*", "data"]);
            let mut new = Vec::new();
            for i in 0..5 {
                new.extend(comes[i].then_some(added[i]));
                new.extend((twice == Some(i)).then_some(old[word]));
                new.extend(old.get(i).filter(|_| i == word || stays[i]));
            }
            let (old_text, new_text) = (old.join(" "), new.join(" "));
            let letter = letter.min(old[word].len());
            let start: usize = old[..word].iter().map(|w| w.len() + 1).sum();
            let caret = caret_after_converge(start + letter, &old_text, &new_text);
            let at_the_letter = super::words(&new_text)
                .iter()
                .any(|(start, w)| *w == old[word] && start + letter == caret);
            proptest::prop_assert!(at_the_letter, "{} -> {} at {}", old_text, new_text, caret);
        }

        /// The caret's word itself changes, and nothing else: the caret stays in
        /// the changed word or at its ends.
        #[test]
        fn a_caret_stays_in_a_word_that_changed(
            word in 0usize..4,
            changed in "[a-e]{1,6}",
            letter in 1usize..=5,
        ) {
            let old = ["alpha", "beta", "delta", "zeta"];
            let mut new: Vec<&str> = old.to_vec();
            new[word] = &changed;
            let start: usize = old[..word].iter().map(|w| w.len() + 1).sum();
            let prior = start + letter.min(old[word].len());
            let caret = caret_after_converge(prior, &old.join(" "), &new.join(" "));
            proptest::prop_assert!(
                (start..=start + changed.len()).contains(&caret),
                "{:?} -> {:?} at {}", old, new, caret
            );
        }

        /// Letters join the word at the caret, as when the line below is joined
        /// to this one: the caret stays in front of them.
        #[test]
        fn a_caret_stays_in_front_of_letters_that_join_its_word(
            word in 0usize..4,
            comes in "[a-z]{1,6}",
            letter in 1usize..=5,
        ) {
            let old = ["alpha", "beta", "delta", "zeta"];
            let start: usize = old[..word].iter().map(|w| w.len() + 1).sum();
            let prior = start + letter.min(old[word].len());
            let old = old.join(" ");
            let new = format!("{}{comes}{}", &old[..prior], &old[prior..]);
            // `a` in front of `alpha` or behind its first letter: the same text.
            proptest::prop_assume!(!new.ends_with(&old));
            proptest::prop_assert_eq!(caret_after_converge(prior, &old, &new), prior, "{}", new);
        }

        /// With repeated letters, and text that comes in anywhere, also at the
        /// caret: the letter to its left is the same one.
        #[test]
        fn a_caret_keeps_the_letter_to_its_left_when_text_comes_in(
            left in "[ab ]{0,6}",
            right in "[ab ]{0,6}",
            comes in "[ab ]{0,4}",
            at in 1usize..12,
        ) {
            let (old, new) = (format!("{left}{right}"), format!("{left}{comes}{right}"));
            proptest::prop_assume!(!old.is_empty());
            let prior = at.min(old.len());
            let caret = caret_after_converge(prior, &old, &new);
            proptest::prop_assert_eq!(&new[caret - 1..caret], &old[prior - 1..prior], "{} -> {}", old, new);
        }
    }

    /// Examples with repeated letters, which the drawn texts leave out: there
    /// the kept letters are not known without the diff under test.
    #[test]
    fn a_caret_stays_at_its_letter_when_a_mark_and_a_keyword_change() {
        // `|` is the caret. Each text is one an outside change can bring.
        for (old, new) in [
            ("alpha be|ta", "*alpha* be|ta"),
            ("alpha beta|", "TODO *alpha* beta| gamma"),
            ("LATER [[Journals]] word|", "Journals word| gamma"),
            ("TODO |alpha beta", "|alpha beta"),
            ("TODO al|pha", "DONE [[al|pha]] beta"),
            ("alpha de|lta", "alpha |"),
            ("na\u{ef}ve be|ta", "*na\u{ef}ve* be|ta"),
            ("TODO beta|", "DONE beta|omega"),
            (" \u{fc}|", "\u{fc}\u{fc}|"),
            ("\u{fc}\u{fc} \u{fc}|", "\u{fc}\u{fc}|a"),
            ("\u{fc}a\u{fc}|", "\u{fc}a|a"),
            ("a\u{fc}n|", "\u{fc}nn|"),
            ("beta alpha|", "alpha gamma alpha|"),
            ("alpha| beta", "TODO alpha| gamma beta"),
            ("\u{fc}|\u{fc}", "a|\u{fc}"),
            (
                "\u{fc} a\u{fc}\u{fc}|a\u{fc}",
                "\u{fc}b\u{fc}\u{fc}|a\u{fc}",
            ),
            ("al|pha", "alias al|phax"),
            ("\u{fc} \u{fc}|", "\u{fc} |a"),
            (
                "a\u{fc}\u{fc}aaaaa\u{fc}|",
                "a\u{fc}\u{fc}aaa\u{fc}a\u{fc}|",
            ),
            (
                "TODO \u{fc}\u{fc}q\u{fc}\u{fc}\u{fc}|",
                "TODO \u{fc}q\u{fc}\u{fc}\u{fc}\u{fc}|",
            ),
            ("TODO a\u{fc}\u{fc}|", "TODO \u{fc}\u{fc}a\u{fc}|"),
            ("dux|", "uxwgx|"),
            ("TODO [[Journals]] beta|", "[[Journals]] beta|omega"),
        ] {
            let caret = |s: &str| s.find('|').expect("a caret");
            let (plain_old, plain_new) = (old.replace('|', ""), new.replace('|', ""));
            assert_eq!(
                caret_after_converge(caret(old), &plain_old, &plain_new),
                caret(new),
                "{old:?} -> {new:?}"
            );
        }
    }

    #[test]
    fn an_unprojected_converge_does_not_move_the_caret() {
        assert_eq!(caret_after_converge(2, "milk", "milk"), 2);
    }

    #[test]
    fn the_prefix_is_counted_in_codepoints_for_the_loro_anchor() {
        // The anchor speaks codepoint indices, so a multibyte keyword must not
        // shift it by its BYTE length.
        assert_eq!(prepended_chars("milk", "TODO milk"), 5);
        assert_eq!(prepended_chars("milk", "TÄT milk"), 4);
        assert_eq!(prepended_chars("milk", "bread"), 0);
        assert_eq!(prepended_chars("milk", "milk"), 0);
    }

    #[test]
    fn a_selection_endpoint_crosses_the_prefix_the_same_way() {
        // Anchor and head are two offsets in the same coordinate space, so the
        // one rule carries both — a selection over the whole displayed text
        // still selects exactly that text, not the keyword with it.
        let (anchor, head) = (0usize, 4usize);
        assert_eq!(caret_after_converge(anchor, "milk", "TODO milk"), 5);
        assert_eq!(caret_after_converge(head, "milk", "TODO milk"), 9);
    }
}
