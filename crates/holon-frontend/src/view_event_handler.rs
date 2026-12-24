//! Handles ViewEvents for editable text nodes.
//!
//! Routes trigger events to the appropriate popup provider (command menu,
//! doc links, etc.) and handles text sync for persistence.

use std::collections::HashMap;
use std::sync::Arc;

use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::render_types::OperationWiring;

use crate::command_provider::CommandProvider;
use crate::creation_slot::BirthOutcome;
use crate::input_trigger::ViewEvent;
use crate::link_provider::LinkProvider;
use crate::operations::find_set_field_op;
use crate::popup_menu::MenuKey;
use crate::popup_menu::PopupMenu;
use crate::popup_menu::PopupResult;
use crate::reactive::BuilderServices;

/// Handles ViewEvents for an editable text node.
///
/// Each editable text node gets one of these. It routes ViewEvents to the
/// appropriate handler (popup menu with providers) and returns actions for
/// the frontend to execute.
pub struct ViewEventHandler {
    pub popup: PopupMenu,
    operations: Vec<OperationWiring>,
    /// The field this editable text node is editing (e.g., "content").
    field: String,
    /// The original text value when the handler was created.
    original_value: String,
    /// Pre-resolved operation metadata for the set_field path.
    set_field_entity: Option<EntityName>,
    set_field_op: Option<String>,
    /// Context params (includes row id, etc.)
    context_params: HashMap<String, Value>,
    /// Builder services for async popup providers (doc-link search).
    /// Narrow capability surface — holds everything a `LinkProvider` needs
    /// (runtime handle + popup_query). Replaces the old `FrontendSession`
    /// plumb line that had to be threaded through the entire render path.
    services: Option<Arc<dyn BuilderServices>>,
    /// Whether a per-keystroke Loro content writer (a `Cell<String>` backed
    /// by `MutableText`) is active for this editor. When `true`, the on-blur
    /// `set_field("content", …)` is dropped as a redundant second writer that
    /// would race the Loro projection. When `false` (SqlOnly mode, no Loro
    /// backing, headless/test paths), the on-blur `set_field` is the ONLY
    /// content writer and MUST fire — otherwise content edits are silently
    /// lost. Set via [`Self::set_loro_content_writer`] when the cell attaches.
    loro_content_writer: bool,
    /// An editor on a creation affordance births THAT affordance at its first
    /// edit and keeps the outcome, so its text never resolves against wherever
    /// the caret moved since; a refused slot has no edit target for its life.
    slot_birth: Option<BirthOutcome>,
}

impl ViewEventHandler {
    pub fn new(
        operations: Vec<OperationWiring>,
        context_params: HashMap<String, Value>,
        field: String,
        original_value: String,
    ) -> Self {
        let op = find_set_field_op(&field, &operations);
        let set_field_entity = op.map(|o| o.entity_name.clone());
        let set_field_op = op.map(|o| o.name.clone());

        Self {
            popup: PopupMenu::new(),
            operations,
            field,
            original_value,
            set_field_entity,
            set_field_op,
            context_params,
            services: None,
            loro_content_writer: false,
            slot_birth: None,
        }
    }

    /// Set the `BuilderServices` handle for async popup providers (link
    /// search). Must be called before link triggers will work.
    pub fn set_async_context(&mut self, services: Arc<dyn BuilderServices>) {
        self.services = Some(services);
    }

    /// Re-baseline the change-tracking value to an authority re-seed.
    ///
    /// When the frontend absolutely re-seeds the visible buffer from the
    /// backend authority (`EditorView::converge_input`: focus-gain reload,
    /// data-sync convergence, unfocused render backstop), the editor is NOT
    /// dirty — it merely mirrors stored state. The blur commit decision in
    /// [`Self::handle_text_sync`] compares the live value against
    /// `original_value`; leaving that baseline at a stale (possibly
    /// mark-reconstructed) form makes a subsequent blur diff the re-seeded
    /// (stripped) buffer as "changed" and fire a spurious identical-content
    /// `set_field("content")` (BugFunnel 2026-07-13 defect (a); that write
    /// then nulls live link marks and pollutes the undo stack). Re-baselining
    /// to the seeded value makes an unmodified editor never commit.
    ///
    /// This is a pure baseline update: it dispatches nothing and is not a
    /// local write, so it must NOT advance any write-seq high-water mark.
    pub fn set_baseline(&mut self, value: String) {
        self.original_value = value;
    }

    /// The text the next commit is measured against.
    pub(crate) fn baseline(&self) -> &str {
        &self.original_value
    }

    /// Declare whether a per-keystroke Loro content writer is active for this
    /// editor (see [`Self::loro_content_writer`]). The GPUI/TUI frontends call
    /// this with `true` once `BuilderServices::editable_text` resolves a
    /// `Cell<String>`; when no cell resolves (SqlOnly mode), it stays `false`
    /// so the on-blur `set_field("content")` remains the content writer.
    pub fn set_loro_content_writer(&mut self, active: bool) {
        self.loro_content_writer = active;
    }

    /// The entity the controller is editing — `context_params["id"]`, the
    /// node's own row, classified once here so no caller re-parses the text.
    ///
    /// `None` for a context with no id (an unmounted controller) and for an id
    /// that names no entity: such a row renders as an error node, which mounts
    /// no editor, so every caller's "no-op" is the right answer for both.
    pub fn context_id(&self) -> Option<EntityUri> {
        holon_api::row_id_of(&self.context_params).entity()
    }

    /// The id an edit made in this editor must name — the ONE resolution every
    /// commit funnel shares.
    ///
    /// A caret seated in an empty destination edits that destination's
    /// creation affordance, a rendered row the backend has no block for. That
    /// id is birthed here, so no funnel can dispatch an op against an
    /// affordance. `None` too when the write tier refuses that birth: the
    /// refusal is already disclosed, and the edit has nothing to land in.
    pub fn edit_target_id(&mut self) -> Option<EntityUri> {
        let row_uri = self.context_id()?;
        let crate::row_origin::Caret::Slot(affordance) =
            crate::row_origin::Caret::from_focus(Some(&row_uri))
        else {
            return Some(row_uri);
        };
        if self.slot_birth.is_none() {
            let outcome = self
                .services
                .as_ref()
                .expect("a creation affordance can only be edited through BuilderServices")
                .birth_affordance(&affordance)
                .expect("birthing the editor's creation affordance");
            self.slot_birth = Some(outcome);
        }
        match self.slot_birth.as_ref().expect("filled above") {
            BirthOutcome::Born(id) => Some(id.clone()),
            BirthOutcome::Refused(_) => None,
        }
    }

    /// What this editor's creation affordance became at its first edit;
    /// `None` before that edit and for an editor on a real block.
    pub fn slot_birth(&self) -> Option<&BirthOutcome> {
        self.slot_birth.as_ref()
    }

    pub fn slot_refused(&self) -> bool {
        matches!(self.slot_birth, Some(BirthOutcome::Refused(_)))
    }

    /// Process a ViewEvent from the frontend's trigger check.
    /// Returns a PopupResult telling the frontend what to do.
    pub fn handle(&mut self, event: ViewEvent) -> HandleResult {
        match event {
            ViewEvent::TriggerFired {
                action,
                filter_text,
                prefix_start,
                prefix_len,
            } => match action.as_str() {
                "command_menu" => {
                    if !self.popup.is_active() {
                        // Enumerate templates once per menu-open so the picker
                        // offers a per-template entry for each vault template.
                        let templates = self
                            .services
                            .as_ref()
                            .map(|s| s.list_templates())
                            .unwrap_or_default();
                        let mut provider = CommandProvider::new(
                            self.operations.clone(),
                            self.context_params.clone(),
                        )
                        .with_trigger_span(prefix_start, prefix_len)
                        .with_templates(templates);
                        // Resolve the picked block's REAL content/parent at
                        // execute time (not from the id-only context_params),
                        // and back the target search for ops that need one.
                        if let Some(services) = self.services.as_ref() {
                            provider = provider.with_services(services.clone());
                        }
                        let signal = self.popup.activate(Arc::new(provider), &filter_text);
                        HandleResult::Activated { signal }
                    } else {
                        // `filter_text` is the text between the matched "/"
                        // and the cursor — the same value `activate` receives.
                        // The old `current_line[1..]` assumed the slash sat at
                        // line start (it fires mid-line) and byte-sliced into
                        // multibyte leading chars.
                        self.popup.on_text_changed(&filter_text);
                        HandleResult::PopupResult(PopupResult::Updated)
                    }
                }
                "doc_link" => {
                    let Some(services) = self.services.as_ref() else {
                        return HandleResult::PopupResult(PopupResult::NotActive);
                    };
                    if !self.popup.is_active() {
                        let provider = Arc::new(LinkProvider::new(prefix_start, services.clone()));
                        let signal = self.popup.activate(provider, &filter_text);
                        HandleResult::Activated { signal }
                    } else {
                        self.popup.on_text_changed(&filter_text);
                        HandleResult::PopupResult(PopupResult::Updated)
                    }
                }
                _ => HandleResult::PopupResult(PopupResult::NotActive),
            },

            ViewEvent::TriggerDismissed => {
                if self.popup.is_active() {
                    self.popup.dismiss();
                    HandleResult::PopupResult(PopupResult::Dismissed)
                } else {
                    HandleResult::PopupResult(PopupResult::NotActive)
                }
            }

            ViewEvent::TextSync { value } => {
                HandleResult::PopupResult(self.handle_text_sync(value))
            }
        }
    }

    /// Handle Tier 3 text sync (blur). If the value changed and we have a
    /// set_field operation, return Execute with the appropriate params.
    ///
    /// An editor on a refused creation affordance commits nothing: its text
    /// has no block to land in.
    ///
    /// **Phase 2 (Loro single-writer):** for `content` on real (non-virtual)
    /// entities, when a Loro content writer is active the per-keystroke
    /// pipeline already writes through `MutableText` → Loro →
    /// `LoroSyncController.on_loro_changed` → SQL, so the on-blur
    /// `set_field("content", …)` is a redundant second writer that races with
    /// the Loro projection — drop it (gated on [`Self::loro_content_writer`]).
    /// But when Loro is NOT the writer (SqlOnly mode: no `Cell` attaches, so
    /// the per-keystroke `vm.has_cell()` branch in `editor_view.rs` is skipped)
    /// the on-blur `set_field` is the ONLY content writer and MUST fire, else
    /// the edit is silently discarded. Virtual-entity creates (which
    /// materialize a new entity, not edit content) are unaffected, and
    /// non-content fields always go through `set_field`.
    fn handle_text_sync(&mut self, new_value: String) -> PopupResult {
        if new_value == self.original_value {
            return PopupResult::NotActive;
        }
        let Some(id) = self.edit_target_id() else {
            assert!(
                self.slot_refused(),
                "ViewEventHandler context_params missing 'id'"
            );
            return PopupResult::NotActive;
        };
        self.original_value = new_value.clone();

        if self.field == "content" && self.loro_content_writer {
            return PopupResult::NotActive;
        }

        let (Some(entity_name), Some(op_name)) = (&self.set_field_entity, &self.set_field_op)
        else {
            return PopupResult::NotActive;
        };

        let mut params = HashMap::new();
        params.insert("id".into(), Value::String(id.to_string()));
        params.insert("field".into(), Value::String(self.field.clone()));
        params.insert("value".into(), Value::String(new_value));

        PopupResult::Execute {
            entity_name: entity_name.clone(),
            op_name: op_name.clone(),
            params,
            strip_prefix_start: None,
        }
    }

    /// Forward keyboard events to the active popup (if any).
    pub fn on_key(&mut self, key: MenuKey) -> PopupResult {
        if self.popup.is_active() {
            return self.popup.on_key(key);
        }
        PopupResult::NotActive
    }

    /// Forward a pointer selection of the row at `index`, which the frontend
    /// painted showing `expected_id`, to the active popup.
    pub fn on_item_clicked(&mut self, index: usize, expected_id: &str) -> PopupResult {
        if self.popup.is_active() {
            return self.popup.select_index(index, expected_id);
        }
        PopupResult::NotActive
    }

    /// Whether any overlay (popup menu, autocomplete, etc.) is currently
    /// active.
    pub fn is_overlay_active(&self) -> bool {
        self.popup.is_active()
    }
}

/// Result of handling a ViewEvent.
///
/// Distinguished from `PopupResult` because activation returns a signal
/// that the GPUI layer needs to watch for item updates.
pub enum HandleResult {
    /// A popup was just activated. The signal should be watched via
    /// `cx.spawn` + `for_each` + `cx.notify()`.
    Activated {
        signal: std::pin::Pin<
            Box<
                dyn futures_signals::signal::Signal<Item = Vec<crate::popup_menu::PopupItem>>
                    + Send,
            >,
        >,
    },
    /// A regular popup result (no new signal to watch).
    PopupResult(PopupResult),
}

impl std::fmt::Debug for HandleResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HandleResult::Activated { .. } => write!(f, "Activated {{ signal: ... }}"),
            HandleResult::PopupResult(r) => write!(f, "PopupResult({:?})", r),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reactive::StubBuilderServices;

    /// Regression guard for the `BuilderServices` refactor. If `doc_link`
    /// activation returns `NotActive` after `set_async_context`, the
    /// `services` handle was lost somewhere between here and the
    /// `LinkProvider` (the refactor reintroduced exactly this kind of
    /// regression before this test existed).
    #[test]
    fn doc_link_trigger_activates_when_services_are_set() {
        let mut h = ViewEventHandler::new(Vec::new(), HashMap::new(), "content".into(), "".into());

        // Before set_async_context: doc_link returns NotActive.
        let result = h.handle(ViewEvent::TriggerFired {
            action: "doc_link".into(),
            filter_text: "foo".into(),
            prefix_start: 0,
            prefix_len: 2,
        });
        assert!(
            matches!(result, HandleResult::PopupResult(PopupResult::NotActive)),
            "doc_link must be NotActive before services are wired: got {:?}",
            result
        );

        // After set_async_context with a StubBuilderServices (no backend,
        // popup_query returns Err — but the handler doesn't care about the
        // query result, only that a provider could be constructed and the
        // popup activated).
        h.set_async_context(Arc::new(StubBuilderServices::new()));

        let result = h.handle(ViewEvent::TriggerFired {
            action: "doc_link".into(),
            filter_text: "foo".into(),
            prefix_start: 0,
            prefix_len: 2,
        });
        assert!(
            matches!(result, HandleResult::Activated { .. }),
            "doc_link must Activate after services are wired: got {:?}",
            result
        );
    }
}
