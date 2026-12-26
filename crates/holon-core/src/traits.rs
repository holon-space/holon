//! Core datasource traits
//!
//! This module provides traits for datasource operations.
//! These traits are designed to work with external datasources that provide
//! both read and write capabilities.

use std::collections::HashMap;
use std::fmt;

use async_trait::async_trait;
use chrono::DateTime;
use chrono::Utc;
use holon_api::Change;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::Operation;
use holon_api::OperationDescriptor;
use holon_api::StreamPosition;
use holon_api::Tags;
use holon_api::Value;
use holon_api::render_types::Placement;
use serde::Deserialize;
use serde::Serialize;

use crate::cell_registry::EntityCellRegistryExt;

// Define Result type using Send + Sync for error
pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Write provenance — which system originated a write.
///
/// Threaded through the `OperationProvider::*_with_origin` write API and
/// persisted on the `_change_origin` CDC column so the inbound direction can
/// echo-suppress its own writes (e.g. the Loro→SQL projection tags its writes
/// `EventOrigin::Loro`).
///
/// @c4 code
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventOrigin {
    Loro,
    Org,
    Ui,
    Other(String),
}

impl EventOrigin {
    pub fn as_str(&self) -> &str {
        match self {
            EventOrigin::Loro => "loro",
            EventOrigin::Org => "org",
            EventOrigin::Ui => "ui",
            EventOrigin::Other(s) => s.as_str(),
        }
    }

    pub fn parse_str(s: &str) -> Self {
        match s {
            "loro" => EventOrigin::Loro,
            "org" => EventOrigin::Org,
            "ui" => EventOrigin::Ui,
            other => EventOrigin::Other(other.to_string()),
        }
    }
}

/// One operation in a batch write, with its ordering position carried as a
/// TYPED field structurally separate from the data `params` map.
///
/// `position` is `Some` only when the op mints a placement (a `create`/`place`
/// whose sibling set had to be re-keyed to open an insertable slot). The
/// re-keys live inside the
/// [`MintedPosition`](crate::block_ordering::MintedPosition), NOT as a `String`
/// key in `params`, so a peer- or MCP-supplied property can never become a
/// re-key instruction to the writer (ADR 0030 D4, amended; Ruling B). The
/// Loro→SQL projection therefore constructs every `BatchOp` with `position:
/// None` — it never mints re-keys, so an attacker-controlled
/// re-key is unrepresentable on that path, not merely filtered.
#[derive(Debug)]
pub struct BatchOp {
    pub op_name: String,
    pub params: holon_api::StorageEntity,
    pub position: Option<crate::block_ordering::MintedPosition>,
}

impl BatchOp {
    /// A data-only op (`update`/`delete`, or a `create`/`place` whose sibling
    /// set was already an insertable sequence). No re-keys.
    pub fn data(op_name: impl Into<String>, params: holon_api::StorageEntity) -> Self {
        Self {
            op_name: op_name.into(),
            params,
            position: None,
        }
    }

    /// A placement op carrying a minted position (its `sort_key` + the sibling
    /// re-keys the key is expressed against).
    pub fn placed(
        op_name: impl Into<String>,
        params: holon_api::StorageEntity,
        position: crate::block_ordering::MintedPosition,
    ) -> Self {
        Self {
            op_name: op_name.into(),
            params,
            position: Some(position),
        }
    }
}

/// Common operation provider interface.
///
/// Providers that support entity operations implement this trait.
/// The `*_with_origin` variants allow callers to tag writes with their
/// provenance so the inverse sync direction can skip echoes.
///
/// @c4 code
/// @c4 uses OperationResult "operation outcome" "returns"
#[async_trait]
pub trait OperationProvider: Send + Sync {
    /// Get all operations this provider supports
    fn operations(&self) -> Vec<OperationDescriptor>;

    /// Find operations that can be executed with given arguments
    fn find_operations(
        &self,
        entity_name: &EntityName,
        available_args: &[String],
    ) -> Vec<OperationDescriptor> {
        self.operations()
            .into_iter()
            .filter(|op| {
                if op.entity_name != *entity_name {
                    return false;
                }
                op.required_params
                    .iter()
                    .all(|p| available_args.contains(&p.name))
            })
            .collect()
    }

    /// Execute an operation
    async fn execute_operation(
        &self,
        entity_name: &EntityName,
        op_name: &str,
        params: holon_api::StorageEntity,
    ) -> Result<OperationResult>;

    /// Get the last created entity ID (if any). Default returns `None`.
    fn get_last_created_id(&self) -> Option<String> {
        None
    }

    /// The operations of this provider that only a direct user gesture in a
    /// frontend ([`holon_api::OpOrigin::User`]) may run. The dispatcher refuses
    /// every other origin before the provider runs.
    fn user_gesture_only_ops(&self) -> &'static [&'static str] {
        &[]
    }

    /// The identity minter for this provider, present **only** when this
    /// provider is the Turso block-identity authority (ADR 0029 D1c: the active
    /// consolidator selects the mint EXECUTOR, never the id VALUE). Mirrors
    /// `order_key_minter`: default `None`; the SqlOperationProvider overrides
    /// to `Some(self)`. A `create` that omits an id (mint a fresh
    /// unique-random one) or supplies a derived one (recognize it against
    /// its holder, D1b) reaches minting through this seam — fail-loud when
    /// the mode that should own it returns `None`.
    fn identity_minter(&self) -> Option<&dyn holon_api::identity_minting::IdentityMinting> {
        None
    }

    /// The batch-rollback capability of this provider, present only on a
    /// block CRUD authority whose store can be carried back to an earlier
    /// version (the CRDT one). Mirrors [`Self::identity_minter`]: default
    /// `None`, and a caller handed `None` owes its user a partial-apply
    /// disclosure instead of a silent half-write.
    fn batch_rollback(&self) -> Option<&dyn crate::batch_rollback::BatchRollback> {
        None
    }

    /// Read the currently-stored `(content, marks)` of a block row, for the
    /// CRUD authority that owns block state.
    ///
    /// The dispatcher's live-edit mark-extraction follow-up (links increment 3)
    /// uses this to decide whether a `set_field("content")` actually CHANGED
    /// the block's mark set — comparing the newly extracted marks against
    /// ground truth instead of nulling marks blindly on every content
    /// commit.
    ///
    /// - `Ok(Some((content, marks)))` — the stored stripped-label `content` and
    ///   the `marks` column value (`Value::Null` when the block has no marks).
    /// - `Ok(None)` — this provider does NOT own readable block state (the
    ///   structural-ops providers and test stubs). Callers MUST treat `None` as
    ///   UNKNOWN and fail safe: never null a block's marks on the strength of
    ///   an unreadable prior state.
    async fn read_block_content_marks(&self, _: &str) -> Result<Option<(String, Value)>> {
        Ok(None)
    }
}

/// The single backend that owns block CRUD (set_field / create / update /
/// delete) for a given session — the *authority* whose store is the source of
/// truth, distinct from the structural-ops providers that also live in the
/// `dyn OperationProvider` set.
///
/// The composition root registers exactly one of these per mode (the Loro
/// provider when a CRDT backend is enabled, the SQL provider in SqlOnly mode)
/// so consumers like the org file-sync wiring pick the CRUD authority by
/// resolving this marker — never by naming a concrete backend type. Absent in
/// SqlOnly when the consumer already holds the SQL provider locally.
pub struct CrudAuthority(pub std::sync::Arc<dyn OperationProvider>);

/// Origin-tagged write capability — execute operations while preserving the
/// originating [`EventOrigin`] for CDC echo-suppression.
///
/// Split out of [`OperationProvider`] because preserving write provenance is a
/// genuine precondition of the projection write paths (Loro→SQL, Org→SQL), not
/// a property every provider has. While these lived on `OperationProvider` with
/// a default that delegated to the non-origin variant, any caller handed a
/// provider that didn't override them would *silently drop the origin*.
/// Requiring this trait at those call sites turns "I preserve write origin"
/// into a checked obligation: a provider that can't tag writes won't typecheck
/// where one is needed. The two methods are deliberately required (no default)
/// so opting in is explicit.
#[async_trait]
pub trait OriginTaggedWrites: OperationProvider {
    /// Execute a single operation and tag the resulting events with `origin`.
    async fn execute_operation_with_origin(
        &self,
        entity_name: &EntityName,
        op_name: &str,
        params: holon_api::StorageEntity,
        origin: EventOrigin,
    ) -> Result<OperationResult>;

    /// Execute a batch of operations and tag the resulting events with
    /// `origin`. Each [`BatchOp`] carries its ordering position typed, so
    /// re-keys never ride the `params` map.
    async fn execute_batch_with_origin(
        &self,
        entity_name: &EntityName,
        operations: Vec<BatchOp>,
        origin: EventOrigin,
    ) -> Result<Vec<OperationResult>>;
}

/// Build the response payload for a structural focus-mover (`split_block` /
/// `join_block`): the block focus should move to, plus the initial caret
/// offset. The frontend reads this off the op result and moves the in-memory
/// focus authority in process (ADR 0010) — keys must match
/// `holon-frontend::reactive::structural_focus_target` (`block_id`,
/// `cursor_offset`).
fn focus_response(block_id: &str, cursor_offset: i64) -> Value {
    Value::Object(HashMap::from([
        ("block_id".to_string(), Value::String(block_id.to_string())),
        ("cursor_offset".to_string(), Value::Integer(cursor_offset)),
    ]))
}

/// Information about a completion state including progress percentage
///
/// This struct provides metadata about task completion states to enable
/// progress visualization in the frontend.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CompletionStateInfo {
    /// The state name (e.g., "TODO", "DOING", "DONE")
    pub state: String,
    /// Progress percentage from 0.0 to 100.0
    pub progress: f64,
    /// Whether this is a "done" state (completed)
    pub is_done: bool,
    /// Whether this is an "active" state (in progress)
    pub is_active: bool,
}

impl holon_api::InputType for CompletionStateInfo {
    const TYPE_NAME: &'static str = "TaskState";
}

/// Represents the undo classification of an operation.
///
/// Every provider result MUST carry a deliberate classification — either a
/// concrete inverse ([`UndoAction::Undo`]) or an explicit
/// [`UndoAction::DeclaredIrreversible`] naming *why* it cannot be undone. The
/// third variant, [`UndoAction::Undeclared`], is the loud-failure default: a
/// result that reaches the engine still `Undeclared` is a programming error
/// (an arm that forgot to classify), not a silent no-op.
#[derive(Debug, Clone)]
pub enum UndoAction {
    /// The operation can be undone by executing the contained inverse
    /// operation.
    Undo(Operation),
    /// The operation is deliberately not undoable; the reason is greppable and
    /// user-surfaceable (e.g. "split_block: inverse not yet implemented").
    DeclaredIrreversible(&'static str),
    /// No classification was made. Reaching the engine in this state is a loud
    /// error — providers must choose `Undo` or `DeclaredIrreversible`.
    Undeclared,
}

impl UndoAction {
    /// Convert to Option<Operation>.
    // ALLOW(compatibility): legitimate Option<Operation> bridge consumed by
    // the macro-generated dispatcher; not a removable shim.
    pub fn into_option(self) -> Option<Operation> {
        match self {
            UndoAction::Undo(op) => Some(op),
            UndoAction::DeclaredIrreversible(_) | UndoAction::Undeclared => None,
        }
    }

    /// Check if this action is reversible
    pub fn is_reversible(&self) -> bool {
        matches!(self, UndoAction::Undo(_))
    }

    /// Whether the provider forgot to classify (loud-error condition).
    pub fn is_undeclared(&self) -> bool {
        matches!(self, UndoAction::Undeclared)
    }
}

impl From<Operation> for UndoAction {
    fn from(op: Operation) -> Self {
        UndoAction::Undo(op)
    }
}

impl From<Option<Operation>> for UndoAction {
    fn from(opt: Option<Operation>) -> Self {
        match opt {
            Some(op) => UndoAction::Undo(op),
            None => UndoAction::DeclaredIrreversible("inverse not provided"),
        }
    }
}

/// Whether a [`FieldDelta`] names a scalar (entity, field) the undo staleness
/// reader can `SELECT` back from the projection table (`Readable`), or an
/// edge/junction write that has NO readable column so it must be excluded from
/// [`Precondition`](crate::undo::Precondition) fingerprints while still flowing
/// into the history relation (`HistoryOnly`).
///
/// Parse-don't-validate: the delta itself carries the proof of which
/// fingerprinting is legal, so `Precondition::forward`/`inverse` never emit a
/// `SELECT <edge-field> FROM block_raw` the row table cannot answer (the edge
/// lives in a junction table). `#[serde(default)]` on the field keeps this
/// backward-compatible — a persisted delta with no fingerprint reads back as
/// `Readable`, the historical behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum DeltaFingerprint {
    /// The (entity, field) is a real projected scalar column: fingerprint it.
    #[default]
    Readable,
    /// The change is an edge/junction write with no readable column: record it
    /// in history, but never put it in a staleness precondition.
    HistoryOnly,
    /// A text a person typed: its inverse finds its place in whatever text is
    /// stored then, so only the entity itself has to be there still.
    EntityExists,
}

/// Represents a single field change with old and new values.
/// Used for change propagation (cache/sync), NOT for undo.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FieldDelta {
    pub entity_id: String,
    pub field: String,
    pub old_value: Value,
    pub new_value: Value,
    /// Whether this delta may be fingerprinted for undo staleness. Defaults to
    /// [`DeltaFingerprint::Readable`] (both for `FieldDelta::new` and for
    /// deserialization of pre-fingerprint persisted entries).
    #[serde(default)]
    pub fingerprint: DeltaFingerprint,
}

impl FieldDelta {
    pub fn new(
        entity_id: impl Into<String>,
        field: impl Into<String>,
        old_value: Value,
        new_value: Value,
    ) -> Self {
        Self {
            entity_id: entity_id.into(),
            field: field.into(),
            old_value,
            new_value,
            fingerprint: DeltaFingerprint::Readable,
        }
    }

    /// A delta over an edge/junction field with no readable projection column
    /// (e.g. `tags`): recorded in history, but excluded from undo staleness
    /// preconditions so no invalid `SELECT <field> FROM block_raw` is
    /// generated.
    pub fn history_only(
        entity_id: impl Into<String>,
        field: impl Into<String>,
        old_value: Value,
        new_value: Value,
    ) -> Self {
        Self {
            entity_id: entity_id.into(),
            field: field.into(),
            old_value,
            new_value,
            fingerprint: DeltaFingerprint::HistoryOnly,
        }
    }
}

impl FieldDelta {
    /// The change of a text by the letters a person typed.
    pub fn typed_text(
        entity_id: impl Into<String>,
        field: impl Into<String>,
        old_value: Value,
        new_value: Value,
    ) -> Self {
        Self {
            fingerprint: DeltaFingerprint::EntityExists,
            ..Self::new(entity_id, field, old_value, new_value)
        }
    }
}

pub use holon_api::operation_engine::Delivery;

/// Result of an operation, containing changes for propagation and undo action.
///
/// - `changes`: Field-level changes for propagation to cache/sync systems
/// - `undo`: Semantic undo operation (same code path as forward)
/// - `follow_ups`: Operations to execute after this one completes (e.g., cursor
///   update after split)
///
/// @c4 code
#[derive(Debug, Clone)]
pub struct OperationResult {
    pub changes: Vec<FieldDelta>,
    pub undo: UndoAction,
    /// Whether the effect is proven to have landed. Every local operation is
    /// `Proven`; only a connector whose sidecar declares an outcome mapping
    /// can report otherwise.
    pub delivery: Delivery,
    /// Optional response payload from the operation (e.g. MCP tool call
    /// results). Non-MCP providers return `None`.
    pub response: Option<Value>,
    /// Operations to execute after this one completes successfully.
    /// Used for side-effects like updating editor cursor after split_block.
    /// The dispatcher executes these in order after the main operation.
    #[doc(hidden)]
    pub follow_ups: Vec<Operation>,
}

impl OperationResult {
    /// Create a reversible operation result
    pub fn new(changes: Vec<FieldDelta>, undo_operation: Operation) -> Self {
        Self {
            changes,
            undo: UndoAction::Undo(undo_operation),
            response: None,
            follow_ups: vec![],
            delivery: Delivery::Proven,
        }
    }

    /// Create a deliberately-irreversible operation result with a default
    /// reason. Behaviour-preserving replacement for the former silent
    /// "no undo entry" path; the classification is now visible and greppable
    /// (`UndoAction::DeclaredIrreversible`). Use
    /// [`Self::declared_irreversible`] to name the specific reason.
    pub fn irreversible(changes: Vec<FieldDelta>) -> Self {
        Self::declared_irreversible(changes, "inverse not yet implemented")
    }

    /// Create an irreversible result naming *why* it cannot be undone.
    pub fn declared_irreversible(changes: Vec<FieldDelta>, reason: &'static str) -> Self {
        Self {
            changes,
            undo: UndoAction::DeclaredIrreversible(reason),
            response: None,
            follow_ups: vec![],
            delivery: Delivery::Proven,
        }
    }

    // ALLOW(compatibility): bridge from a legacy UndoAction-shaped path
    // still consumed by macro-generated code; deletion needs upstream
    // macro work, not a one-line refactor.
    pub fn from_undo(undo: UndoAction) -> Self {
        Self {
            changes: Vec::new(),
            undo,
            response: None,
            follow_ups: vec![],
            delivery: Delivery::Proven,
        }
    }

    /// Attach a response payload to this result
    pub fn with_response(mut self, response: Value) -> Self {
        self.response = Some(response);
        self
    }

    /// Add follow-up operations to execute after the main operation.
    pub fn with_follow_ups(mut self, follow_ups: Vec<Operation>) -> Self {
        self.follow_ups = follow_ups;
        self
    }
}

impl From<UndoAction> for OperationResult {
    fn from(undo: UndoAction) -> Self {
        OperationResult::from_undo(undo)
    }
}

pub type CreateResult = (String, OperationResult);

/// An outdent of a direct page child refused because the block would escape
/// its page container (ADR 0028 D1). An expected refusal the user is told
/// about, not an application error.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "Cannot outdent a direct child of a page: block {block} would escape its page container \
     (ADR 0028 D1). Move it elsewhere instead."
)]
pub struct PageBoundaryRefused {
    pub block: EntityUri,
}

/// Error raised when a trait's dispatch helper does not recognize an operation
/// name.
#[derive(Debug)]
pub struct UnknownOperationError {
    trait_name: String,
    operation: String,
}

impl UnknownOperationError {
    pub fn new(trait_name: &str, operation: &str) -> Self {
        Self {
            trait_name: trait_name.to_string(),
            operation: operation.to_string(),
        }
    }

    /// Helper for callers that need to keep matching logic in one place.
    pub fn is_unknown(err: &(dyn std::error::Error + 'static)) -> bool {
        err.downcast_ref::<UnknownOperationError>().is_some()
    }
}

impl fmt::Display for UnknownOperationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Unknown operation: {} for trait {}",
            self.operation, self.trait_name
        )
    }
}

impl std::error::Error for UnknownOperationError {}

// MaybeSendSync: Send + Sync on all targets. Historically this was relaxed
// to {} on wasm, but the wasm32 browser demo uses Arc/Mutex-backed types and
// keeping Send+Sync unifies async_trait across targets.
pub trait MaybeSendSync: Send + Sync {}
impl<T: Send + Sync + ?Sized> MaybeSendSync for T {}

/// Entities that support hierarchical tree structure
pub trait BlockEntity: MaybeSendSync {
    /// Get the entity's unique identifier
    fn id(&self) -> &EntityUri;

    fn parent_id(&self) -> Option<&EntityUri>;

    /// The parent as it is STORED — a block, or the no-parent root sentinel.
    ///
    /// [`parent_id`](Self::parent_id) narrows this to `block:` parents because
    /// its callers feed the answer straight back into `get_by_id`. A move needs
    /// the unnarrowed value: a block whose parent is the sentinel sits AT the
    /// root, which is a placement it must be able to leave again.
    fn stored_parent(&self) -> EntityUri;

    /// Get the block content (text content of the block)
    fn content(&self) -> &str;

    /// The block's inline marks (`[[link]]`, `*bold*`, …), if any. Default
    /// `None` keeps synthetic test stores that don't model marks working;
    /// production block entities override to return their stored set so
    /// structural ops (`split_block`) can partition marks across the split.
    fn marks(&self) -> Option<&[holon_api::MarkSpan]> {
        None
    }

    /// Every field this entity holds, for a step that has to give the line
    /// back.
    fn whole_line(&self) -> holon_api::Block;

    /// Tags attached to this block. The literal `"Page"` tag marks the
    /// block as a page (org file root).
    fn tags(&self) -> Tags;

    /// Whether this block is a page (its `tags` contains `"Page"`).
    fn is_page(&self) -> bool {
        self.tags().contains(holon_api::PAGE_TAG)
    }

    /// Whether this block's children are hidden in the outline
    /// (`block.collapsed`, document state since the 2026-07-11 ruling).
    /// Synthetic test substrates that model no collapse render expanded.
    fn collapsed(&self) -> bool {
        false
    }
}

/// Entities that support task management (completion, priority, etc.)
pub trait TaskEntity: MaybeSendSync {
    fn completed(&self) -> bool;
    fn priority(&self) -> Option<i64>;
    fn due_date(&self) -> Option<DateTime<Utc>>;
}

/// CRUD operations provider (fire-and-forget to external system)
///
/// Provides create, update, and delete operations. Changes are confirmed
/// via ChangeNotifications streams, not return values.
// ALLOW(compatibility): the trait name is fixed by the macro-generated
// dispatcher in holon-macros; renaming requires a coordinated macro +
// trait change, not a one-line edit.
#[holon_macros::operations_trait]
#[async_trait]
pub trait CrudOperations<T>: MaybeSendSync
where
    T: MaybeSendSync + 'static,
{
    /// Set single field (returns changes and inverse operation for undo)
    /// Note: affected_fields is determined dynamically based on the field
    /// parameter
    ///
    /// The arcs are the STATIC over-approximation of that dynamic choice: the
    /// closed intent vocabulary `BlockWriteField::parse` admits, plus the two
    /// edge fields the edge-field writers route through here. `reads` mirrors
    /// `emits` because the inverse this returns carries the place's prior
    /// value, so every place it may write it first reads.
    #[holon_macros::boundary_behavior(private_only)]
    #[holon_macros::reads("block.id", "block.content", "block.content_type")]
    #[holon_macros::reads("block.source_language", "block.source_name")]
    #[holon_macros::reads("block.marks", "block.collapsed", "block.widget_only")]
    #[holon_macros::reads("block.block_type", "block.properties")]
    #[holon_macros::reads("block.tags", "block.task_state", "block.parent_id")]
    #[holon_macros::reads("block.requires", "block.advice_suppressed")]
    #[holon_macros::reads("block.sort_key", "block.contributes_to")]
    #[holon_macros::emits("block.content", "block.content_type")]
    #[holon_macros::emits("block.source_language", "block.source_name")]
    #[holon_macros::emits("block.marks", "block.collapsed", "block.widget_only")]
    #[holon_macros::emits("block.block_type", "block.properties")]
    #[holon_macros::emits("block.tags", "block.task_state")]
    #[holon_macros::emits("block.requires", "block.advice_suppressed")]
    #[holon_macros::emits(excluded("block.parent_id", "private: placement owns it"))]
    #[holon_macros::emits(excluded("block.sort_key", "private: placement owns it"))]
    #[holon_macros::emits(excluded("block.after_block_id", "a positional anchor, not a column"))]
    #[holon_macros::marking_delta(
        block(structural = relocates, text = produces, existence = reads),
        varies_by("field")
    )]
    async fn set_field(&self, id: &str, field: &str, value: Value) -> Result<OperationResult>;

    /// Create new entity (returns new ID, changes, and inverse operation for
    /// undo).
    ///
    /// The block's ordering placement is NOT a field here: the store-owner impl
    /// (`SqlBlockOperations`) mints its `sort_key` and any sibling re-keys
    /// itself — anchored on the `after_block_id` positional-intent param when
    /// present, else appended — and threads them TYPED (a `MintedPosition`)
    /// into the concrete writer's transaction. Re-keys therefore never ride
    /// a `String` key in `fields` (ADR 0030 D4, amended; Ruling B).
    /// `fields` is open — every caller builds it over `EdgeField::ALL` plus the
    /// column vocabulary — so `emits` is every declarable place a seeded row
    /// may carry. `reads` is the sibling placement the ordering authority
    /// consults to mint the new key.
    #[holon_macros::boundary_behavior(private_only)]
    #[holon_macros::reads("block.id", "block.parent_id", "block.sort_key")]
    #[holon_macros::reads("block.content", "block.content_type")]
    #[holon_macros::reads("block.source_language", "block.source_name")]
    #[holon_macros::reads("block.marks", "block.collapsed", "block.widget_only")]
    #[holon_macros::reads("block.block_type", "block.properties")]
    #[holon_macros::reads("block.tags", "block.task_state")]
    #[holon_macros::reads("block.requires", "block.advice_suppressed")]
    #[holon_macros::reads("block.contributes_to")]
    #[holon_macros::emits("block.id", "block.parent_id", "block.sort_key")]
    #[holon_macros::emits("block.content", "block.content_type")]
    #[holon_macros::emits("block.source_language", "block.source_name")]
    #[holon_macros::emits("block.marks", "block.collapsed", "block.widget_only")]
    #[holon_macros::emits("block.block_type", "block.properties")]
    #[holon_macros::emits("block.tags", "block.task_state")]
    #[holon_macros::emits("block.requires", "block.advice_suppressed")]
    #[holon_macros::emits("block.contributes_to")]
    #[holon_macros::emits(excluded("block.after_block_id", "a positional anchor, not a column"))]
    #[holon_macros::marking_delta(block(structural = produces, text = produces, existence = produces))]
    async fn create(
        &self,
        fields: crate::storage::types::StorageEntity,
    ) -> Result<(String, OperationResult)>;

    /// Delete entity (returns changes and inverse operation for undo)
    ///
    /// The whole row leaves, so every declarable place is an out-arc even
    /// though no value is assigned to any of them, and every one is also read:
    /// the inverse this returns restores the full row and its edge sets.
    /// `text = untouched` in the delta half is the coarser statement that no
    /// text is rewritten, not that the cell survives.
    #[holon_macros::boundary_behavior(private_only)]
    #[holon_macros::reads("block.id", "block.parent_id", "block.sort_key")]
    #[holon_macros::reads("block.content", "block.content_type")]
    #[holon_macros::reads("block.source_language", "block.source_name")]
    #[holon_macros::reads("block.marks", "block.collapsed", "block.widget_only")]
    #[holon_macros::reads("block.block_type", "block.properties")]
    #[holon_macros::reads("block.tags", "block.task_state")]
    #[holon_macros::reads("block.requires", "block.advice_suppressed")]
    #[holon_macros::reads("block.contributes_to")]
    #[holon_macros::emits("block.id", "block.parent_id", "block.sort_key")]
    #[holon_macros::emits("block.content", "block.content_type")]
    #[holon_macros::emits("block.source_language", "block.source_name")]
    #[holon_macros::emits("block.marks", "block.collapsed", "block.widget_only")]
    #[holon_macros::emits("block.block_type", "block.properties")]
    #[holon_macros::emits("block.tags", "block.task_state")]
    #[holon_macros::emits("block.requires", "block.advice_suppressed")]
    #[holon_macros::emits("block.contributes_to")]
    #[holon_macros::marking_delta(block(structural = consumes, text = untouched, existence = produces))]
    async fn delete(&self, id: &str) -> Result<OperationResult>;

    /// Get operations metadata (automatically delegates to entity type)
    fn operations(&self) -> Vec<OperationDescriptor>
    where
        T: OperationRegistry,
    {
        T::all_operations()
    }
}

/// Trait for aggregating operation metadata from multiple trait sources
///
/// Entity types implement this trait to declare which operations they support.
/// The implementation aggregates operations from all applicable traits:
/// - `CrudOperations` operations (set_field, create, delete)
/// - `BlockOperations` operations (if entity implements `BlockEntity`)
/// - `TaskOperations` operations (if entity implements `TaskEntity`)
pub trait OperationRegistry: MaybeSendSync {
    /// Returns all operations supported by this entity type
    fn all_operations() -> Vec<OperationDescriptor>;

    /// Returns the entity name for this registry (e.g., "todoist_task",
    /// "block")
    fn entity_name() -> &'static str;

    /// Returns the short name for this entity type (e.g., "task", "project")
    /// Used for generating entity-typed parameters like "task_id", "project_id"
    /// Returns None if not specified in the entity attribute
    fn short_name() -> Option<&'static str> {
        None
    }
}

/// Read-only data access (from cache)
#[async_trait]
pub trait DataSource<T>: MaybeSendSync
where
    T: MaybeSendSync + 'static,
{
    async fn get_all(&self) -> Result<Vec<T>>;
    async fn get_by_id(&self, id: &str) -> Result<Option<T>>;

    // Helper queries (default implementations)
    async fn get_children(&self, parent_id: &EntityUri) -> Result<Vec<T>>
    where
        T: BlockEntity,
    {
        let all_items: Vec<T> = self.get_all().await?;
        Ok(all_items
            .into_iter()
            .filter(|t: &T| t.parent_id() == Some(parent_id))
            .collect())
    }

    /// Get all descendants of a parent (recursive). Default uses iterative BFS
    /// over `get_children()`. Implementations may override with a recursive
    /// CTE.
    async fn get_descendants(&self, parent_id: &EntityUri) -> Result<Vec<T>>
    where
        T: BlockEntity,
    {
        let mut result = Vec::new();
        let mut queue = vec![parent_id.clone()];
        while let Some(pid) = queue.pop() {
            let children = self.get_children(&pid).await?;
            for child in children {
                queue.push(child.id().clone());
                result.push(child);
            }
        }
        Ok(result)
    }
}

/// Read-only query helpers for navigating block hierarchies
#[async_trait]
pub trait BlockQueryHelpers<T>: DataSource<T>
where
    T: BlockEntity + MaybeSendSync + 'static,
{
    /// Return the children of `parent_id` in authoritative sibling order.
    ///
    /// This is the single ordering primitive of the block domain: sibling
    /// order is a property of the parent→children relation, not of any
    /// per-block encoding (see ADR 0005). Each backend implements it from
    /// its internal ordering (Loro fractional index, SQL `ORDER BY
    /// sort_key`, in-memory child list); the encoding never leaks onto the
    /// domain entity. All sibling navigation below is defined in terms of
    /// list position within this result.
    async fn children_ordered(&self, parent_id: &EntityUri) -> Result<Vec<T>>;

    /// Get all siblings of a block (excluding itself), in sibling order.
    async fn get_siblings(&self, block_id: &EntityUri) -> Result<Vec<T>> {
        let block: T = self
            .get_by_id(block_id.as_str())
            .await?
            .ok_or_else(|| anyhow::anyhow!("Block not found"))?;

        let siblings: Vec<T> = if let Some(pid) = block.parent_id() {
            self.children_ordered(pid).await?
        } else {
            return Ok(vec![]);
        };

        Ok(siblings
            .into_iter()
            .filter(|s: &T| s.id() != block_id)
            .collect())
    }

    /// Get the previous sibling (the child immediately before `block_id` in
    /// its parent's ordered child list).
    async fn get_prev_sibling(&self, block_id: &EntityUri) -> Result<Option<T>> {
        let block: T = self
            .get_by_id(block_id.as_str())
            .await?
            .ok_or_else(|| anyhow::anyhow!("Block not found"))?;

        let siblings: Vec<T> = if let Some(pid) = block.parent_id() {
            self.children_ordered(pid).await?
        } else {
            return Ok(None);
        };

        let pos = siblings.iter().position(|s: &T| s.id() == block_id);
        Ok(pos
            .and_then(|i| i.checked_sub(1))
            .and_then(|i| siblings.into_iter().nth(i)))
    }

    /// Get the next sibling (the child immediately after `block_id` in its
    /// parent's ordered child list).
    async fn get_next_sibling(&self, block_id: &EntityUri) -> Result<Option<T>> {
        let block: T = self
            .get_by_id(block_id.as_str())
            .await?
            .ok_or_else(|| anyhow::anyhow!("Block not found"))?;

        let siblings: Vec<T> = if let Some(pid) = block.parent_id() {
            self.children_ordered(pid).await?
        } else {
            return Ok(None);
        };

        let pos = siblings.iter().position(|s: &T| s.id() == block_id);
        Ok(pos.and_then(|i| siblings.into_iter().nth(i + 1)))
    }

    /// Get the first child of a parent (first in ordered child list).
    async fn get_first_child(&self, parent_id: Option<&EntityUri>) -> Result<Option<T>> {
        let children: Vec<T> = if let Some(pid) = parent_id {
            self.children_ordered(pid).await?
        } else {
            return Ok(None);
        };
        Ok(children.into_iter().next())
    }

    /// Get the last child of a parent (last in ordered child list).
    async fn get_last_child(&self, parent_id: Option<&EntityUri>) -> Result<Option<T>> {
        let children: Vec<T> = if let Some(pid) = parent_id {
            self.children_ordered(pid).await?
        } else {
            return Ok(None);
        };
        Ok(children.into_iter().last())
    }
}

/// The store that accepts the writes of a free-standing type: the composition
/// root binds the one its mode uses (Loro store on, or SQL).
#[async_trait]
pub trait TypeWriteAuthority: MaybeSendSync {
    fn for_type(
        &self,
        type_def: &holon_api::TypeDefinition,
    ) -> Result<std::sync::Arc<dyn OperationProvider>>;

    /// The fields of entity `id` as this authority holds it now, or `None` when
    /// it holds no such entity. A read-modify-write reads here, never from a
    /// projection, which lags the write it must build on.
    async fn read(
        &self,
        type_def: &holon_api::TypeDefinition,
        id: &str,
    ) -> Result<Option<holon_api::StorageEntity>>;

    /// Every entity of the type this authority holds now, in the shape
    /// [`Self::read`] returns one. A write decided over a whole table reads
    /// here, for the same reason.
    async fn read_all(
        &self,
        type_def: &holon_api::TypeDefinition,
    ) -> Result<Vec<holon_api::StorageEntity>>;

    /// Keep `type_def` beside the rows this authority holds, so the next boot
    /// can declare the type again. Storing a name again replaces its
    /// definition.
    async fn store_definition(&self, type_def: &holon_api::TypeDefinition) -> Result<()>;

    /// Every entry the store holds, by key: the definitions that parse, and
    /// the entries that do not. An `Err` means the store itself cannot be
    /// enumerated.
    async fn stored_definitions(&self) -> Result<StoredDefinitions>;
}

/// What [`TypeWriteAuthority::stored_definitions`] found, both lists in key
/// order.
#[derive(Debug, Default)]
pub struct StoredDefinitions {
    pub readable: Vec<holon_api::TypeDefinition>,
    pub unreadable: Vec<UnreadableDefinition>,
}

/// A stored entry that is not a `TypeDefinition`. It stays stored.
#[derive(Debug)]
pub struct UnreadableDefinition {
    pub key: String,
    pub error: String,
}

/// The facts a guard may only learn from whatever ACCEPTED a write.
///
/// A store whose reads come from a projection of someone else's writes (the SQL
/// store under Loro authority) cannot answer these from its own tables: the
/// projection lands later, so a block written moments ago reads back as absent.
/// Such a store is handed one of these, resolved from the composition root, and
/// defers to it. A store that IS its own write authority needs none.
#[async_trait]
pub trait WriteAuthorityReads: MaybeSendSync {
    /// Whether the block exists at all.
    async fn block_exists(&self, id: &EntityUri) -> Result<bool>;
    /// Whether the block carries the `Page` tag.
    async fn block_is_page(&self, id: &EntityUri) -> Result<bool>;
    /// The block, or `None` when it does not exist.
    async fn block(&self, id: &EntityUri) -> Result<Option<holon_api::Block>>;
    /// `root` and every descendant: root first, parent before child, siblings
    /// in order. `None` when `root` does not exist.
    async fn subtree(&self, root: &EntityUri) -> Result<Option<Vec<holon_api::Block>>>;
    /// The ids of `parent`'s children, in sibling order. `Err` when the
    /// authority does not hold `parent`.
    async fn children(&self, parent: &EntityUri) -> Result<Vec<EntityUri>>;
    /// The page whose org file stores `id` (D197.a): in a block share its mount
    /// page, in a page share the shared page. Callers must ask this, never walk
    /// parents; the default walks because SQL's `parent_id` follows the file
    /// model.
    async fn owning_page(&self, id: &EntityUri) -> Result<OwningPage> {
        owning_page_by_hops(self, id).await
    }
    /// Whether `id` is the root of a page share on this device, which every
    /// removing op but a delete refuses. Only an authority that holds shares
    /// answers `true`.
    async fn is_share_root(&self, _: &EntityUri) -> Result<bool> {
        Ok(false)
    }
    /// Each of `around`, the sibling before `previous_of`, and each of their
    /// parents: its parent and whether it or its parent carries one of `tags`,
    /// read in a cost bounded by `around` rather than the store. `None` when
    /// the authority has no such read; the shape gate then simulates every
    /// plan that is not text-only.
    async fn tagged_neighbourhood(
        &self,
        _: &[&str],
        _: &[EntityUri],
        _: Option<&EntityUri>,
    ) -> Result<Option<TaggedNeighbourhood>> {
        Ok(None)
    }
}

/// What a write authority read of the blocks around a plan
/// ([`WriteAuthorityReads::tagged_neighbourhood`]). A question about a block
/// the read did not cover is an `Err`.
#[derive(Debug, Default, Clone)]
pub struct TaggedNeighbourhood {
    previous_sibling: Option<EntityUri>,
    parents: HashMap<EntityUri, Option<EntityUri>>,
    absent: std::collections::HashSet<EntityUri>,
    tagged: std::collections::HashSet<EntityUri>,
}

impl TaggedNeighbourhood {
    /// The sibling before the block the read was asked `previous_of`.
    pub fn previous_sibling(&self) -> Option<&EntityUri> {
        self.previous_sibling.as_ref()
    }

    pub fn set_previous_sibling(&mut self, before: EntityUri) {
        self.previous_sibling = Some(before);
    }

    /// A block the read found, with its parent; `None` for a block stored
    /// without one.
    pub fn found(&mut self, id: EntityUri, parent: Option<EntityUri>) {
        self.parents.insert(id, parent);
    }

    /// A block asked about that the authority does not hold.
    pub fn missing(&mut self, id: EntityUri) {
        self.absent.insert(id);
    }

    /// A block among those read, or their parents, that carries a tag.
    pub fn tagged(&mut self, id: EntityUri) {
        self.tagged.insert(id);
    }

    /// Whether the read answered for `id`: found it, or found it missing.
    pub fn covers(&self, id: &EntityUri) -> bool {
        self.parents.contains_key(id) || self.absent.contains(id)
    }

    /// The parent of a block the read covered; `None` when the block has no
    /// parent or the authority does not hold it.
    pub fn parent(&self, id: &EntityUri) -> Result<Option<&EntityUri>> {
        if !self.covers(id) {
            return Err(format!("{id} is outside the tagged neighbourhood that was read").into());
        }
        Ok(self.parents.get(id).and_then(Option::as_ref))
    }

    pub fn is_tagged(&self, id: &EntityUri) -> Result<bool> {
        self.parent(id)?;
        Ok(self.tagged.contains(id))
    }

    /// Whether `id` is a direct child of a tagged block.
    pub fn is_under_tagged(&self, id: &EntityUri) -> Result<bool> {
        Ok(self
            .parent(id)?
            .is_some_and(|parent| self.tagged.contains(parent)))
    }
}

/// Deeper than any real outline; reaching it means the chain cannot end.
pub const MAX_OWNING_PAGE_WALK: usize = 1024;

/// Where a block's owning document stands in the write authority.
#[derive(Clone, Debug, PartialEq)]
pub enum OwningPage {
    /// The nearest `Page`-tagged block at or above the start.
    Page(Box<holon_api::Block>),
    /// The chain reaches the root sentinel with no `Page` on it.
    NoOwner,
    /// The authority does not hold the start block.
    Absent,
    Broken(ChainBreak),
}

/// Why a parent chain names no owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChainBreak {
    /// The chain revisits this block.
    ParentCycle(EntityUri),
    /// A block names this parent, which the authority does not hold.
    MissingParent(EntityUri),
    /// Longer than [`MAX_OWNING_PAGE_WALK`].
    TooDeep,
    /// The block lives in this shared tree, whose mount the authority no
    /// longer holds.
    OrphanedShare { shared_tree_id: String },
    /// The chain reaches the mount of this shared tree, whose doc is not
    /// loaded on this device.
    SharedSubtreeNotMaterialized { shared_tree_id: String },
}

impl std::fmt::Display for ChainBreak {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChainBreak::ParentCycle(at) => write!(f, "the parent chain cycles through `{at}`"),
            ChainBreak::MissingParent(parent) => {
                write!(
                    f,
                    "the parent chain names `{parent}`, which the write authority does not hold"
                )
            }
            ChainBreak::TooDeep => {
                write!(
                    f,
                    "the parent chain is longer than {MAX_OWNING_PAGE_WALK} blocks"
                )
            }
            ChainBreak::OrphanedShare { shared_tree_id } => write!(
                f,
                "the block lives in shared tree `{shared_tree_id}`, which is no longer mounted \
                 in any page"
            ),
            ChainBreak::SharedSubtreeNotMaterialized { shared_tree_id } => write!(
                f,
                "shared tree `{shared_tree_id}` is not loaded on this device, so the page that \
                 stores it is unknown"
            ),
        }
    }
}

/// [`WriteAuthorityReads::owning_page`] as one `block` read per hop. Sound only
/// where `parent_id` follows the file model, as in the SQL projection's mounts.
pub async fn owning_page_by_hops<A: WriteAuthorityReads + ?Sized>(
    authority: &A,
    id: &EntityUri,
) -> Result<OwningPage> {
    let mut seen = std::collections::BTreeSet::new();
    let mut cur = id.clone();
    for _ in 0..MAX_OWNING_PAGE_WALK {
        if cur.is_no_parent() {
            return Ok(OwningPage::NoOwner);
        }
        if !seen.insert(cur.clone()) {
            return Ok(OwningPage::Broken(ChainBreak::ParentCycle(cur)));
        }
        let Some(block) = authority.block(&cur).await? else {
            return Ok(if cur == *id {
                OwningPage::Absent
            } else {
                OwningPage::Broken(ChainBreak::MissingParent(cur))
            });
        };
        if block.is_page() {
            return Ok(OwningPage::Page(Box::new(block)));
        }
        cur = block.parent_id.clone();
    }
    Ok(OwningPage::Broken(ChainBreak::TooDeep))
}

/// Read + write helper surface every block store opts into.
#[async_trait]
pub trait BlockDataSourceHelpers<T>: BlockQueryHelpers<T> + CrudOperations<T>
where
    T: BlockEntity + MaybeSendSync + 'static,
{
    /// Authoritative `Page`-tag check — reads the WRITE authority for the tag,
    /// NOT the possibly-lagging read projection that `get_by_id` deserializes
    /// (`Block::tags` comes from the `block` matview, which trails the
    /// block_tags edge write via CDC). Page-BOUNDARY guards (`outdent`) MUST
    /// use this: a page whose `Page` tag is committed to the store but not
    /// yet reflected in the matview would otherwise be mis-seen as a
    /// non-page, letting a child escape its page container into the
    /// enclosing page (the journals-phantom family — block_raw corruption
    /// every downstream projection then faithfully mirrors). Deliberately
    /// NOT on the `#[operations_trait]` `BlockOperations` (it is an
    /// internal guard read, not a dispatchable operation). The default
    /// falls back to the projected block, correct for stores with no
    /// separate write authority (Loro / in-memory test substrate); the SQL
    /// store overrides it to read `block_tags` directly, closing the
    /// read-snapshot window completely.
    async fn is_page_authoritative(&self, id: &EntityUri) -> Result<bool> {
        Ok(self
            .get_by_id(id.as_str())
            .await?
            .map(|b| b.is_page())
            .unwrap_or(false))
    }

    /// Authoritative existence check — the companion to
    /// [`Self::is_page_authoritative`], and for the same reason. A guard that
    /// asks "does this destination exist" must ask whatever ACCEPTED the write,
    /// not a projection the write may not have reached: under Loro authority
    /// the SQL row is written later by the outbound reconcile task, so a block
    /// created moments earlier in the same compound reads back as absent.
    ///
    /// Same placement rationale as `is_page_authoritative`: an internal guard
    /// read on `BlockDataSourceHelpers`, never a dispatchable operation. The
    /// default reads the projection, correct for a store that IS its own write
    /// authority (Loro, the in-memory test substrate); the SQL store overrides
    /// it when a separate authority is wired.
    async fn exists_authoritative(&self, id: &EntityUri) -> Result<bool> {
        Ok(self.get_by_id(id.as_str()).await?.is_some())
    }

    /// The block as the WRITE authority holds it. Structural ops (indent,
    /// outdent, split, join, moves) decide parent and slot from this and the
    /// two sibling reads below, never from `get_by_id`: a key pressed before
    /// the projection caught up with the previous key would otherwise act on
    /// the old tree. Defaults read the projection, correct for a store that IS
    /// its own write authority; the SQL store overrides them, and refuses a
    /// block only its projection holds with
    /// [`BlockNotInWriteAuthority`](crate::BlockNotInWriteAuthority).
    async fn block_authoritative(&self, id: &EntityUri) -> Result<Option<T>> {
        self.get_by_id(id.as_str()).await
    }

    /// `id`'s previous sibling in the write authority; see
    /// [`Self::block_authoritative`].
    async fn prev_sibling_authoritative(&self, id: &EntityUri) -> Result<Option<T>> {
        self.get_prev_sibling(id).await
    }

    /// `id`'s next sibling in the write authority; see
    /// [`Self::block_authoritative`].
    async fn next_sibling_authoritative(&self, id: &EntityUri) -> Result<Option<T>> {
        self.get_next_sibling(id).await
    }

    /// `id`'s descendants in the write authority, in no particular order; see
    /// [`Self::block_authoritative`].
    async fn descendants_authoritative(&self, id: &EntityUri) -> Result<Vec<T>> {
        self.get_descendants(id).await
    }

    /// Create a block AT a pre-minted
    /// [`MintedPosition`](crate::block_ordering::MintedPosition) — its
    /// `sort_key` AND the sibling re-keys the key is expressed against,
    /// carried TYPED (never as an `_order_rekeys` params key).
    /// `split_block` / `restore_split` mint a position through the
    /// `OrderKeyMinting` seam and hand it here so neither half is lost (ADR
    /// 0030 D1/D4, amended; Ruling B).
    ///
    /// The default packs the `sort_key` and delegates to
    /// [`create`](CrudOperations::create). It fails LOUD if the position
    /// displaces siblings: a store whose minter can re-key (the SQL order
    /// owner) MUST override this to apply the re-keys in the create's own
    /// transaction. Stores whose minter never displaces — the in-memory
    /// test substrate, whose `new_child_anchor` returns
    /// `MintedPosition::alone` — use the default safely.
    async fn create_at(
        &self,
        mut fields: crate::storage::types::StorageEntity,
        position: crate::block_ordering::MintedPosition,
    ) -> Result<(String, OperationResult)> {
        let (sort_key, rekeys) = position.into_parts();
        assert!(
            rekeys.is_empty(),
            "the default create_at cannot apply {} sibling re-key(s) atomically — a displacing \
             order owner must override create_at to fire them in the create's transaction",
            rekeys.len()
        );
        fields.insert("sort_key".into(), Value::String(sort_key));
        self.create(fields).await
    }

    /// Write the text and marks of `target` and make or remove `other`. A
    /// store that can fail between two writes MUST override this with one
    /// transaction.
    async fn rewrite_lines(
        &self,
        target: &EntityUri,
        text: &str,
        marks: &[holon_api::MarkSpan],
        other: StoredLine,
    ) -> Result<()> {
        match other {
            StoredLine::Create(fields, position) => {
                self.create_at(fields, position).await?;
            }
            StoredLine::Delete(id) => {
                self.delete(id.as_str()).await?;
            }
        }
        self.set_field(target.as_str(), "content", text.into())
            .await?;
        if !marks.is_empty() {
            let marks = holon_api::marks_to_json(marks).into();
            self.set_field(target.as_str(), "marks", marks).await?;
        }
        Ok(())
    }
}

/// [`OtherLine`] for a store that keeps the place of a line as a key.
///
/// [`OtherLine`]: crate::cell_registry::OtherLine
pub enum StoredLine {
    Create(
        crate::storage::types::StorageEntity,
        crate::block_ordering::MintedPosition,
    ),
    Delete(EntityUri),
}

/// The text and marks of a line as one value, the form `set_field("content")`
/// takes.
pub fn rich_content_value(text: &str, marks: &[holon_api::MarkSpan]) -> Value {
    Value::Object(HashMap::from([
        ("text".to_string(), text.into()),
        ("marks".to_string(), holon_api::marks_to_json(marks).into()),
    ]))
}

/// The text and marks of a [`rich_content_value`].
pub fn rich_content(object: &HashMap<String, Value>) -> Result<(String, Vec<holon_api::MarkSpan>)> {
    let part = |name: &str| {
        object
            .get(name)
            // ALLOW(jsonb_as_string): operation param, not a CDC row.
            .and_then(|v| v.as_string())
            .ok_or_else(|| anyhow::anyhow!("rich content without its {name:?} string: {object:?}"))
    };
    let marks = holon_api::marks_from_json(part("marks")?)
        .map_err(|e| anyhow::anyhow!("rich content: marks JSON: {e}"))?;
    Ok((part("text")?.to_string(), marks))
}

/// A whole line as an operation param.
pub fn line_value(line: &holon_api::Block) -> Value {
    let row = line.to_storage_row().into_iter();
    Value::Object(row.map(|(key, value)| (key.to_string(), value)).collect())
}

/// The line of a [`line_value`].
fn line_of(value: Value) -> Result<holon_api::Block> {
    let Value::Object(row) = value else {
        return Err(anyhow::anyhow!("a line that is no object: {value:?}").into());
    };
    let row: holon_api::StorageEntity = row.into_iter().map(|(k, v)| (k.into(), v)).collect();
    Ok(holon_api::Block::try_from(row).map_err(|e| anyhow::anyhow!("a line as param: {e}"))?)
}

/// What a step did to a line that it wrote, made or removed: one delta for each
/// field in `fields`.
fn line_deltas(
    id: &EntityUri,
    fields: &[&str],
    before: Option<&holon_api::Block>,
    after: Option<&holon_api::Block>,
) -> Vec<FieldDelta> {
    let value =
        |line: Option<&holon_api::Block>, field| line.map_or(Value::Null, |l| l.field_value(field));
    fields
        .iter()
        .map(|field| {
            FieldDelta::new(
                id.as_str(),
                *field,
                value(before, field),
                value(after, field),
            )
        })
        .collect()
}

/// The line `target` with its new text and marks, and `other`, in one write of
/// the block write authority. Gives a delta for each field written.
async fn write_two_lines<S, T>(
    store: &S,
    target: &holon_api::Block,
    text: &str,
    marks: &[holon_api::MarkSpan],
    other: crate::cell_registry::OtherLine<'_>,
    removed: Option<&holon_api::Block>,
) -> Result<Vec<FieldDelta>>
where
    S: BlockOperations<T> + ?Sized,
    T: BlockEntity + MaybeSendSync + 'static,
{
    use crate::cell_registry::OtherLine;
    let routed = match store.cells() {
        Some(cells) => cells
            .rewrite_lines(&target.id, text, marks, &other)
            .await
            .map_err(crate::cell_registry::registry_error)?,
        None => false,
    };
    if !routed {
        let stored = match &other {
            OtherLine::Put { line, to } => {
                let minter = store.order_key_minter().ok_or_else(|| {
                    anyhow::anyhow!("no OrderKeyMinting seam to place {} with", line.id)
                })?;
                let position = minter // ALLOW(order_minting): routed through the sibling-set owner's OrderKeyMinting
                    // seam
                    .new_child_anchor(&to.parent, to.after.as_ref())
                    .await?;
                let mut fields: crate::storage::types::StorageEntity = line
                    .create_params()
                    .into_iter()
                    .map(|(key, value)| (key.into(), value))
                    .collect();
                fields.insert("parent_id".into(), to.parent.to_string().into());
                StoredLine::Create(fields, position)
            }
            OtherLine::Remove(id) => StoredLine::Delete((*id).clone()),
        };
        store.rewrite_lines(&target.id, text, marks, stored).await?;
    }
    let mut written = target.clone();
    written.content = text.to_string();
    written.marks = (!marks.is_empty()).then(|| marks.to_vec());
    let mut changes = line_deltas(
        &target.id,
        &["content", "marks"],
        Some(target),
        Some(&written),
    );
    let (id, made) = match other {
        OtherLine::Put { line, .. } => (&line.id, Some(line)),
        OtherLine::Remove(id) => {
            if let Some(cells) = store.cells() {
                cells.on_entity_deleted(id);
            }
            (id, None)
        }
    };
    changes.extend(line_deltas(
        id,
        &holon_api::Block::LINE_FIELDS,
        removed,
        made,
    ));
    Ok(changes)
}

/// Read a block's content through the cell registry. Returns `None`
/// when the registry is absent (synthetic test stores) or can't
/// resolve the field (block not yet in the Loro tree, SqlOnly mode).
/// Callers fall back to `T::content()` from the persistent store on
/// `None`. The Loro-backed cell, when present, returns the
/// post-keystroke text that the editor has been writing per-character —
/// so chord ops like `split_block` operate on what the user sees, not
/// the lagging SQL projection.
fn read_content_via_cells(
    registry: Option<&dyn crate::cell_registry::EntityCellRegistry>,
    uri: &EntityUri,
) -> Option<String> {
    let reg = registry?;
    let cell = reg.live_field::<String>(uri, "content").ok()?; // ALLOW(ok): expected fall-through when block not in Loro tree / SqlOnly mode
    Some(cell.current())
}

/// Authoritative block create through the cell registry.
///
/// Routes `split_block`'s new-block create into Loro (tree.create +
/// LoroText init + positional move). The outbound projector then emits
/// the SQL INSERT tagged `EventOrigin::Loro`, which the inbound gate
/// `EchoSuppress`es. The SQL-direct `BlockOperations::create` path tags
/// events `EventOrigin::Other("sql")`, which the post-3.3-flip gate
/// drops as an unmigrated chord-op write.
///
/// `after_id` is the new block's predecessor, `None` meaning FIRST child —
/// the same reading `write_position` and `OrderKeyMinting::new_child_anchor`
/// use. `create_entity`'s own `None` means "leave it where the create landed"
/// (its tree-level append, which the org reconciler relies on), so the first
/// slot is asserted here with an explicit `write_position` after the create.
///
/// Returns `Ok(false)` when no cell route is available (synthetic
/// stores, SqlOnly mode); caller invokes `BlockOperations::create`. //
/// ALLOW(fallback): doc describes default path
async fn create_block_via_cells(
    registry: Option<&dyn crate::cell_registry::EntityCellRegistry>,
    parent_id: &EntityUri,
    after_id: Option<&EntityUri>,
    new_id: &EntityUri,
    content: holon_api::BlockContent,
) -> Result<bool> {
    let Some(reg) = registry else {
        return Ok(false);
    };
    let wrote = reg
        .create_entity(
            parent_id,
            after_id,
            new_id,
            content,
            &std::collections::HashMap::<String, holon_api::Value>::new(),
            &holon_api::BlockEdges::default(),
        )
        .await
        .map_err(crate::cell_registry::registry_error)?;
    if wrote && after_id.is_none() {
        let placed = reg
            .write_position(new_id, parent_id.as_str(), None)
            .await
            .map_err(crate::cell_registry::registry_error)?;
        if !placed {
            return Err(anyhow::anyhow!(
                "create_block_via_cells({new_id}): the cell route created the block but refused \
                 to place it first under {parent_id} — sibling order would silently diverge"
            )
            .into());
        }
    }
    Ok(wrote)
}

/// Authoritative block delete through the cell registry.
///
/// Mirrors [`create_block_via_cells`]: routes `join_block`'s merged-away
/// block delete into Loro (`tree.delete`), so the outbound projector emits
/// the SQL DELETE tagged `EventOrigin::Loro`. The SQL-direct
/// `BlockOperations::delete` path removes only the SQL row — the inbound
/// gate drops its event for Loro, leaving the dead block alive in the Loro
/// tree (the Full-slice SplitBlock→DeleteBackward divergence).
///
/// Returns `Ok(false)` when no cell route is available (synthetic stores,
/// SqlOnly mode); caller invokes `BlockOperations::delete`. // ALLOW(fallback):
/// doc describes default path
async fn delete_block_via_cells(
    registry: Option<&dyn crate::cell_registry::EntityCellRegistry>,
    id: &EntityUri,
) -> Result<bool> {
    let Some(reg) = registry else {
        return Ok(false);
    };
    reg.delete_entity(id)
        .await
        .map_err(crate::cell_registry::registry_error)
}

/// Refuse `action` on `id` when `id` is a shared page: removing it takes its
/// share off this device, which only a delete does.
async fn refuse_share_exit(
    registry: Option<&dyn crate::cell_registry::EntityCellRegistry>,
    id: &EntityUri,
    action: crate::cell_registry::RemovingAction,
) -> Result<()> {
    let Some(reg) = registry else {
        return Ok(());
    };
    if reg
        .is_share_root(id)
        .await
        .map_err(crate::cell_registry::registry_error)?
    {
        return Err(crate::cell_registry::ShareExitRefused {
            page: id.clone(),
            action,
        }
        .into());
    }
    Ok(())
}

/// [`delete_block_via_cells`], taking every share whose mount the delete
/// removes off this device first. `NotInTree` when no registry routes `id`.
async fn delete_exiting_shares_via_cells(
    registry: Option<&dyn crate::cell_registry::EntityCellRegistry>,
    id: &EntityUri,
) -> Result<crate::cell_registry::TreeDelete> {
    let Some(reg) = registry else {
        return Ok(crate::cell_registry::TreeDelete::NotInTree);
    };
    reg.delete_exiting_shares(id)
        .await
        .map_err(crate::cell_registry::registry_error)
}

/// Pair every member of `descendants` with its hop count from `root`, walking
/// `parent_id` inside the set itself.
///
/// The set is closed under `parent_id` by construction (it is one subtree), so
/// a chain that leaves it or revisits a node is a corrupt hierarchy and errors
/// rather than yielding an arbitrary order.
fn subtree_ranked_deepest_first<'a, T: BlockEntity>(
    root: &EntityUri,
    descendants: &'a [T],
) -> Result<Vec<(usize, &'a T)>> {
    let by_id: HashMap<&str, &T> = descendants.iter().map(|d| (d.id().as_str(), d)).collect();
    descendants
        .iter()
        .map(|d| {
            let mut cur = d;
            for hops in 0..=descendants.len() {
                let parent = cur.parent_id().ok_or_else(|| {
                    anyhow::anyhow!(
                        "delete_subtree({root}): descendant {} has no block parent — its chain \
                         leaves the subtree",
                        d.id()
                    )
                })?;
                if parent == root {
                    return Ok((hops, d));
                }
                cur = by_id.get(parent.as_str()).copied().ok_or_else(|| {
                    anyhow::anyhow!(
                        "delete_subtree({root}): descendant {}'s parent {parent} is outside the \
                         returned subtree",
                        d.id()
                    )
                })?;
            }
            Err(anyhow::anyhow!(
                "delete_subtree({root}): parent chain of {} cycles inside the subtree",
                d.id()
            )
            .into())
        })
        .collect()
}

/// The row facts [`BlockOperations::move_block`] reads before it writes,
/// answered by a caller that has already read them.
///
/// Each field MUST be the state as of the move's entry: read in the same
/// operation, with no write to that row in between. `block`'s parent and
/// `old_predecessor` are what the undo inverse restores, so a stale one
/// silently sends undo to the wrong slot.
///
/// The fields carry the derived facts rather than whole entities, so the
/// prefetch cannot outlive its meaning: `block`'s non-optional parent encodes
/// the "not a root block" check the caller must already have made.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MovePrefetch {
    /// `(parent_id, is_page)` of the block being moved.
    pub block: Option<(EntityUri, bool)>,
    /// The block's previous sibling BEFORE the move. `Some(None)` means
    /// "prefetched, and there is none".
    pub old_predecessor: Option<Option<EntityUri>>,
    /// Whether the destination parent is a page.
    pub new_parent: Option<bool>,
}

/// Steps `join_block`'s visible-outline descent may take before it is treated
/// as a cycle. Far above any real outline depth (the main-panel traversal
/// truncates at 100), so hitting it means the child graph is not a tree. The
/// reference model mirrors it as `holon_pbt_core::capabilities::
/// OUTLINE_DESCENT_LIMIT`.
pub const OUTLINE_DESCENT_LIMIT: usize = 4096;

/// Children of `id` IN ORDER, from the positional authority (`BlockOrdering`)
/// when one is wired. `get_children` is an UNORDERED `get_all` filter, so it
/// serves only synthetic in-memory substrates, which have no positional
/// authority at all.
///
/// A free function rather than a `BlockOperations` method: every async method
/// on that `#[operations_trait]` is registered as a dispatchable operation, and
/// this is an internal read.
pub async fn ordered_child_ids<T, S>(store: &S, id: &EntityUri) -> Result<Vec<EntityUri>>
where
    T: BlockEntity + MaybeSendSync + 'static,
    S: BlockOperations<T> + ?Sized,
{
    match store.ordering() {
        Some(ordering) => Ok(ordering.children(id).await?),
        None => Ok(store
            .get_children(id)
            .await?
            .iter()
            .map(|c| c.id().clone())
            .collect()),
    }
}

/// Hierarchical structure operations (for any block-like entity)
///
/// This trait provides operations for manipulating block hierarchies.
/// It requires that the entity type implements `BlockEntity` and that
/// the datasource implements `BlockDataSourceHelpers`.
#[holon_macros::operations_trait]
#[async_trait]
pub trait BlockOperations<T>: BlockDataSourceHelpers<T>
where
    T: BlockEntity + MaybeSendSync + 'static,
{
    /// Per-`(EntityUri, field)` reactive cell registry for this block
    /// store. Default `None` keeps the synthetic in-memory test substrate
    /// (`block_operations_tests.rs::MemStore`) working without rewriting:
    /// chord ops fall through to `T::content()` whenever `cells()` returns
    /// `None`. Production impls (`SqlBlockOperations` in Full mode)
    /// override to return their DI-resolved registry so chord ops read
    /// the live CRDT view of `block.content` instead of the lagging SQL
    /// projection.
    fn cells(&self) -> Option<&dyn crate::cell_registry::EntityCellRegistry> {
        None
    }

    /// Block positional-intent provider — encapsulates the (Loro tree.mov
    /// vs SqlOnly gen_key_between) split behind a typed API. Default
    /// `None` keeps the synthetic in-memory test substrate working;
    /// production impls override to return their wired ordering.
    /// Chord ops (`move_to_position`, `split_block`, ...) require
    /// `Some(_)` and panic if it's missing in a context that demands it.
    fn ordering(&self) -> Option<&dyn crate::block_ordering::BlockOrdering> {
        None
    }

    /// The order-key minter for this store, present **only** when this store is
    /// the `Store` consolidator that owns sibling order (SqlOnly mode).
    /// Loro-mode stores return `None` here by construction: in Loro mode
    /// the tree owns the fractional index and `apply_create` derives it
    /// from `position_after_block_id`, so no key is ever minted on that
    /// path. This is the type-level successor to the former Loro-mode
    /// `new_child_anchor` placeholder (Replication.md §5): `split_block`'s
    /// SqlOnly create branch reaches minting through this seam, and the
    /// Loro path can't reach it at all — the method doesn't exist on the
    /// Loro ordering seam.
    fn order_key_minter(&self) -> Option<&dyn crate::block_ordering::OrderKeyMinting> {
        None
    }

    /// Move block under its previous sibling (increase indentation).
    ///
    /// Delegates to [`move_block`] for the actual reparenting. The hand-rolled
    /// version of `indent` previously called `self.set_field("parent_id", …)`
    /// directly, which mutated SQL but did not fire the matview CDC events the
    /// UI watcher subscribes to — pressing Tab would land in the DB but the
    /// tree never re-rendered. `outdent` already routes through `move_block`
    /// and works correctly; mirroring that path here yields the same CDC
    /// propagation.
    ///
    /// The arcs are `move_block`'s: the move is the only write, and the rows
    /// this op reads up front (the block, its previous sibling, the new
    /// parent's children) are full rows.
    #[holon_macros::affects("parent_id", "sort_key")]
    #[holon_macros::menu_exposure(action_bar)]
    #[holon_macros::boundary_behavior(crossing_widens)]
    #[holon_macros::reads("block.id", "block.parent_id", "block.sort_key")]
    #[holon_macros::reads("block.content", "block.content_type")]
    #[holon_macros::reads("block.source_language", "block.source_name")]
    #[holon_macros::reads("block.marks", "block.collapsed", "block.widget_only")]
    #[holon_macros::reads("block.block_type", "block.properties")]
    #[holon_macros::reads("block.tags", "block.task_state")]
    #[holon_macros::reads("block.requires", "block.advice_suppressed")]
    #[holon_macros::reads("block.contributes_to")]
    #[holon_macros::emits("block.parent_id", "block.sort_key")]
    #[holon_macros::marking_delta(block(structural = relocates, text = untouched, existence = reads))]
    async fn indent(&self, id: &EntityUri) -> Result<OperationResult> {
        let block = self
            .block_authoritative(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Block not found"))?;
        // `move_block` enforces the "must have a parent" invariant, but we
        // check up-front to keep the indent-specific error message.
        let old_parent = block
            .parent_id()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Cannot indent root block"))?;
        let moved = (old_parent, block.is_page());

        let prev_sibling = self.prev_sibling_authoritative(id).await?.ok_or_else(|| {
            anyhow::anyhow!("Cannot indent: no previous sibling to become parent")
        })?;
        let new_parent_uri = prev_sibling.id().clone();
        // The previous sibling is BOTH the destination parent and — since the
        // move has not happened yet — `id`'s old predecessor. Both of
        // `move_block`'s reads for them are already answered.
        let prefetch = MovePrefetch {
            block: Some(moved),
            old_predecessor: Some(Some(new_parent_uri.clone())),
            new_parent: Some(prev_sibling.is_page()),
        };

        // Indent semantics: the indented block becomes the LAST child of the
        // previous sibling. `move_block` interprets `after_block_id = None`
        // as "insert at the beginning", so we look up the new parent's
        // current last child and pass its id as the anchor. The anchor must
        // come from the positional authority (`BlockOrdering`: Loro live tree
        // in Loro mode, sort_key order in SqlOnly) — `get_children` is
        // UNORDERED (a `get_all` filter), so `.last()` on it picks an
        // arbitrary sibling and the indented block lands mid-group.
        let after_uri = match self.ordering() {
            Some(ordering) => ordering.children(&new_parent_uri).await?.pop(),
            // Synthetic in-memory test substrate (no wired ordering): keep the
            // unordered read; those substrates have no positional authority.
            None => self
                .get_children(&new_parent_uri)
                .await?
                .last()
                .map(|c| c.id().clone()),
        };
        self.move_block_prefetched(id, &new_parent_uri, after_uri.as_ref(), prefetch)
            .await
    }

    /// Position `id` under `parent_id`, immediately after `after_block_id`
    /// (or first when `None`). Delegates to the impl's `BlockOrdering` —
    /// see `crates/holon-core/src/block_ordering.rs`.
    #[holon_macros::boundary_behavior(crossing_widens)]
    #[holon_macros::reads("block.id", "block.parent_id", "block.sort_key")]
    #[holon_macros::reads("block.content", "block.content_type")]
    #[holon_macros::reads("block.source_language", "block.source_name")]
    #[holon_macros::reads("block.marks", "block.collapsed", "block.widget_only")]
    #[holon_macros::reads("block.block_type", "block.properties")]
    #[holon_macros::reads("block.tags", "block.task_state")]
    #[holon_macros::reads("block.requires", "block.advice_suppressed")]
    #[holon_macros::reads("block.contributes_to")]
    #[holon_macros::emits("block.parent_id", "block.sort_key")]
    #[holon_macros::emits(excluded("block.after_block_id", "a positional anchor, not a column"))]
    #[holon_macros::marking_delta(block(structural = relocates, text = untouched, existence = reads))]
    async fn move_to_position(
        &self,
        id: &EntityUri,
        #[may_be_root]
        #[placement(parent = "parent_id", after = "after_block_id")]
        to: Placement,
    ) -> Result<Vec<FieldDelta>> {
        let ordering = self.ordering().ok_or_else(|| {
            anyhow::anyhow!(
                "move_to_position requires a BlockOrdering — this BlockOperations impl returned \
                 None from ordering()"
            )
        })?;
        ordering.place(id, &to.parent, to.after.as_ref()).await?;
        Ok(Vec::new())
    }

    /// Move block to different position (reorder within same parent or
    /// different parent)
    ///
    /// # Parameters
    /// * `id` - Block ID to move
    /// * `to` - Target parent and optional anchor block (move after this block,
    ///   or to the beginning if None)
    #[holon_macros::affects("parent_id", "sort_key")]
    #[holon_macros::menu_exposure(pointer_gesture)]
    #[holon_macros::boundary_behavior(crossing_widens)]
    #[holon_macros::reads("block.id", "block.parent_id", "block.sort_key")]
    #[holon_macros::reads("block.content", "block.content_type")]
    #[holon_macros::reads("block.source_language", "block.source_name")]
    #[holon_macros::reads("block.marks", "block.collapsed", "block.widget_only")]
    #[holon_macros::reads("block.block_type", "block.properties")]
    #[holon_macros::reads("block.tags", "block.task_state")]
    #[holon_macros::reads("block.requires", "block.advice_suppressed")]
    #[holon_macros::reads("block.contributes_to")]
    #[holon_macros::emits("block.parent_id", "block.sort_key")]
    #[holon_macros::emits(excluded("block.after_block_id", "a positional anchor, not a column"))]
    #[holon_macros::marking_delta(block(structural = relocates, text = untouched, existence = reads))]
    async fn move_block(
        &self,
        id: &EntityUri,
        #[may_be_root]
        #[placement(parent = "parent_id", after = "after_block_id")]
        to: Placement,
    ) -> Result<OperationResult> {
        self.move_block_prefetched(id, &to.parent, to.after.as_ref(), MovePrefetch::default())
            .await
    }

    /// Move block out to parent's level (decrease indentation)
    ///
    /// The arcs are `move_block`'s: the move is the only write, and the block,
    /// its parent and its previous sibling are read as full rows.
    #[holon_macros::affects("parent_id", "sort_key")]
    #[holon_macros::menu_exposure(action_bar)]
    #[holon_macros::boundary_behavior(forbidden_at_page_boundary)]
    #[holon_macros::reads("block.id", "block.parent_id", "block.sort_key")]
    #[holon_macros::reads("block.content", "block.content_type")]
    #[holon_macros::reads("block.source_language", "block.source_name")]
    #[holon_macros::reads("block.marks", "block.collapsed", "block.widget_only")]
    #[holon_macros::reads("block.block_type", "block.properties")]
    #[holon_macros::reads("block.tags", "block.task_state")]
    #[holon_macros::reads("block.requires", "block.advice_suppressed")]
    #[holon_macros::reads("block.contributes_to")]
    #[holon_macros::emits("block.parent_id", "block.sort_key")]
    #[holon_macros::marking_delta(block(structural = relocates, text = untouched, existence = reads))]
    async fn outdent(&self, id: &EntityUri) -> Result<OperationResult> {
        let maybe_block: Option<T> = self.block_authoritative(id).await?;
        let block: T = maybe_block.ok_or_else(|| anyhow::anyhow!("Block not found"))?;
        let parent_id = block
            .parent_id()
            .ok_or_else(|| anyhow::anyhow!("Cannot outdent root block"))?;

        let maybe_parent: Option<T> = self.block_authoritative(parent_id).await?;
        let parent: T = maybe_parent.ok_or_else(|| anyhow::anyhow!("Parent not found"))?;

        // ADR 0028 D1: outdenting a DIRECT PAGE CHILD would move the block out
        // of its page container to the page's own level — escaping the page.
        // That crossing is forbidden. Reject loudly (no structural change); the
        // editor surfaces this as a user-visible CommandFailed toast.
        //
        // Read the parent's page-ness from the WRITE authority, not `parent`
        // (deserialized from the lagging `block` matview): a seeded / nested
        // day-page whose `Page` tag has not yet propagated to the matview would
        // otherwise read as a non-page, letting this child escape into
        // `journals` (the journals-phantom family — block_raw corruption that
        // every downstream projection faithfully mirrors).
        if self.is_page_authoritative(parent_id).await? {
            return Err(PageBoundaryRefused { block: id.clone() }.into());
        }

        let grandparent_id = parent
            .parent_id()
            .ok_or_else(|| anyhow::anyhow!("Cannot outdent: parent is already at root level"))?;

        // Capture old predecessor before move (for inverse operation)
        let old_parent_uri = parent_id.clone();
        let old_predecessor = self
            .prev_sibling_authoritative(id)
            .await?
            .map(|pred| pred.id().clone());

        // Move to grandparent's children, after parent. The block and its
        // predecessor were read above, in this same op, before any write —
        // `move_block` does not read them again. The grandparent was not, so
        // that one read stays.
        let grandparent_uri = grandparent_id.clone();
        let parent_uri = old_parent_uri.clone();
        let prefetch = MovePrefetch {
            block: Some((old_parent_uri.clone(), block.is_page())),
            old_predecessor: Some(old_predecessor.clone()),
            new_parent: None,
        };
        let move_result = self
            .move_block_prefetched(id, &grandparent_uri, Some(&parent_uri), prefetch)
            .await?;

        // Return inverse: move_block back to old parent after old predecessor.
        // We can't use indent_op here because indent now resolves the previous
        // sibling dynamically, which wouldn't restore the exact original
        // position.
        use crate::__operations_block_operations;

        // Entity name will be set by OperationProvider when operation is
        // executed
        let old_pred_uri = old_predecessor;
        Ok(OperationResult::new(
            move_result.changes,
            __operations_block_operations::move_block_op(
                "placeholder", /* OperationDispatcher overwrites this with the resolved
                                * entity_name (see operation_dispatcher.rs:504). EntityName::new
                                * debug-asserts on empty/invalid scheme, so we use a valid
                                * placeholder. */
                id,
                Placement::new(old_parent_uri.clone(), old_pred_uri.clone()),
            ),
        ))
    }

    /// Split a block at a given position
    ///
    /// Creates a new block with content after the cursor and truncates
    /// the original block to content before the cursor. The new block
    /// appears directly below the original block using fractional indexing.
    ///
    /// Identity follows the text: at `position == 0` the original block keeps
    /// the WHOLE text (and its marks, backlinks and `:ID:` references) and the
    /// newly minted block is the EMPTY one, inserted directly ABOVE. Focus
    /// always lands on the text-bearing lower block at caret 0.
    ///
    /// # Parameters
    /// * `id` - Block ID to split
    /// * `position` - Character position to split at (as i64, will be converted
    ///   to usize)
    #[holon_macros::affects("content")]
    #[holon_macros::menu_exposure(keyboard_gesture)]
    #[holon_macros::boundary_behavior(private_only)]
    #[holon_macros::reads("block.id", "block.parent_id", "block.sort_key")]
    #[holon_macros::reads("block.content", "block.content_type")]
    #[holon_macros::reads("block.source_language", "block.source_name")]
    #[holon_macros::reads("block.marks", "block.collapsed", "block.widget_only")]
    #[holon_macros::reads("block.block_type", "block.properties")]
    #[holon_macros::reads("block.tags", "block.task_state")]
    #[holon_macros::reads("block.requires", "block.advice_suppressed")]
    #[holon_macros::reads("block.contributes_to")]
    #[holon_macros::emits("block.id", "block.content", "block.marks")]
    #[holon_macros::emits("block.parent_id", "block.sort_key")]
    #[holon_macros::emits("block.collapsed", "block.widget_only")]
    #[holon_macros::emits("block.content_type", "block.properties")]
    #[holon_macros::emits("block.source_language", "block.source_name")]
    // The minted row is seeded through `create`, so its whole column set is
    // written — `block_type` included, even though the split never chooses a
    // value other than the origin's.
    #[holon_macros::emits("block.block_type")]
    #[holon_macros::emits(excluded("block.after_block_id", "a positional anchor, not a column"))]
    #[holon_macros::marking_delta(block(structural = produces, text = produces, existence = produces))]
    async fn split_block(&self, id: &EntityUri, position: i64) -> Result<OperationResult> {
        use uuid::Uuid;

        let id_str = id.as_str();
        let maybe_block: Option<T> = self.block_authoritative(id).await?;
        let block: T = maybe_block.ok_or_else(|| anyhow::anyhow!("Block not found"))?;

        // Page blocks have null `parent_id` (the visible `__document_root__`
        // parent is added by hydration, not stored in SQL). Splitting them
        // would orphan the new block under `sentinel:no_parent` and is
        // semantically meaningless — Enter on a Page should never split
        // the Page itself.
        if block.is_page() {
            return Err(anyhow::anyhow!("Refusing to split Page block {id_str}").into());
        }

        // Prefer the live (Loro) view of the block's text when available
        // through the cell registry; the per-keystroke writes that produced
        // the cursor position the user sees may not have projected into
        // `block.content()` (the SQL copy) yet. Falls through to the
        // stored content when `cells()` is `None` (synthetic test stores)
        // or when the cell registry can't resolve the field (SqlOnly mode,
        // block not yet in Loro tree).
        let split_uri = id.clone();
        let content_owned = read_content_via_cells(self.cells(), &split_uri)
            .unwrap_or_else(|| block.content().to_string());
        let content: &str = &content_owned;

        // Convert i64 to usize (validate it's non-negative and fits in usize)
        if position < 0 {
            return Err(anyhow::anyhow!("Position must be non-negative").into());
        }
        let position = position as usize;

        // Validate offset is within bounds
        if position > content.len() {
            return Err(anyhow::anyhow!(
                "Split position {} exceeds content length {}",
                position,
                content.len()
            )
            .into());
        }

        if !content.is_char_boundary(position) {
            return Err(anyhow::anyhow!(
                "Split position {position} is not a char boundary of {content:?}"
            )
            .into());
        }

        // Split content AND partition marks at the cursor.
        // `split_content_marks` is the single source of truth shared with the
        // keystone reference model: it applies the same whitespace trimming
        // (left `trim_end`, right `trim_start`) AND partitions the mark set so
        // a `[[link]]` / `*bold*` that lies left of the split stays on the
        // retained block (in bounds), one that lies right moves to the new
        // block rebased, and one that straddles the split degrades (link →
        // plain text on both sides) or truncates (formatting → both sides).
        // Before this, split wrote only `content`: the retained block kept
        // STALE out-of-bounds marks and the new block got NULL marks,
        // destroying links across a split (dogfood 2026-07-20). Marks are read
        // off the fetched block, which comes from the same authority as
        // `content_owned`.
        let origin_marks: Vec<holon_api::MarkSpan> = block.marks().unwrap_or(&[]).to_vec();
        let holon_api::SplitContentMarks {
            left:
                holon_api::SplitSide {
                    content: content_before,
                    marks: left_marks,
                },
            right:
                holon_api::SplitSide {
                    content: content_after,
                    marks: right_marks,
                },
        } = holon_api::split_content_marks(content, &origin_marks, position);

        // Identity follows the TEXT. At a position-0 split `id` keeps the whole
        // text — with its marks, the `block_links` backlink rows derived from
        // them, and every `:ID:`-addressed reference — and the minted id takes
        // the EMPTY block inserted ABOVE. At any other position the prefix
        // keeps `id` and the minted id takes the tail below it. Either way the
        // block the reader still sees the referenced text in keeps the
        // referenced id.
        let at_start = position == 0;
        let (kept_content, kept_marks, minted_content, minted_marks) = if at_start {
            (content_after, right_marks, content_before, left_marks)
        } else {
            (content_before, left_marks, content_after, right_marks)
        };

        // Generate new block ID. Mirror the rest of the system's URI
        // convention: SQL `block.id` stores the prefixed form (`block:UUID`)
        // because `EntityUri::block(uuid)` serializes as
        // `Value::String("block:UUID")` when blocks land via the parser / CDC.
        // Storing a bare UUID here would create an id-format mismatch — every
        // later `get_by_id`, `parent_id` lookup, and
        // `EntityUri::try_from(Value)` round-trip would silently miss this
        // block. SEAM(ADR 0029 Inc 5): this unique-random block-id mint is
        // hand- formatted (D2 prohibition 2). It is NOT migrated to the
        // `IdentityMinting` witness surface here because `split_block`
        // routes the create through the Loro cell registry when a Loro
        // backing is present — so migrating it touches Loro-side minting,
        // which is the Loro impl's increment (Inc 5), not this Turso lane.
        // The value equals `EntityUri::block_random()` (class b).
        let new_block_uuid = Uuid::new_v4().to_string();
        let new_block_id = format!("block:{new_block_uuid}");

        // Get current timestamp
        let now = holon_api::clock::now_millis();

        // Route the new-block create through the cell registry when a Loro
        // backing is available. The SQL-direct `self.create(...)` path
        // publishes a `Created` event tagged `EventOrigin::Other("sql")`,
        // which the post-Phase-3.3 inbound runtime gate drops as an
        // unmigrated chord-op write — leaving Loro without the new block
        // and the old block's SQL `content` column stuck on the
        // pre-split value (the prefix-trim UPDATE then has nothing to
        // race against, but the cell write also can't propagate because
        // the projector sees inconsistent state). Routing through Loro
        // first makes the outbound `LoroSyncController.on_loro_changed`
        // the only SQL writer, with `EventOrigin::Loro` events that the
        // gate correctly `EchoSuppress`es.
        let parent_for_split = block.stored_parent();
        let new_block_uri = EntityUri::block(&new_block_uuid);
        // Slot for the minted block: directly ABOVE the origin at a position-0
        // split (anchored on the origin's predecessor, `None` = first child),
        // directly below it otherwise. Both create seams read `None` as
        // first-child.
        let after_uri: Option<EntityUri> = if at_start {
            self.prev_sibling_authoritative(id)
                .await?
                .map(|b| b.id().clone())
        } else {
            Some(id.clone())
        };
        let wrote_create_via_cell = create_block_via_cells(
            self.cells(),
            &parent_for_split,
            after_uri.as_ref(),
            &new_block_uri,
            // The minted block carries whichever mark partition went with its
            // half of the text (empty at a position-0 split). RichText when
            // there are marks so the cell registry applies them via Peritext;
            // plain Text otherwise (a source-block split is not a
            // user-reachable op).
            if minted_marks.is_empty() {
                holon_api::BlockContent::text(minted_content.clone())
            } else {
                holon_api::BlockContent::RichText {
                    text: minted_content.clone(),
                    marks: minted_marks.clone(),
                }
            },
        )
        .await?;

        tracing::trace!(
            "[split_block] new_block_id={} parent={} after={:?} wrote_create_via_cell={}",
            new_block_id,
            parent_for_split.as_str(),
            after_uri.as_ref().map(EntityUri::as_str),
            wrote_create_via_cell,
        );

        let mut changes = Vec::new();
        if !wrote_create_via_cell {
            // ALLOW(fallback): synthetic-store / SqlOnly mode has no Loro
            // authority — the SQL `create` path is the only way to persist
            // the new block. Disclosed and intentional.
            //
            // The new block's position is pre-minted below through the
            // `OrderKeyMinting` seam and handed to `create_at` TYPED. The Loro
            // path (`wrote_create_via_cell == true`) never reaches this branch:
            // the fractional index is authoritative in the tree and
            // `apply_create` derives it from `position_after_block_id`
            // (Replication.md §5).
            let mut new_block_fields = crate::storage::types::StorageEntity::new();
            new_block_fields.insert("id".into(), Value::String(new_block_id.clone()));
            new_block_fields.insert("content".into(), Value::String(minted_content.clone()));
            if !minted_marks.is_empty() {
                // The minted block's mark partition. The SqlOnly create path
                // writes the `marks` column AND derives the `block_links`
                // junction from this param (links increment 2).
                new_block_fields.insert(
                    "marks".into(),
                    Value::String(holon_api::marks_to_json(&minted_marks)),
                );
            }
            new_block_fields.insert(
                "parent_id".into(),
                Value::String(parent_for_split.to_string()),
            );
            // Positional intent for Full (Loro) mode. The literal key here
            // must match `event_bus::POSITION_AFTER_BLOCK_ID_PARAM` over in the
            // `holon` crate — we can't depend on it from `holon-core`, so the
            // contract is duplicated as a string. `SqlOperationProvider::
            // prepare_create` strips it from SQL fields and from the event
            // payload, and lifts the value onto the typed
            // `Event::position_after_block_id` field that `apply_create`
            // reads. Absent when the minted block is the parent's new FIRST
            // child (a position-0 split of the first sibling) — there is no
            // predecessor to name.
            if let Some(after) = after_uri.as_ref() {
                new_block_fields.insert(
                    "after_block_id".into(),
                    Value::String(after.as_str().to_string()),
                );
            }
            new_block_fields.insert("created_at".into(), Value::Integer(now));
            new_block_fields.insert("updated_at".into(), Value::Integer(now));
            new_block_fields.insert("collapsed".into(), Value::Boolean(false));
            new_block_fields.insert("widget_only".into(), Value::Boolean(false));

            // Pre-mint the new block's position through the OrderKeyMinting
            // seam (the SqlOnly Store order owner; the in-memory test substrate
            // supplies one too), then hand it to `create_at` TYPED: `sort_key`
            // AND the sibling re-keys the key is expressed against, landing in
            // the create's OWN transaction (ADR 0030 D1/D4, amended). The
            // re-keys never ride a `_order_rekeys` params key.
            let minter = self.order_key_minter().ok_or_else(|| {
                anyhow::anyhow!(
                    "split_block's SqlOnly create path requires an OrderKeyMinting seam (the \
                     Store consolidator's order owner) — this BlockOperations impl returned None \
                     from order_key_minter()"
                )
            })?;
            let position = minter
                .new_child_anchor(&parent_for_split, after_uri.as_ref()) // ALLOW(order_minting): routed through the sibling-set owner's OrderKeyMinting seam
                .await?;
            let (_new_block_id, create_result) = self.create_at(new_block_fields, position).await?;
            changes.extend(create_result.changes);
        } else {
            // Loro (cell) create path emits no FieldDelta of its own.
            // Fingerprint the new block's post-split content so the split's
            // inverse (`restore_join`, which DELETES this block) is dropped
            // LOUDLY if the block was deleted or edited under a later undo —
            // closing the stale-guard gap that let an undo-after-delete destroy
            // unrelated blocks (BugFunnel dogfood #4). `content` is a projected
            // column the `SqlUndoStateReader` can read.
            changes.push(FieldDelta::new(
                new_block_id.clone(),
                "content",
                Value::Null,
                Value::String(minted_content.clone()),
            ));
        }

        // Write the origin's half of the split. `set_field("content")`
        // is the single content-write seam: it routes through the cell registry
        // (Loro in Full mode) and falls back to a direct SQL write when no cell
        // route exists (SqlOnly, synthetic test store, block not yet in the
        // Loro tree). The value stays a plain String — the cell registry's
        // content arm only accepts a String, and a Loro String content write
        // already resets that block's Peritext marks, so marks are
        // re-established by the dedicated `set_field("marks")` write below.
        let content_result = self
            .set_field(id_str, "content", Value::String(kept_content))
            .await?;
        changes.extend(content_result.changes);

        // Re-establish the origin's marks as ITS partition. Writing only
        // `content` leaves the `marks` column STALE: spans computed against the
        // pre-split content, now out of bounds — the `scalar_range_to_bytes`
        // crash condition and the dogfood 2026-07-20 link-loss. We fire this
        // write exactly when the origin HAD marks (so a plain-text split is
        // byte-unchanged and the synthetic in-memory test store — which models
        // no marks — is untouched). `set_field("marks")` routes to the SQL
        // authority (write_field returns `false` for `marks`), which writes the
        // column AND re-derives the `block_links` junction. An empty partition
        // is written as `Null` to CLEAR the column (every mark went to the
        // minted block). In Loro/Full mode this lands in the SQL projection but
        // not Peritext — a documented follow-up; the SqlOnly desktop path (the
        // reported repro) is correct.
        if !origin_marks.is_empty() {
            let kept_marks_value = if kept_marks.is_empty() {
                Value::Null
            } else {
                Value::String(holon_api::marks_to_json(&kept_marks))
            };
            let marks_result = self.set_field(id_str, "marks", kept_marks_value).await?;
            changes.extend(marks_result.changes);
        }

        // Focus moves to the TEXT-bearing lower block at caret offset 0 — the
        // minted block for a mid-text split, the origin itself at position 0.
        // This is returned in the op response (not dispatched as a backend
        // `editor_focus` follow-up): the frontend reads it off the result and
        // moves the in-memory focus authority in-process, so focus never
        // round-trips through the Turso `editor_cursor` cache (ADR 0010).
        //
        // Inverse: collapse the split. `restore_join` deletes the minted block
        // and resets the origin's content to its EXACT pre-split value
        // (`content_owned`, captured before the prefix/suffix whitespace trim)
        // — so the untrimmed original is restored byte-for-byte, not the
        // trimmed half. Its own returned inverse re-splits deterministically
        // (same minted id, same slot — `restore_split` re-anchors on the minted
        // block's recorded predecessor) so redo re-applies.
        use crate::__operations_block_operations;
        Ok(OperationResult::new(
            changes,
            __operations_block_operations::restore_join_op(
                // OperationDispatcher overwrites this with the resolved
                // entity_name (see operation_dispatcher.rs:588). Valid
                // placeholder scheme so EntityName::new's debug-assert passes.
                "placeholder",
                id,
                content_owned.clone(),
                &new_block_uri,
            ),
        )
        .with_response(focus_response(
            if at_start { id_str } else { &new_block_id },
            0,
        )))
    }

    /// Join a block into its merge target.
    ///
    /// Two cases, both triggered by Backspace at position 0:
    ///   1. **Previous sibling exists** — merges into the block directly ABOVE
    ///      `id` in the visible outline, i.e. the previous sibling's deepest
    ///      last visible descendant (the sibling itself when it is collapsed,
    ///      childless, or a page):
    ///        - appends `id`'s content to the end of that target
    ///        - re-parents `id`'s children under the target, placed after any
    ///          existing children of the target
    ///        - deletes `id`
    ///   2. **No previous sibling** (block is the first child) — child→parent
    ///      join, the natural extension when there's no prev to merge into,
    ///      REFUSED as a no-op when that parent is a page (ruling BS-1(a): a
    ///      page's content is its title):
    ///        - appends `id`'s content to the end of the **parent**
    ///        - re-parents `id`'s children under the parent, placed at `id`'s
    ///          old slot (i.e. before any of `id`'s former siblings)
    ///        - deletes `id`
    ///
    /// Refused when `id` is a shared page ([`crate::ShareExitRefused`]): only
    /// a delete may take it off this device.
    ///
    /// In either case the editor cursor moves onto the merge target at the
    /// join boundary (= old target content length).
    ///
    /// # Parameters
    /// * `id` - Block to join
    /// * `position` - Cursor position; non-zero positions are no-ops (returns
    ///   `Ok` with no changes). Real frontends only dispatch this op when the
    ///   cursor is at byte 0, but the SQL caller path may pass through stale
    ///   positions, so we re-check here.
    /// `collapsed` is read because the merge target is the block visibly above
    /// `id`, and the descent into a previous sibling's subtree stops wherever
    /// children are not rendered. The joined block's whole row leaves, so every
    /// declarable place is an out-arc, as it is for `delete`.
    #[holon_macros::affects("content", "parent_id", "sort_key")]
    #[holon_macros::boundary_behavior(private_only)]
    #[holon_macros::reads("block.id", "block.parent_id", "block.sort_key")]
    #[holon_macros::reads("block.content", "block.content_type")]
    #[holon_macros::reads("block.source_language", "block.source_name")]
    #[holon_macros::reads("block.marks", "block.collapsed", "block.widget_only")]
    #[holon_macros::reads("block.block_type", "block.properties")]
    #[holon_macros::reads("block.tags", "block.task_state")]
    #[holon_macros::reads("block.requires", "block.advice_suppressed")]
    #[holon_macros::reads("block.contributes_to")]
    #[holon_macros::emits("block.id", "block.content", "block.content_type")]
    #[holon_macros::emits("block.parent_id", "block.sort_key")]
    #[holon_macros::emits("block.source_language", "block.source_name")]
    #[holon_macros::emits("block.marks", "block.collapsed", "block.widget_only")]
    #[holon_macros::emits("block.block_type", "block.properties")]
    #[holon_macros::emits("block.tags", "block.task_state")]
    #[holon_macros::emits("block.requires", "block.advice_suppressed")]
    #[holon_macros::emits("block.contributes_to")]
    #[holon_macros::marking_delta(
        block(structural = consumes, text = produces, existence = produces),
        varies_by("position")
    )]
    async fn join_block(&self, id: &EntityUri, position: i64) -> Result<OperationResult> {
        if position != 0 {
            return Ok(OperationResult::irreversible(vec![]));
        }
        refuse_share_exit(
            self.cells(),
            id,
            crate::cell_registry::RemovingAction::JoinIntoBlockAbove,
        )
        .await?;

        let block: T = self
            .block_authoritative(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Block not found"))?;
        // Prefer the live (Loro) view via the cell registry; same reasoning
        // as `split_block` — SQL `block.content` lags per-keystroke writes.
        let join_block_uri = id.clone();
        let block_content = read_content_via_cells(self.cells(), &join_block_uri)
            .unwrap_or_else(|| block.content().to_string());

        // Pick merge target: the block directly ABOVE `id` in the visible
        // outline. With a previous sibling that is the sibling's deepest last
        // VISIBLE descendant — those rows render between the sibling and `id`,
        // so the caret must land on the last of them. The walk stops at a
        // collapsed block (children not rendered) and at a page (an embedded
        // page carries no `collapsed` field and renders
        // collapsed-until-clicked). With no previous sibling the block above IS
        // the parent — the child→parent join.
        let prev_opt: Option<T> = self.prev_sibling_authoritative(id).await?;
        let into_parent = prev_opt.is_none();
        // The undo inverse anchors the merged-away block after its PREVIOUS
        // SIBLING, which the walk above may have left behind.
        let prev_uri: Option<EntityUri> = prev_opt.as_ref().map(|p| p.id().clone());
        let target: T = if let Some(prev) = prev_opt {
            let mut cursor = prev;
            let mut visited: Vec<EntityUri> = vec![cursor.id().clone()];
            loop {
                if cursor.collapsed() || cursor.is_page() {
                    break cursor;
                }
                let cursor_uri = cursor.id().clone();
                let Some(last_child) = ordered_child_ids(self, &cursor_uri).await?.pop() else {
                    break cursor;
                };
                cursor = self
                    .block_authoritative(&last_child)
                    .await?
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "join_block: ordered child {last_child} of {cursor_uri} not found"
                        )
                    })?;
                visited.push(last_child);
                if visited.len() > OUTLINE_DESCENT_LIMIT {
                    return Err(anyhow::anyhow!(
                        "join_block: descent exceeded {OUTLINE_DESCENT_LIMIT} steps from {id} — \
                         cycle in the outline? last visited: {:?}",
                        &visited[visited.len().saturating_sub(16)..]
                    )
                    .into());
                }
            }
        } else {
            let parent_id = block.parent_id().ok_or_else(|| {
                anyhow::anyhow!("Cannot join: block has no previous sibling and no parent")
            })?;
            // Ruling BS-1(a), 2026-08-18: a page's content is its TITLE — the
            // name of its org file and the target of every `[[link]]`. Merging
            // into it renames the page and re-homes the document, so Backspace
            // at the start of a document's first block does nothing at all.
            // Authoritative read, like every page-boundary guard: a `Page` tag
            // committed to the store but not yet in the matview would otherwise
            // read as a non-page and let the merge through.
            if self.is_page_authoritative(parent_id).await? {
                return Ok(OperationResult::irreversible(vec![]));
            }
            self.block_authoritative(parent_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("Cannot join: parent {parent_id} not found"))?
        };

        let target_uri = target.id().clone();
        let target_content = read_content_via_cells(self.cells(), &target_uri)
            .unwrap_or_else(|| target.content().to_string());
        let join_offset = target_content.len();
        let new_content = format!("{}{}", target_content, block_content);
        let target_id = target.id().to_string();

        let block_children: Vec<EntityUri> = ordered_child_ids(self, &join_block_uri).await?;
        // Captured before `block_children` is consumed by the re-parent loop:
        // the undo inverse is only exact for the leaf case (see the inverse
        // construction at the tail of this method).
        let block_had_children = !block_children.is_empty();

        // Case-B refusal (Phase 3.5): joining a first-child block into its
        // parent when it has children of its own would orphan or reposition
        // the grandchildren. LogSeq refuses this action in the same shape;
        // we mirror that here — Backspace at start of the first child with
        // its own subtree is a no-op rather than a partial mutation.
        if into_parent && !block_children.is_empty() {
            return Ok(OperationResult::irreversible(vec![]));
        }

        let mut changes = Vec::new();

        // Re-parent `id`'s children under `target_id`, appended after
        // `target`'s existing children. Only the case-A branch (prev
        // sibling exists) can reach this — the case-B-with-children
        // branch is refused above.
        //
        // We thread `last_after_id` (a stable block id) LOCALLY across
        // iterations instead of re-querying `target.children().last()` to
        // sidestep the SQL projection race: in Full (Loro) mode each
        // `move_to_position` commits to Loro synchronously, but the SQL
        // projection lands asynchronously via the outbound projector, so
        // a fresh `get_children(target_id)` mid-loop could miss the
        // child that was just re-parented. Item 4 phase 3: each iteration
        // calls `move_to_position(child, target, last_after_id)`, which
        // in Loro mode routes to `write_position` → `update_block_position`
        // (typed predecessor; no gen_key_between in the hot path) and in
        // SqlOnly mode falls back to the legacy compute + paired
        // `set_field` shape.
        if !block_children.is_empty() {
            let move_target_uri = target_uri.clone();
            // Same authority rule as above: the append anchor must be the
            // last child IN ORDER, not `.last()` of an unordered read.
            let mut last_after_uri: Option<EntityUri> =
                ordered_child_ids(self, &move_target_uri).await?.pop();
            for child_uri in block_children {
                let move_changes = self
                    .move_to_position(
                        &child_uri,
                        Placement::new(move_target_uri.clone(), last_after_uri.clone()),
                    )
                    .await?;
                changes.extend(move_changes);
                last_after_uri = Some(child_uri);
            }
        }

        let mut target_line = target.whole_line();
        target_line.content = target_content;
        let mut line = block.whole_line();
        line.content = block_content;
        let target_marks = target_line.marks.clone().unwrap_or_default();
        changes.extend(
            write_two_lines(
                self,
                &target_line,
                &new_content,
                &target_marks,
                crate::cell_registry::OtherLine::Remove(id),
                Some(&line),
            )
            .await?,
        );

        // Inverse: re-split the merge. `restore_split` recreates the
        // merged-away block at its recorded slot (after the merge target in the
        // prev-sibling case, or as first child in the child→parent case) and
        // resets the merge target's text and marks to what they were.
        //
        // Only the leaf case is reversible: when the merged-away block had its
        // own children they were re-parented under the target, and this single
        // inverse cannot restore that subtree placement exactly. Declare it
        // irreversible (fail loud rather than ship a lossy inverse) — the
        // caret-position no-ops (position != 0), the refused
        // case-B-with-children, and this case-A-with-children all stay
        // irreversible by construction.
        let inverse: UndoAction = if !block_had_children {
            let block_parent = block.stored_parent();
            // Slot anchor: the merged-away block sat directly after its
            // previous SIBLING (not the merge target, which the visible-outline
            // walk may have taken deeper); in the child→parent case it was the
            // parent's first child (anchor `None`).
            let after: Option<EntityUri> = if into_parent {
                None
            } else {
                Some(
                    prev_uri
                        .clone()
                        .expect("a non-into_parent join has a prev sibling"),
                )
            };
            use crate::__operations_block_operations;
            UndoAction::Undo(__operations_block_operations::restore_split_op(
                // OperationDispatcher overwrites this placeholder (see
                // split_block).
                "placeholder",
                &target_uri,
                rich_content_value(&target_line.content, &target_marks),
                id,
                line_value(&line),
                Placement::new(block_parent.clone(), after.clone()),
            ))
        } else {
            UndoAction::DeclaredIrreversible(
                "join_block: merged-away block had children re-parented under the target; a flat \
                 inverse cannot restore that subtree placement",
            )
        };

        // Focus moves to the merge target at the join boundary. Returned in
        // the op response (see `split_block`) rather than dispatched as a
        // backend `editor_focus` follow-up — the frontend applies it in
        // process, no Turso `editor_cursor` round-trip (ADR 0010).
        Ok(OperationResult {
            changes,
            undo: inverse,
            response: Some(focus_response(&target_id, join_offset as i64)),
            follow_ups: vec![],
            delivery: Delivery::Proven,
        })
    }

    /// Inverse primitive — recreate a block and reset a sibling's content.
    ///
    /// Recreates `block_id` from `line`, a whole line with every field, under
    /// `block_parent` (directly after `after_id`, or as the first child when
    /// `after_id` is `None`), and gives `target_id` the text and marks in
    /// `target_text`. Both lines are one write.
    ///
    /// This is the machine-generated inverse behind undo/redo of
    /// `split_block` / `join_block`; it is not a user-facing editor action.
    #[holon_macros::affects("content", "parent_id", "sort_key")]
    #[holon_macros::boundary_behavior(private_only)]
    #[holon_macros::reads("block.id", "block.parent_id", "block.sort_key")]
    #[holon_macros::reads("block.content", "block.content_type")]
    #[holon_macros::reads("block.source_language", "block.source_name")]
    #[holon_macros::reads("block.marks", "block.collapsed", "block.widget_only")]
    #[holon_macros::reads("block.block_type", "block.properties")]
    #[holon_macros::reads("block.tags", "block.task_state")]
    #[holon_macros::reads("block.requires", "block.advice_suppressed")]
    #[holon_macros::reads("block.contributes_to")]
    #[holon_macros::emits("block.id", "block.parent_id", "block.sort_key")]
    #[holon_macros::emits("block.content", "block.content_type")]
    #[holon_macros::emits("block.source_language", "block.source_name")]
    #[holon_macros::emits("block.marks", "block.collapsed", "block.widget_only")]
    #[holon_macros::emits("block.block_type", "block.properties")]
    #[holon_macros::emits("block.tags", "block.task_state")]
    #[holon_macros::emits("block.requires", "block.advice_suppressed")]
    #[holon_macros::emits("block.contributes_to")]
    #[holon_macros::emits(excluded("block.after_block_id", "a positional anchor, not a column"))]
    #[holon_macros::marking_delta(block(structural = produces, text = produces, existence = produces))]
    async fn restore_split(
        &self,
        target_id: &EntityUri,
        target_text: Value,
        block_id: &EntityUri,
        line: Value,
        #[may_be_root]
        #[placement(parent = "block_parent", after = "after_id")]
        to: Placement,
    ) -> Result<OperationResult> {
        let Value::Object(target_text) = &target_text else {
            return Err(anyhow::anyhow!("restore_split: target_text {target_text:?}").into());
        };
        let (text, marks) = rich_content(target_text)?;
        let line = line_of(line)?;
        if line.id != *block_id {
            return Err(anyhow::anyhow!("restore_split: {block_id} is not {}", line.id).into());
        }
        let mut target = self
            .block_authoritative(target_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("restore_split: target {target_id} not found"))?
            .whole_line();
        if let Some(live) = read_content_via_cells(self.cells(), target_id) {
            target.content = live;
        }
        let changes = write_two_lines(
            self,
            &target,
            &text,
            &marks,
            crate::cell_registry::OtherLine::Put {
                line: &line,
                to: &to,
            },
            None,
        )
        .await?;

        use crate::__operations_block_operations;
        Ok(OperationResult::new(
            changes,
            __operations_block_operations::restore_join_op(
                "placeholder",
                target_id,
                target.content,
                block_id,
            ),
        ))
    }

    /// Inverse primitive — delete a leaf block and reset a sibling's content.
    ///
    /// The exact inverse of [`restore_split`]. Deletes `deleted_id` and resets
    /// `target_id`'s content to `target_content`. `deleted_id` MUST be a leaf:
    /// a block with children cannot be deleted and later restored by this
    /// single primitive (its subtree would be orphaned), so that is a loud
    /// error rather than a lossy inverse. `split_block`'s new block is always a
    /// leaf, and `join_block` only chooses this inverse for the leaf case, so
    /// the guard never trips on the sanctioned paths. Refused when `deleted_id`
    /// is a shared page ([`crate::ShareExitRefused`]).
    ///
    /// The arcs are `delete`'s plus the target's content: the whole deleted row
    /// leaves, including its edge sets, and `set_field` then rewrites the
    /// target's text.
    #[holon_macros::affects("content", "parent_id", "sort_key")]
    #[holon_macros::boundary_behavior(private_only)]
    #[holon_macros::reads("block.id", "block.parent_id", "block.sort_key")]
    #[holon_macros::reads("block.content", "block.content_type")]
    #[holon_macros::reads("block.source_language", "block.source_name")]
    #[holon_macros::reads("block.marks", "block.collapsed", "block.widget_only")]
    #[holon_macros::reads("block.block_type", "block.properties")]
    #[holon_macros::reads("block.tags", "block.task_state")]
    #[holon_macros::reads("block.requires", "block.advice_suppressed")]
    #[holon_macros::reads("block.contributes_to")]
    #[holon_macros::emits("block.id", "block.parent_id", "block.sort_key")]
    #[holon_macros::emits("block.content", "block.content_type")]
    #[holon_macros::emits("block.source_language", "block.source_name")]
    #[holon_macros::emits("block.marks", "block.collapsed", "block.widget_only")]
    #[holon_macros::emits("block.block_type", "block.properties")]
    #[holon_macros::emits("block.tags", "block.task_state")]
    #[holon_macros::emits("block.requires", "block.advice_suppressed")]
    #[holon_macros::emits("block.contributes_to")]
    #[holon_macros::marking_delta(block(structural = consumes, text = produces, existence = produces))]
    async fn restore_join(
        &self,
        target_id: &EntityUri,
        target_content: String,
        deleted_id: &EntityUri,
    ) -> Result<OperationResult> {
        refuse_share_exit(
            self.cells(),
            deleted_id,
            crate::cell_registry::RemovingAction::UndoSplit,
        )
        .await?;
        let block = self
            .block_authoritative(deleted_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("restore_join: block {deleted_id} not found"))?;

        // Leaf-only guard.
        let children: Vec<EntityUri> = match self.ordering() {
            Some(ordering) => ordering.children(deleted_id).await?,
            None => self
                .get_children(deleted_id)
                .await?
                .iter()
                .map(|c| c.id().clone())
                .collect(),
        };
        if !children.is_empty() {
            return Err(anyhow::anyhow!(
                "restore_join: block {deleted_id} has {} children; the leaf-only inverse cannot \
                 restore a subtree",
                children.len()
            )
            .into());
        }

        // Capture the block's full pre-delete state + its slot so the returned
        // inverse (restore_split) can recreate it exactly.
        let mut line = block.whole_line();
        if let Some(live) = read_content_via_cells(self.cells(), deleted_id) {
            line.content = live;
        }
        let block_parent = block.stored_parent();
        let after = self
            .prev_sibling_authoritative(deleted_id)
            .await?
            .map(|p| p.id().clone());

        // Capture the target's current content for the redo inverse.
        let target_prior = match read_content_via_cells(self.cells(), target_id) {
            Some(c) => c,
            None => self
                .get_by_id(target_id.as_str())
                .await?
                .ok_or_else(|| anyhow::anyhow!("restore_join: target {target_id} not found"))?
                .content()
                .to_string(),
        };

        // Delete the block through the same seam split/join use.
        let mut changes = Vec::new();
        let wrote_via_cell = delete_block_via_cells(self.cells(), deleted_id).await?;
        if !wrote_via_cell {
            // ALLOW(fallback): SqlOnly / synthetic store — no Loro authority.
            let delete_result = self.delete(deleted_id.as_str()).await?;
            changes.extend(delete_result.changes);
        }
        if let Some(reg) = self.cells() {
            reg.on_entity_deleted(deleted_id);
        }

        // Reset the target's content.
        let content_result = self
            .set_field(target_id.as_str(), "content", Value::String(target_content))
            .await?;
        changes.extend(content_result.changes);

        // Inverse: expand again (recreate `deleted_id` at its slot, restore the
        // target's pre-restore content).
        use crate::__operations_block_operations;
        Ok(OperationResult::new(
            changes,
            __operations_block_operations::restore_split_op(
                "placeholder",
                target_id,
                rich_content_value(&target_prior, &[]),
                deleted_id,
                line_value(&line),
                Placement::new(block_parent.clone(), after.clone()),
            ),
        ))
    }

    /// Move a block up (swap with previous sibling)
    ///
    /// The arcs are `move_block`'s: the move is the only write, and the block
    /// and the two siblings ahead of it are read as full rows.
    #[holon_macros::affects("parent_id", "sort_key")]
    #[holon_macros::menu_exposure(action_bar)]
    #[holon_macros::boundary_behavior(private_only)]
    #[holon_macros::reads("block.id", "block.parent_id", "block.sort_key")]
    #[holon_macros::reads("block.content", "block.content_type")]
    #[holon_macros::reads("block.source_language", "block.source_name")]
    #[holon_macros::reads("block.marks", "block.collapsed", "block.widget_only")]
    #[holon_macros::reads("block.block_type", "block.properties")]
    #[holon_macros::reads("block.tags", "block.task_state")]
    #[holon_macros::reads("block.requires", "block.advice_suppressed")]
    #[holon_macros::reads("block.contributes_to")]
    #[holon_macros::emits("block.parent_id", "block.sort_key")]
    #[holon_macros::marking_delta(block(structural = relocates, text = untouched, existence = reads))]
    async fn move_up(&self, id: &EntityUri) -> Result<OperationResult> {
        // Capture old state
        let block = self
            .block_authoritative(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Block not found"))?;
        let parent_uri = block
            .parent_id()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Cannot move root block"))?;
        let old_predecessor = self.prev_sibling_authoritative(id).await?;

        let prev_sibling: T = self
            .prev_sibling_authoritative(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Cannot move up: no previous sibling"))?;

        // Get the sibling before prev_sibling
        let before_prev: Option<T> = self.prev_sibling_authoritative(prev_sibling.id()).await?;

        // Execute move and collect FieldDeltas
        let move_result = if let Some(before_id) = before_prev {
            let before_uri = before_id.id().clone();
            self.move_block(
                id,
                Placement::new(parent_uri.clone(), Some(before_uri.clone())),
            )
            .await?
        } else {
            // Move to beginning
            self.move_block(id, Placement::new(parent_uri.clone(), None))
                .await?
        };

        // Return inverse (move down - restore original position) using
        // macro-generated helper Use move_block_op to restore exact old
        // position (move_up_op is relative, not absolute)
        use crate::__operations_block_operations;

        let old_pred_uri = old_predecessor.as_ref().map(|p| p.id().clone());
        Ok(OperationResult::new(
            move_result.changes,
            __operations_block_operations::move_block_op(
                "placeholder", /* OperationDispatcher overwrites this with the resolved
                                * entity_name (see operation_dispatcher.rs:504). EntityName::new
                                * debug-asserts on empty/invalid scheme, so we use a valid
                                * placeholder. */
                id,
                Placement::new(parent_uri.clone(), old_pred_uri.clone()),
            ),
        ))
    }

    /// Embed another entity inline by inserting a transclusion marker into the
    /// content.
    ///
    /// The `target_uri` is an EntityUri string (e.g. `block:some-id`,
    /// `todoist-task:123`). Inserts `{{transclude:target_uri}}` at the end
    /// of the block's content.
    ///
    /// The transclusion marker is appended through `set_field("content")`, so
    /// text is the one place written; the subject is read as a full row.
    #[holon_macros::affects("content")]
    #[holon_macros::menu_exposure(listed)]
    #[holon_macros::boundary_behavior(private_only)]
    #[holon_macros::reads("block.id", "block.parent_id", "block.sort_key")]
    #[holon_macros::reads("block.content", "block.content_type")]
    #[holon_macros::reads("block.source_language", "block.source_name")]
    #[holon_macros::reads("block.marks", "block.collapsed", "block.widget_only")]
    #[holon_macros::reads("block.block_type", "block.properties")]
    #[holon_macros::reads("block.tags", "block.task_state")]
    #[holon_macros::reads("block.requires", "block.advice_suppressed")]
    #[holon_macros::reads("block.contributes_to")]
    #[holon_macros::emits("block.content")]
    #[holon_macros::marking_delta(block(structural = untouched, text = produces, existence = reads))]
    async fn embed_entity(
        &self,
        id: &EntityUri,
        #[entity_ref("block")] target_uri: &EntityUri,
    ) -> Result<OperationResult> {
        let id_str = id.as_str();
        let block = self
            .get_by_id(id_str)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Block not found"))?;

        // Prefer live (Loro) view via the cell registry to capture any
        // pending in-memory edits.
        let embed_uri = id.clone();
        let old_content = read_content_via_cells(self.cells(), &embed_uri)
            .unwrap_or_else(|| block.content().to_string());
        let marker = format!("{{{{transclude:{}}}}}", target_uri.as_str());
        let new_content = if old_content.is_empty() {
            marker
        } else {
            format!("{old_content}\n{marker}")
        };

        // `set_field` is the single content-write seam: it routes through
        // the cell registry (Loro in Full mode) and falls back to a direct
        // SQL write when no cell route exists.
        let changes = self
            .set_field(id_str, "content", Value::String(new_content))
            .await?
            .changes;

        use crate::__operations_crud_operations;
        Ok(OperationResult::new(
            changes,
            __operations_crud_operations::set_field_op(
                "placeholder", /* Overwritten by OperationDispatcher post-execute (see
                                * operation_dispatcher.rs:504) */
                id_str,
                "content",
                Value::String(old_content),
            ),
        ))
    }

    /// Move a block down (swap with next sibling)
    ///
    /// The arcs are `move_block`'s: the move is the only write, and the block
    /// and its two neighbouring siblings are read as full rows.
    #[holon_macros::affects("parent_id", "sort_key")]
    #[holon_macros::menu_exposure(action_bar)]
    #[holon_macros::boundary_behavior(private_only)]
    #[holon_macros::reads("block.id", "block.parent_id", "block.sort_key")]
    #[holon_macros::reads("block.content", "block.content_type")]
    #[holon_macros::reads("block.source_language", "block.source_name")]
    #[holon_macros::reads("block.marks", "block.collapsed", "block.widget_only")]
    #[holon_macros::reads("block.block_type", "block.properties")]
    #[holon_macros::reads("block.tags", "block.task_state")]
    #[holon_macros::reads("block.requires", "block.advice_suppressed")]
    #[holon_macros::reads("block.contributes_to")]
    #[holon_macros::emits("block.parent_id", "block.sort_key")]
    #[holon_macros::marking_delta(block(structural = relocates, text = untouched, existence = reads))]
    async fn move_down(&self, id: &EntityUri) -> Result<OperationResult> {
        // Capture old state
        let block = self
            .block_authoritative(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Block not found"))?;
        let parent_uri = block
            .parent_id()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Cannot move root block"))?;
        let old_predecessor = self.prev_sibling_authoritative(id).await?;

        let next_sibling: T = self
            .next_sibling_authoritative(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Cannot move down: no next sibling"))?;

        // Execute move after next_sibling and collect FieldDeltas
        let next_sibling_uri = next_sibling.id().clone();
        let move_result = self
            .move_block(
                id,
                Placement::new(parent_uri.clone(), Some(next_sibling_uri.clone())),
            )
            .await?;

        // Return inverse (move up - restore original position) using
        // macro-generated helper
        use crate::__operations_block_operations;

        let old_pred_uri = old_predecessor.as_ref().map(|p| p.id().clone());
        Ok(OperationResult::new(
            move_result.changes,
            __operations_block_operations::move_block_op(
                "placeholder", /* OperationDispatcher overwrites this with the resolved
                                * entity_name (see operation_dispatcher.rs:504). EntityName::new
                                * debug-asserts on empty/invalid scheme, so we use a valid
                                * placeholder. */
                id,
                Placement::new(parent_uri.clone(), old_pred_uri.clone()),
            ),
        ))
    }

    /// Delete a block **and its entire subtree** (every descendant).
    ///
    /// This is the EXPLICIT cascade variant. The bare `delete` op refuses a
    /// non-leaf block (destructive-delete ruling 2026-07-21) so that no caller
    /// — keyboard, menu, or MCP/agent — cascades a subtree away by accident.
    /// This op is how a caller opts INTO the cascade after confirming intent.
    ///
    /// Loro authority (`cells()` present): a single `tree.delete` cascades the
    /// whole subtree — routed through the cell registry, the same path
    /// `join_block` uses, so the outbound projector emits the SQL deletes.
    /// SqlOnly / synthetic substrate (no cell route): descendants are deleted
    /// deepest-first so every `delete` sees a leaf and the fail-closed
    /// non-leaf guard is never tripped, then the now-childless root.
    ///
    /// Declared irreversible: faithfully resurrecting an ordered subtree is out
    /// of scope (fail-loud, never a lossy inverse) — the same line the leaf
    /// `delete` inverse draws. Every share whose mount is in the subtree goes
    /// through its exit: a share received is left, a share made here is
    /// revoked.
    ///
    /// The arcs are `delete`'s, which this op runs once per subtree member: no
    /// place a single delete leaves untouched survives a cascade of them.
    #[holon_macros::menu_exposure(listed)]
    #[holon_macros::boundary_behavior(private_only)]
    #[holon_macros::reads("block.id", "block.parent_id", "block.sort_key")]
    #[holon_macros::reads("block.content", "block.content_type")]
    #[holon_macros::reads("block.source_language", "block.source_name")]
    #[holon_macros::reads("block.marks", "block.collapsed", "block.widget_only")]
    #[holon_macros::reads("block.block_type", "block.properties")]
    #[holon_macros::reads("block.tags", "block.task_state")]
    #[holon_macros::reads("block.requires", "block.advice_suppressed")]
    #[holon_macros::reads("block.contributes_to")]
    #[holon_macros::emits("block.id", "block.parent_id", "block.sort_key")]
    #[holon_macros::emits("block.content", "block.content_type")]
    #[holon_macros::emits("block.source_language", "block.source_name")]
    #[holon_macros::emits("block.marks", "block.collapsed", "block.widget_only")]
    #[holon_macros::emits("block.block_type", "block.properties")]
    #[holon_macros::emits("block.tags", "block.task_state")]
    #[holon_macros::emits("block.requires", "block.advice_suppressed")]
    #[holon_macros::emits("block.contributes_to")]
    #[holon_macros::marking_delta(block(structural = consumes, text = untouched, existence = produces))]
    async fn delete_subtree(&self, id: &EntityUri) -> Result<OperationResult> {
        match delete_exiting_shares_via_cells(self.cells(), id).await? {
            crate::cell_registry::TreeDelete::DeletedExitingShares(exited) => {
                return Ok(OperationResult::declared_irreversible(
                    crate::cell_registry::share_exiting_delete_changes(id.as_str(), &exited),
                    "delete_subtree of a subtree holding a share's mount takes the share off \
                     this device: a share received is left, a share made here is revoked; \
                     restoring either takes a new ticket",
                ));
            }
            crate::cell_registry::TreeDelete::Deleted => {
                return Ok(OperationResult::declared_irreversible(
                    Vec::new(),
                    "delete_subtree: subtree resurrection not implemented (Loro authority)",
                ));
            }
            crate::cell_registry::TreeDelete::NotInTree => {}
        }
        let descendants: Vec<T> = self.descendants_authoritative(id).await?;
        // Deepest-first: a node is deleted only after all of its descendants,
        // so each `self.delete` operates on a leaf and the fail-closed non-leaf
        // guard is never tripped. The rank is derived from `parent_id` WITHIN
        // the returned set — the tree is the only authority on depth.
        let mut ranked = subtree_ranked_deepest_first(id, &descendants)?;
        ranked.sort_by_key(|(rank, _)| std::cmp::Reverse(*rank));
        for (_, d) in &ranked {
            self.delete(d.id().as_str()).await?;
        }
        self.delete(id.as_str()).await?;
        Ok(OperationResult::declared_irreversible(
            Vec::new(),
            "delete_subtree: subtree resurrection not implemented",
        ))
    }

    /// Delete a block but **keep its children**: reparent every child to the
    /// deleted block's parent, spliced in at the block's own sibling slot so
    /// relative order is preserved (destructive-delete ruling 2026-07-21).
    ///
    /// The reparent threads the positional anchor exactly like `join_block`:
    /// children are read IN ORDER from the positional authority, then each is
    /// `move_to_position`-ed after its predecessor starting from the deleted
    /// block's own predecessor sibling — so the children take the block's slot
    /// among its siblings in their original order. Once the block is a leaf it
    /// is deleted through the Loro authority when present, else the SQL row
    /// directly.
    ///
    /// Declared irreversible: the reparent + delete pair has no exact single
    /// inverse (mirrors `join_block`'s with-children case). Refused on a
    /// shared page ([`crate::ShareExitRefused`]).
    ///
    /// The arcs are `delete`'s — the whole subject row leaves — and the
    /// structural flow is `consumes` for that reason, even though the children
    /// the op reparents only move: the declared `parent_id` / `sort_key`
    /// out-arcs carry that half.
    #[holon_macros::affects("parent_id", "sort_key")]
    #[holon_macros::menu_exposure(listed)]
    #[holon_macros::boundary_behavior(crossing_widens)]
    #[holon_macros::reads("block.id", "block.parent_id", "block.sort_key")]
    #[holon_macros::reads("block.content", "block.content_type")]
    #[holon_macros::reads("block.source_language", "block.source_name")]
    #[holon_macros::reads("block.marks", "block.collapsed", "block.widget_only")]
    #[holon_macros::reads("block.block_type", "block.properties")]
    #[holon_macros::reads("block.tags", "block.task_state")]
    #[holon_macros::reads("block.requires", "block.advice_suppressed")]
    #[holon_macros::reads("block.contributes_to")]
    #[holon_macros::emits("block.id", "block.parent_id", "block.sort_key")]
    #[holon_macros::emits("block.content", "block.content_type")]
    #[holon_macros::emits("block.source_language", "block.source_name")]
    #[holon_macros::emits("block.marks", "block.collapsed", "block.widget_only")]
    #[holon_macros::emits("block.block_type", "block.properties")]
    #[holon_macros::emits("block.tags", "block.task_state")]
    #[holon_macros::emits("block.requires", "block.advice_suppressed")]
    #[holon_macros::emits("block.contributes_to")]
    #[holon_macros::marking_delta(block(structural = consumes, text = untouched, existence = produces))]
    async fn delete_keep_children(&self, id: &EntityUri) -> Result<OperationResult> {
        refuse_share_exit(
            self.cells(),
            id,
            crate::cell_registry::RemovingAction::DeleteKeepingChildren,
        )
        .await?;
        let id_str = id.as_str();
        let block: T = self
            .block_authoritative(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Block not found"))?;
        let parent_uri = block
            .parent_id()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Cannot delete_keep_children on a root block"))?;

        // Children IN ORDER from the positional authority — `get_children` is
        // an unordered `get_all` filter (same authority rule as `join_block`).
        let children: Vec<EntityUri> = match self.ordering() {
            Some(ordering) => ordering.children(id).await?,
            None => self
                .get_children(id)
                .await?
                .iter()
                .map(|c| c.id().clone())
                .collect(),
        };

        // Splice the children into the block's OWN slot: anchor on the block's
        // predecessor sibling, then thread each moved child as the next anchor
        // so their relative order is preserved.
        let mut changes = Vec::new();
        let mut last_after: Option<EntityUri> = self
            .prev_sibling_authoritative(id)
            .await?
            .map(|p| p.id().clone());
        for child in children {
            let move_changes = self
                .move_to_position(
                    &child,
                    Placement::new(parent_uri.clone(), last_after.clone()),
                )
                .await?;
            changes.extend(move_changes);
            last_after = Some(child);
        }

        // `id` is now a leaf — delete it through the Loro authority when
        // available, else the SQL row directly (mirrors `join_block`).
        if !delete_block_via_cells(self.cells(), id).await? {
            let delete_result = self.delete(id_str).await?;
            changes.extend(delete_result.changes);
        }

        Ok(OperationResult::declared_irreversible(
            changes,
            "delete_keep_children: reparent+delete not yet invertible",
        ))
    }
}

/// `move_block` with its up-front reads already answered by the caller.
///
/// A separate trait because EVERY async method on [`BlockOperations`] becomes
/// an entry in the operation catalog, and this is not an operation — it is the
/// same operation reached by a caller that already holds the rows.
/// Blanket-implemented, so every `BlockOperations` impl has it.
#[async_trait]
pub trait BlockMovePrefetched<T>: BlockOperations<T>
where
    T: BlockEntity + MaybeSendSync + 'static,
{
    /// [`move_block`](Self::move_block) with its three up-front reads
    /// optionally answered by the caller — see [`MovePrefetch`] for the
    /// freshness contract. Not itself an operation: `move_block` is the
    /// catalog entry and this is the seam its structural callers reach.
    async fn move_block_prefetched(
        &self,
        id: &EntityUri,
        parent_id: &EntityUri,
        after_block_id: Option<&EntityUri>,
        prefetch: MovePrefetch,
    ) -> Result<OperationResult> {
        let id_str = id.as_str();
        // Capture old state before mutation
        let (old_parent_uri, moved_is_page) = match prefetch.block {
            Some(facts) => facts,
            None => {
                let maybe_block: Option<T> = self.block_authoritative(id).await?;
                let block: T =
                    maybe_block.ok_or_else(|| anyhow::anyhow!("Block not found: {id_str}"))?;
                // The root sentinel is a legal ORIGIN, not only a legal
                // destination (root-sentinel ruling, 2026-08-23): a block
                // sitting at the root is not the root itself, and
                // `rehome_entity`'s inverse is exactly this move back off it.
                // Read through `stored_parent`, because `parent_id()` narrows
                // the sentinel away to `None`.
                let old_parent_uri = block.stored_parent();
                // `is_no_parent` tests the SCHEME, so any `sentinel:` uri
                // passes — harmless while `no_parent` is the only one minted.
                if !old_parent_uri.is_block() && !old_parent_uri.is_no_parent() {
                    return Err(anyhow::anyhow!(
                        "move_block: block '{id_str}' hangs off '{old_parent_uri}', which is \
                         neither a block nor the no-parent root — there is no placement to move \
                         it out of",
                    )
                    .into());
                }
                // Page-ness from the WRITE authority, never from `block`: this
                // decode defaults every `#[edge_field]` to empty, so a stored
                // `Page` reads back as a non-page and the guard below could
                // never fire. `is_page_authoritative` is what page-boundary
                // guards are required to read.
                (old_parent_uri, self.is_page_authoritative(id).await?)
            }
        };
        let old_predecessor: Option<EntityUri> = match prefetch.old_predecessor {
            Some(pred) => pred,
            None => self
                .prev_sibling_authoritative(id)
                .await?
                .map(|pred| pred.id().clone()),
        };

        // The destination's page-ness — the only fact the move needs about it.
        //
        // The root sentinel is a legal destination that no read can resolve: it
        // is the FK anchor row, deliberately excluded from the `block` matview
        // `get_by_id` reads, so looking it up would search the one relation
        // that hides it. Its page-ness is a fact, not a lookup — the anchor is
        // not a page — so it is supplied directly and the guard below still
        // runs on it. The skip is keyed on that exact id: any other
        // unresolvable destination must still fail.
        let parent_is_page = match prefetch.new_parent {
            Some(is_page) => is_page,
            None if *parent_id == EntityUri::no_parent() => false,
            None => {
                // BOTH facts from the write authority. `is_page_authoritative`
                // alone cannot stand in for the existence check: an absent
                // destination has no tags either, so it would answer "not a
                // page" instead of refusing the move. Reading existence from
                // the projection instead was a read-your-own-write bug — a
                // compound that creates a page and then moves children under it
                // raced the Loro→SQL reconcile and failed with this very error.
                if !self.exists_authoritative(parent_id).await? {
                    return Err(anyhow::anyhow!("Parent not found: {parent_id}").into());
                }
                self.is_page_authoritative(parent_id).await?
            }
        };

        // No-pages-under-non-pages (interim ruling 2026-07-13, Fork B B1): a
        // page block may only be reparented under another page (an org file
        // nests only under an org file). Enforced HERE, at the single shared
        // write chokepoint for every reparenting op — `move_block` itself plus
        // `indent`/`outdent`/ `move_up`/`move_down`, which all route through it
        // — so both the SQL and Loro providers (each using this default
        // `BlockOperations` impl) reject it identically. This is the WRITE-side
        // guard; `name_chain` (writeback) is the downstream READ-side tripwire.
        // Fail loud rather than let the prohibited topology land and surface
        // deep in writeback. ADR 0031 Enforcement: declared EXCLUDED from the
        // catalog's guard machinery. This judges the PROSPECTIVE parent of a
        // move that has not happened; a declared guard reads the CURRENT world,
        // where it is trivially false for exactly this move. Do not swap one
        // for the other — the truth-table bridge proves agreement over a
        // topology, not this substitution.
        if crate::block_op_catalog::page_under_non_page_prohibited(
            moved_is_page,
            Some(parent_is_page),
        ) {
            return Err(anyhow::anyhow!(
                "move_block: refusing to reparent page block '{}' under non-page parent '{}' — \
                 pages under non-pages are prohibited (interim ruling 2026-07-13); a page may only \
                 nest under another page",
                id_str,
                parent_id.as_str(),
            )
            .into());
        }

        let mut changes = self
            .move_to_position(
                id,
                Placement::new(parent_id.clone(), after_block_id.cloned()),
            )
            .await?;
        // Disclose the reparent itself: `move_to_position` reports no deltas
        // (ordering-internal), but parent_id DID change — propagation consumers
        // and the undo precondition both need the true field-level change.
        changes.push(FieldDelta::new(
            id_str,
            "parent_id",
            Value::String(old_parent_uri.as_str().to_string()),
            Value::String(parent_id.as_str().to_string()),
        ));
        // The order change, as the anchor that places the block. HistoryOnly:
        // the stored order key is recomputed on every place, so it is never a
        // staleness fingerprint (undo.rs `is_derived_positional_field`).
        let anchor = |pred: Option<&EntityUri>| {
            pred.map_or(Value::Null, |p| Value::String(p.as_str().to_string()))
        };
        changes.push(FieldDelta::history_only(
            id_str,
            "after_block_id",
            anchor(old_predecessor.as_ref()),
            anchor(after_block_id),
        ));
        // Return inverse operation using macro-generated helper
        use crate::__operations_block_operations;

        // Entity name will be set by OperationProvider when operation is
        // executed
        Ok(OperationResult::new(
            changes,
            __operations_block_operations::move_block_op(
                "placeholder", /* OperationDispatcher overwrites this with the resolved
                                * entity_name (see operation_dispatcher.rs:504). EntityName::new
                                * debug-asserts on empty/invalid scheme, so we use a valid
                                * placeholder. */
                id,
                Placement::new(old_parent_uri.clone(), old_predecessor.clone()),
            ),
        ))
    }
}

#[async_trait]
impl<T, S> BlockMovePrefetched<T> for S
where
    S: BlockOperations<T> + ?Sized,
    T: BlockEntity + MaybeSendSync + 'static,
{
}

/// Rename operations (for entities with a name field)
///
/// This trait provides a rename operation for entities that have a name or
/// title that can be changed.
#[holon_macros::operations_trait]
#[async_trait]
pub trait RenameOperations<T>: MaybeSendSync
where
    T: MaybeSendSync + 'static,
{
    /// Rename an entity
    #[holon_macros::affects("name")]
    #[holon_macros::boundary_behavior(identity_op)]
    async fn rename(&self, id: &str, name: String) -> Result<OperationResult>;
}

/// Move operations (for entities with hierarchical structure)
///
/// This trait provides a move operation for entities that can be moved within
/// a hierarchical structure, such as directories, files, or blocks.
#[holon_macros::operations_trait]
#[async_trait]
pub trait MoveOperations<T>: MaybeSendSync
where
    T: MaybeSendSync + 'static,
{
    /// Move an entity to a different position within a hierarchical structure
    ///
    /// # Parameters
    /// * `id` - Entity ID to move
    /// * `to` - Target parent and optional anchor entity (move after this
    ///   entity, or to the beginning if None)
    #[holon_macros::affects("parent_id", "sort_key")]
    #[holon_macros::boundary_behavior(crossing_widens)]
    async fn move_entity(
        &self,
        id: &str,
        #[placement(parent = "parent_id", after = "after_id")] to: Placement,
    ) -> Result<OperationResult>;
}

/// Incremental text-edit operations (for entities with editable text content).
///
/// Used by interactive editors that issue per-keystroke / per-IME-event
/// edits. Unlike `set_field("content", new_text)` (wholesale replace),
/// these target a specific Unicode-scalar position so Loro Peritext marks
/// can adjust according to their `ExpandType` policy without losing state.
///
/// Position and length parameters are `i64` at the operation surface
/// (matching the project convention used by `split_block` etc.);
/// implementations validate non-negativity and convert to `usize` internally.
#[holon_macros::operations_trait]
#[async_trait]
pub trait TextOperations<T>: MaybeSendSync
where
    T: MaybeSendSync + 'static,
{
    /// Insert `text` at Unicode-scalar offset `pos` in the entity's text.
    #[holon_macros::affects("content")]
    #[holon_macros::boundary_behavior(private_only)]
    async fn insert_text(&self, id: &str, pos: i64, text: String) -> Result<OperationResult>;

    /// Delete `len` Unicode scalars starting at `pos`.
    #[holon_macros::affects("content")]
    #[holon_macros::boundary_behavior(private_only)]
    async fn delete_text(&self, id: &str, pos: i64, len: i64) -> Result<OperationResult>;
}

/// Inline-mark operations (for entities with rich-text content).
///
/// Incremental commands used by interactive rich-text editors. These do
/// **not** wholesale-replace the mark set the way `set_field("content",
/// Object{text, marks})` does — they target a single Unicode-scalar range
/// without disturbing marks of other keys or disjoint same-key spans.
///
/// Range parameters are `(start, end)` Unicode-scalar offsets, half-open
/// `[start, end)`. `mark_json` carries the JSON form of an `InlineMark`
/// (round-tripped via `holon_api::marks_*_json`-style serializers); `key`
/// is the stable Loro key returned by `InlineMark::loro_key()` (e.g.
/// `"bold"`, `"italic"`, `"link"`).
///
/// Implementations should reject application on entities where rich text is
/// not meaningful (e.g. SQL-only datasources, source-code blocks).
#[holon_macros::operations_trait]
#[async_trait]
pub trait MarkOperations<T>: MaybeSendSync
where
    T: MaybeSendSync + 'static,
{
    /// Apply a single inline mark over `[range_start, range_end)`.
    /// Other marks (different keys, or same key on disjoint ranges) are
    /// preserved. `mark_json` is the JSON form of an `InlineMark` value.
    ///
    /// Range parameters are `i64` at the operation surface (matching the
    /// project convention used by `split_block` etc.); implementations
    /// validate non-negativity and convert to `usize` internally.
    #[holon_macros::affects("marks")]
    #[holon_macros::boundary_behavior(private_only)]
    async fn apply_mark(
        &self,
        id: &str,
        range_start: i64,
        range_end: i64,
        mark_json: String,
    ) -> Result<OperationResult>;

    /// Remove the inline mark identified by `key` over `[range_start,
    /// range_end)`. Existing same-key spans that overlap the range are
    /// split or shortened; disjoint portions remain.
    #[holon_macros::affects("marks")]
    #[holon_macros::boundary_behavior(private_only)]
    async fn remove_mark(
        &self,
        id: &str,
        range_start: i64,
        range_end: i64,
        key: String,
    ) -> Result<OperationResult>;
}

/// Task management operations (for any task-like entity)
///
/// This trait provides operations for managing task properties like completion,
/// priority, and due dates. It requires that the entity type implements
/// `TaskEntity`
#[holon_macros::operations_trait]
#[async_trait]
pub trait TaskOperations<T>: MaybeSendSync
where
    T: TaskEntity + MaybeSendSync + 'static,
{
    /// Set task title
    #[holon_macros::affects("title")]
    #[holon_macros::boundary_behavior(private_only)]
    async fn set_title(&self, id: &str, title: &str) -> Result<OperationResult>;

    /// Returns the valid states for this task type with progress information
    ///
    /// Examples:
    /// - Todoist: `[{state: "active", progress: 0.0, is_done: false, is_active:
    ///   true}, ...]`
    /// - Org Mode: `[{state: "TODO", progress: 0.0, ...}, {state: "DOING",
    ///   progress: 50.0, ...}, ...]`
    fn completion_states_with_progress(&self) -> Vec<CompletionStateInfo>;

    /// Set task state (e.g., "completed", "TODO", "DOING", "DONE", "WAITING")
    #[holon_macros::affects("task_state")]
    #[holon_macros::enum_from(method = "completion_states_with_progress", param = "task_state")]
    #[holon_macros::boundary_behavior(private_only)]
    async fn set_state(&self, id: &str, task_state: String) -> Result<OperationResult>;

    /// Cycle to the next task state. "" → TODO → DOING → DONE → "".
    #[holon_macros::affects("task_state")]
    #[holon_macros::menu_exposure(action_bar)]
    #[holon_macros::boundary_behavior(private_only)]
    async fn cycle_task_state(&self, id: &str) -> Result<OperationResult>;

    /// Set task priority (1=highest, 4=lowest)
    #[holon_macros::affects("priority")]
    #[holon_macros::boundary_behavior(private_only)]
    async fn set_priority(&self, id: &str, priority: i64) -> Result<OperationResult>;

    /// Set task due date
    #[holon_macros::affects("due_date")]
    #[holon_macros::boundary_behavior(private_only)]
    async fn set_due_date(
        &self,
        id: &str,
        due_date: Option<DateTime<Utc>>,
    ) -> Result<OperationResult>;
}

// Types that need BlockDataSourceHelpers and BlockOperations must opt in
// explicitly. Example:
//   impl BlockDataSourceHelpers<MyBlock> for MyDataSource {}
//   impl BlockOperations<MyBlock> for MyDataSource {}

/// Operations on the operation log for undo/redo functionality.
///
/// This trait provides methods for:
/// - Logging new operations with their inverses
/// - Marking operations as undone/redone
/// - Trimming old operations
///
/// Undo/redo candidates are retrieved via PRQL queries, not through this trait.
/// Implementors interact with the persistent `operations` table.
#[async_trait]
pub trait OperationLogOperations: MaybeSendSync {
    /// Log a new operation with its inverse.
    ///
    /// Inserts the operation into the log and trims old entries if needed.
    /// Returns the assigned log entry ID.
    async fn log_operation(&self, operation: Operation, inverse: UndoAction) -> Result<i64>;

    /// Mark an operation as undone.
    async fn mark_undone(&self, id: i64) -> Result<()>;

    /// Mark an operation as redone (restore to normal status).
    async fn mark_redone(&self, id: i64) -> Result<()>;

    /// Clear the redo stack (mark all undone operations as cancelled).
    ///
    /// Called when a new operation is executed to invalidate the redo history.
    async fn clear_redo_stack(&self) -> Result<()>;

    /// Get the maximum number of operations to retain.
    fn max_log_size(&self) -> usize {
        100
    }
}

// =============================================================================
// Block trait implementations for holon_api::Block
// =============================================================================

impl BlockEntity for holon_api::block::Block {
    fn id(&self) -> &EntityUri {
        &self.id
    }

    fn whole_line(&self) -> holon_api::Block {
        self.clone()
    }

    fn parent_id(&self) -> Option<&EntityUri> {
        // Return the full URI (`block:UUID`) — `BlockOperations` default
        // impls feed this back into `DataSource::get_by_id`, and the SQL
        // `block.id` column stores the prefixed form (per
        // `EntityUri`'s `Value::String` round-trip in
        // `crates/holon-api/src/entity_uri.rs`). Returning the bare path
        // (via `as_block_id().id()`) silently misses every parent →
        // "Parent not found" for non-root outdent / move_block.
        // Non-block parents (doc URIs, sentinel) → `None`, which the
        // trait reads as "no parent block" and errors with "Cannot
        // outdent root block" — that's the right behavior for headings
        // directly under a document.
        self.parent_id.is_block().then_some(&self.parent_id)
    }

    fn stored_parent(&self) -> EntityUri {
        self.parent_id.clone()
    }

    fn content(&self) -> &str {
        &self.content
    }

    fn marks(&self) -> Option<&[holon_api::MarkSpan]> {
        self.marks.as_deref()
    }

    fn tags(&self) -> Tags {
        self.tags.clone()
    }

    fn collapsed(&self) -> bool {
        self.collapsed
    }
}

impl TaskEntity for holon_api::block::Block {
    fn completed(&self) -> bool {
        if let Some(state) = self.get_property_str("task_state") {
            return holon_api::TaskState::from_keyword(&state).is_done();
        }
        false
    }

    fn priority(&self) -> Option<i64> {
        let props = self.properties_map();
        // The canonical stored key is lowercase `priority` — the one the org
        // parser writes and `OrgBlockExt::set_priority` maintains. Reading an
        // uppercase spelling here answered `None` for every org-written block.
        let priority_val = props.get("priority")?;
        match holon_api::Priority::try_from(priority_val.clone()) {
            Ok(p) => Some(p.rank() as i64),
            Err(e) => {
                tracing::warn!(
                    value = ?priority_val,
                    error = %e,
                    "stored priority property is not an org priority — reporting no priority"
                );
                None
            }
        }
    }

    fn due_date(&self) -> Option<DateTime<Utc>> {
        if let Some(deadline_str) = self.get_property_str("DEADLINE") {
            let ts = holon_api::types::Timestamp::parse(&deadline_str).unwrap_or_else(|e| {
                panic!("stored DEADLINE property {deadline_str:?} is not a valid timestamp: {e}")
            });
            Some(ts.date().and_hms_opt(0, 0, 0).unwrap().and_utc())
        } else {
            None
        }
    }
}

impl OperationRegistry for holon_api::block::Block {
    fn all_operations() -> Vec<OperationDescriptor> {
        vec![]
    }

    fn entity_name() -> &'static str {
        "block"
    }

    fn short_name() -> Option<&'static str> {
        Some("block")
    }
}

/// Observer for operation execution events
///
/// Observers are notified after an operation is successfully executed.
/// This enables cross-cutting concerns like:
/// - Operation logging for undo/redo
/// - Audit trails
/// - Analytics
/// - Sync queue management
///
/// Unlike OperationProvider (which executes operations), observers only
/// observe the results. They cannot modify or veto operations.
///
/// # Entity Filter
/// Observers specify which entities they're interested in via
/// `entity_filter()`:
/// - Return `"*"` to observe all operations (e.g., operation log, audit)
/// - Return a specific entity name to observe only that entity
#[async_trait]
/// flutter_rust_bridge:ignore
pub trait OperationObserver: Send + Sync {
    /// Entity filter for this observer
    ///
    /// Returns `"*"` to observe all entities, or a specific entity name.
    fn entity_filter(&self) -> &str;

    /// Called after an operation is successfully executed
    ///
    /// # Arguments
    /// * `operation` - The operation that was executed
    /// * `undo_action` - The undo action returned by the operation (may be
    ///   Irreversible)
    ///
    /// # Note
    /// This is called only for successful operations. Failed operations are not
    /// observed. Observers should not perform operations that could fail
    /// and block the main flow.
    async fn on_operation_executed(&self, operation: &Operation, undo_action: &UndoAction);
}

/// Trait for persisting and loading sync tokens
///
/// SyncableProviders use this trait to persist their sync tokens across app
/// restarts. Implementations typically store tokens in a database or file
/// system. Trait for storing sync tokens for external providers.
///
/// This trait is used internally for dependency injection and should not be
/// exposed to FFI. flutter_rust_bridge:ignore
#[async_trait]
pub trait SyncTokenStore: Send + Sync {
    /// Load sync token for a provider
    ///
    /// Returns None if no token exists (first sync).
    async fn load_token(&self, provider_name: &str) -> Result<Option<StreamPosition>>;

    /// Save sync token for a provider
    async fn save_token(&self, provider_name: &str, position: StreamPosition) -> Result<()>;

    /// Clear all sync tokens
    ///
    /// Used for full sync operations where all providers need to start from the
    /// beginning.
    async fn clear_all_tokens(&self) -> Result<()>;
}

/// Type-independent sync trait for providers
///
/// Providers that can sync from external systems implement this trait.
/// Sync operations are generated dynamically when providers are registered,
/// using the format "{provider_name}.sync" (e.g., "todoist.sync", "jira.sync").
///
/// SyncableProviders should:
/// - Load current token using SyncTokenStore before syncing
/// - Perform sync operation
/// - Save new token using SyncTokenStore after syncing
/// - Return the new token
#[async_trait]
pub trait SyncableProvider: Send + Sync {
    /// Get the provider name (e.g., "todoist", "jira")
    ///
    /// This name is used to generate sync operations and identify the provider.
    fn provider_name(&self) -> &str;

    /// Sync data from the external system
    ///
    /// This method should:
    /// - Load current token using SyncTokenStore
    /// - Fetch updates from the external system using the stream position
    /// - Emit changes via streams (if applicable)
    /// - Save new token using SyncTokenStore
    /// - Return the new stream position
    ///
    /// # Arguments
    /// * `position` - Current stream position (StreamPosition::Beginning for
    ///   full sync, StreamPosition::Version(token) for incremental sync)
    ///
    /// # Returns
    /// The new stream position (typically StreamPosition::Version with new
    /// token, or StreamPosition::Beginning if no token)
    async fn sync(&self, position: StreamPosition) -> Result<StreamPosition>;

    /// Sync pending changes after operation execution.
    ///
    /// Default implementation performs a full sync.
    /// Override for targeted sync (e.g., OrgMode syncs only affected files).
    ///
    /// # Arguments
    /// * `changes` - Field-level changes from the operation
    async fn sync_changes(&self, _: &[FieldDelta]) -> Result<()> {
        self.sync(StreamPosition::Beginning).await?;
        Ok(())
    }
}

/// Trait for external sync providers that emit typed change streams
///
/// This trait allows QueryableCache to register and consume change streams
/// from external systems (Todoist, etc.) in a type-safe way.
/// ExternalServiceDiscovery
pub trait StreamProvider<T>: MaybeSendSync
where
    T: MaybeSendSync + 'static,
{
    /// Get a receiver for changes of type T
    ///
    /// Returns a broadcast receiver that emits batches of changes.
    /// Multiple QueryableCache instances can subscribe to the same stream.
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Vec<Change<T>>>;
}

/// Generate a sync operation descriptor for a provider
///
/// This is used by OperationDispatcher when registering SyncableProviders
/// to create operation descriptors with the correct entity_name format.
pub fn generate_sync_operation(provider_name: &str) -> OperationDescriptor {
    OperationDescriptor {
        entity_name: format!("{}.sync", provider_name).into(),
        entity_short_name: "all".to_string(), // Sync operations affect all entities
        id_column: String::new(),             // Sync operations don't need an ID column
        name: "sync".to_string(),
        display_name: format!("Sync {}", provider_name),
        description: format!("Sync data from {} provider", provider_name),
        required_params: vec![],
        optional_params: vec![],
        affected_fields: vec![], // Sync operations don't affect specific fields
        target_scope: holon_api::TargetScope::Block,
        boundary_behavior: holon_api::BoundaryBehavior::Unclassified,
        menu_exposure: holon_api::MenuExposure::NotListed {
            surface: holon_api::NonMenuSurface::External,
        },
        trigger: None,
        bound_params: std::collections::HashMap::new(),
        marking_delta: holon_api::marking::MarkingDelta::Undeclared,
        guard: holon_api::pattern::OpGuard::None,
        arcs: holon_api::arcs::TransitionArcs::Undeclared,
    }
}

/// Does this entity name carry the `<provider>.sync` shape
/// [`generate_sync_operation`] mints?
///
/// NAME SHAPE ONLY — it does not prove the descriptor is a fan-out marker.
/// [`classify_for_net`] is what decides that, and it is the only place allowed
/// to conclude "excluded". This exists for the one consumer that has a name and
/// no descriptor: the ADR 0032 totality invariant reads `(entity, op)` pairs
/// off dispatch spans, and leans on `classify_for_net` having already refused
/// any dotted descriptor that was not a genuine marker.
pub fn has_sync_fan_out_name(entity_name: &str) -> bool {
    entity_name.ends_with(".sync")
}

/// What the ADR 0032 derived net does with one operation descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetAdmission {
    /// Lower it to a transition.
    Transition,
    /// Exclude it: it names a provider set rather than a relation, so it has no
    /// place to lower an arc onto. `*::sync` / `*::full_sync` and the
    /// `<provider>.sync` descriptors the wildcard re-dispatches onto.
    FanOutMarker,
}

/// Decide whether `descriptor` becomes a transition or is a fan-out marker
/// outside the net's domain — and REFUSE anything that is neither.
///
/// A marker is recognized structurally: it lowers to zero places, meaning an
/// empty `id_column` (no subject to bind) and no `affected_fields` (nothing
/// written). The `<provider>.sync` name shape alone is not enough, because the
/// exclusion is only sound while the thing excluded writes nothing — what a
/// sync actually persists lands through the provider's own entity descriptors,
/// which the net does describe.
///
/// BOTH fan-out name shapes — `*` and `<provider>.sync` — face the same
/// structural demand. Neither spelling buys the exclusion on its own: the
/// dispatcher's wildcard arm already anticipates a subject-taking `*` op as
/// needing its own gate, and a wildcard that wrote places would be dropped from
/// the catalog AND name-skipped by the totality invariant, invisible to both.
///
/// Two refusals, both loud, because both mean the exclusion's premise has
/// broken and a silent skip would put a real writer outside every net analysis:
/// a fan-out-named descriptor that HAS places, and any other dotted entity name
/// (the `.` is what the transition-key grammar cannot encode, so a dotted name
/// that is not a marker has no key to be lowered under either).
pub fn classify_for_net(descriptor: &OperationDescriptor) -> Result<NetAdmission> {
    let entity = descriptor.entity_name.as_str();
    let places_free = descriptor.id_column.is_empty() && descriptor.affected_fields.is_empty();

    if entity == "*" || has_sync_fan_out_name(entity) {
        if !places_free {
            return Err(format!(
                "operation '{}' on entity '{entity}' carries a fan-out entity name but writes \
                 places (id_column={:?}, affected_fields={:?}). The net excludes fan-out markers \
                 ONLY because they lower to zero places; one that writes must be described as a \
                 transition, and neither `*` nor a dotted name can be encoded as a transition \
                 key. Give it a concrete, dotless entity name.",
                descriptor.name, descriptor.id_column, descriptor.affected_fields,
            )
            .into());
        }
        return Ok(NetAdmission::FanOutMarker);
    }
    if entity.contains('.') {
        return Err(format!(
            "operation '{}' on entity '{entity}' has a dotted entity name that is not a \
             `<provider>.sync` fan-out marker. `.` separates entity from op in a transition key, \
             so this names no key the net could lower it under, and excluding it would hide a \
             dispatchable operation from every net analysis. Give it a dotless entity name.",
            descriptor.name,
        )
        .into());
    }
    Ok(NetAdmission::Transition)
}

/// Hook called after an FDW cache table is primed with data.
/// Implementations can subscribe to resource notifications, update state, etc.
/// Trait-shaped and storage-agnostic (string table/query identifiers); the
/// Turso matview manager consumes it, providers (e.g. holon-mcp-client)
/// implement it without naming the backend.
#[async_trait]
pub trait MatviewHook: Send + Sync {
    /// Called after a successful FDW prime query. `cache_table` is the primed
    /// table (e.g. `"cc_message"`), `fdw_sql` is the executed query
    /// including WHERE clause.
    async fn on_fdw_primed(&self, cache_table: &str, fdw_sql: &str);
}

#[cfg(test)]
mod trait_unit_tests {
    use holon_api::block::Block;

    use super::*;

    #[test]
    fn event_origin_round_trips_through_str() {
        for origin in [
            EventOrigin::Loro,
            EventOrigin::Org,
            EventOrigin::Ui,
            EventOrigin::Other("sql".to_string()),
        ] {
            assert_eq!(EventOrigin::parse_str(origin.as_str()), origin);
        }
        assert_eq!(EventOrigin::Loro.as_str(), "loro");
        assert_eq!(EventOrigin::Org.as_str(), "org");
        assert_eq!(EventOrigin::Ui.as_str(), "ui");
    }

    #[test]
    fn undo_action_semantics() {
        let op = Operation::new("test", "op", "op", std::collections::HashMap::new());
        let undo = UndoAction::from(op);
        assert!(undo.is_reversible());
        let inner = undo.into_option().expect("Undo(op) must yield Some(op)");
        assert_eq!(inner.op_name, "op");

        assert!(!UndoAction::DeclaredIrreversible("x").is_reversible());
        assert!(
            UndoAction::DeclaredIrreversible("x")
                .into_option()
                .is_none()
        );
        assert!(UndoAction::Undeclared.is_undeclared());
    }

    #[test]
    fn unknown_operation_error_detection_and_display() {
        let err = UnknownOperationError::new("BlockOperations", "frobnicate");
        assert!(UnknownOperationError::is_unknown(&err));
        let msg = err.to_string();
        assert!(
            msg.contains("frobnicate"),
            "display must name the operation: {msg}"
        );
        assert!(
            msg.contains("BlockOperations"),
            "display must name the trait: {msg}"
        );

        let other = std::io::Error::other("boom");
        assert!(!UnknownOperationError::is_unknown(&other));
    }

    fn test_block() -> Block {
        Block::new_text(
            EntityUri::block("11111111-1111-1111-1111-111111111111"),
            EntityUri::block("22222222-2222-2222-2222-222222222222"),
            "hello world",
        )
    }

    #[test]
    fn block_entity_view_maps_id_parent_content_tags() {
        let mut block = test_block();
        block.tags.insert("foo");

        assert_eq!(BlockEntity::id(&block), &block.id);
        assert_eq!(
            BlockEntity::parent_id(&block),
            Some(&EntityUri::block("22222222-2222-2222-2222-222222222222")),
            "block-scheme parent must surface as the full URI"
        );
        assert_eq!(BlockEntity::content(&block), "hello world");
        assert!(BlockEntity::tags(&block).contains("foo"));
        assert!(!block.is_page());

        let mut page = test_block();
        page.set_page(true);
        assert!(
            BlockEntity::is_page(&page),
            "default is_page must derive from the Page tag"
        );

        // Non-block parents (doc URIs) must read as "no parent block".
        let mut doc_child = test_block();
        // ALLOW(entity_uri_from_raw): constructing a doc-scheme parent fixture.
        doc_child.parent_id = EntityUri::from_raw("doc:some-file");
        assert_eq!(BlockEntity::parent_id(&doc_child), None);
    }

    /// The org parser stores the rank under the canonical lowercase key. This
    /// view read an uppercase spelling, so it answered `None` for every block
    /// that came from a file — one key, one place.
    #[test]
    fn task_priority_reads_the_canonical_lowercase_key() {
        let mut from_org = test_block();
        from_org.set_property("priority", 1i64);
        assert_eq!(
            TaskEntity::priority(&from_org),
            Some(1),
            "the key the org parser writes must be the key this view reads"
        );

        let mut uppercase = test_block();
        uppercase.set_property("PRIORITY", 1i64);
        assert_eq!(
            TaskEntity::priority(&uppercase),
            None,
            "an uppercase spelling is not a second storage key"
        );
    }

    #[test]
    fn task_entity_view_maps_state_priority_due_date() {
        let mut done = test_block();
        done.set_property("task_state", "DONE");
        assert!(TaskEntity::completed(&done));

        let mut todo = test_block();
        todo.set_property("task_state", "TODO");
        assert!(!TaskEntity::completed(&todo));
        assert!(!TaskEntity::completed(&test_block()));

        let mut prioritized = test_block();
        prioritized.set_property("priority", 2i64);
        assert_eq!(TaskEntity::priority(&prioritized), Some(2));
        assert_eq!(TaskEntity::priority(&test_block()), None);

        let mut due = test_block();
        due.set_property("DEADLINE", "<2026-07-04 Sat>");
        let date = TaskEntity::due_date(&due).expect("DEADLINE must yield a due date");
        assert_eq!(date.date_naive().to_string(), "2026-07-04");
        assert!(TaskEntity::due_date(&test_block()).is_none());
    }

    #[test]
    fn block_operation_registry_metadata() {
        assert_eq!(<Block as OperationRegistry>::entity_name(), "block");
        assert_eq!(<Block as OperationRegistry>::short_name(), Some("block"));
        assert!(<Block as OperationRegistry>::all_operations().is_empty());
    }

    // ---- subtree_ranked_deepest_first ---------------------------------------
    //
    // The rank is `delete_subtree`'s whole ordering authority now that no depth
    // column exists. Each Err arm below is a CORRUPT-HIERARCHY shape that would
    // otherwise yield an arbitrary order and let a non-leaf delete through the
    // fail-closed cascade guard.

    /// `uuid`-shaped ids so `EntityUri::block` accepts them.
    fn uri(n: u8) -> EntityUri {
        EntityUri::block(&format!("{n:08}-1111-1111-1111-111111111111"))
    }

    fn child(id: u8, parent: &EntityUri) -> Block {
        Block::new_text(uri(id), parent.clone(), "x")
    }

    #[test]
    fn subtree_rank_is_the_hop_count_to_the_walk_root() {
        let root = uri(0);
        let a = child(1, &root);
        let b = child(2, a.id());
        let c = child(3, b.id());
        let descendants = vec![a, b, c];

        let ranked = subtree_ranked_deepest_first(&root, &descendants)
            .expect("a well-formed subtree ranks without error");
        let by_rank: Vec<(usize, String)> = ranked
            .iter()
            .map(|(r, d)| (*r, d.id().as_str().to_string()))
            .collect();
        assert_eq!(
            by_rank,
            vec![
                (0, uri(1).as_str().to_string()),
                (1, uri(2).as_str().to_string()),
                (2, uri(3).as_str().to_string()),
            ],
            "rank counts hops to the root: direct child 0, grandchild 1, ..."
        );
    }

    #[test]
    fn subtree_rank_refuses_a_descendant_whose_parent_left_the_set() {
        let root = uri(0);
        // `b`'s parent `a` is NOT in the descendant set — the chain escapes it.
        let a = child(1, &root);
        let b = child(2, a.id());
        let descendants = vec![b];

        let err = subtree_ranked_deepest_first(&root, &descendants)
            .expect_err("a chain leaving the subtree must not rank silently");
        let msg = err.to_string();
        assert!(
            msg.contains("outside the returned subtree") && msg.contains(uri(1).as_str()),
            "error must name the escaping parent, got: {msg}"
        );
    }

    #[test]
    fn subtree_rank_refuses_a_descendant_with_no_block_parent() {
        let root = uri(0);
        let mut orphan = child(1, &root);
        // ALLOW(entity_uri_from_raw): doc-scheme parent fixture — reads as "no
        // block parent" through `BlockEntity::parent_id`.
        orphan.parent_id = EntityUri::from_raw("doc:some-file");
        let descendants = vec![orphan];

        let err = subtree_ranked_deepest_first(&root, &descendants)
            .expect_err("a descendant with no block parent must be refused");
        assert!(
            err.to_string().contains("has no block parent"),
            "got: {err}"
        );
    }

    #[test]
    fn subtree_rank_refuses_a_cycle_among_the_descendants() {
        let root = uri(0);
        let a = child(1, &uri(2));
        let b = child(2, &uri(1));
        let descendants = vec![a, b];

        let err = subtree_ranked_deepest_first(&root, &descendants)
            .expect_err("a cycle never reaches the root and must be refused");
        assert!(
            err.to_string().contains("cycles inside the subtree"),
            "got: {err}"
        );
    }

    /// A descriptor with the given entity name, op name, and places.
    fn descriptor(
        entity: &str,
        op: &str,
        id_column: &str,
        affected: &[&str],
    ) -> OperationDescriptor {
        let mut d = generate_sync_operation("placeholder");
        d.entity_name = entity.into();
        d.name = op.to_string();
        d.id_column = id_column.to_string();
        d.affected_fields = affected.iter().map(|f| f.to_string()).collect();
        d
    }

    /// The shape the exclusion is actually for: minted by
    /// `generate_sync_operation`, zero places.
    #[test]
    fn a_placeless_sync_marker_is_out_of_the_nets_domain() {
        let marker = generate_sync_operation("orgmode");
        assert_eq!(
            classify_for_net(&marker).expect("a genuine marker is admitted, not refused"),
            NetAdmission::FanOutMarker,
        );
        assert_eq!(
            classify_for_net(&descriptor("*", "full_sync", "", &[]))
                .expect("the wildcard is a marker too"),
            NetAdmission::FanOutMarker,
        );
    }

    /// An ordinary relation stays a transition — the refusals below must not
    /// pass by refusing everything.
    #[test]
    fn an_ordinary_relation_is_a_transition() {
        assert_eq!(
            classify_for_net(&descriptor("block", "set_field", "id", &["content"]))
                .expect("a relation is admitted"),
            NetAdmission::Transition,
        );
    }

    /// The guard's teeth, part 1: the name shape alone must not buy the
    /// exclusion. A `<provider>.sync` descriptor that WRITES is refused,
    /// because excluding a writer would put it outside every net analysis.
    #[test]
    fn a_sync_marker_that_writes_places_is_refused() {
        for writing in [
            descriptor("orgmode.sync", "sync", "id", &[]),
            descriptor("orgmode.sync", "sync", "", &["content"]),
        ] {
            let err = classify_for_net(&writing)
                .expect_err("a fan-out name over real places must be refused, not excluded");
            assert!(
                err.to_string().contains("writes places"),
                "the refusal must say the premise broke; got: {err}"
            );
        }
    }

    /// The guard's teeth, part 1b — the SAME demand on the other fan-out
    /// spelling. `*` is the shape that would hide best: the catalog would drop
    /// it and the totality invariant would name-skip it, so a wildcard writer
    /// would be invisible to both halves of the net's own defences.
    #[test]
    fn a_wildcard_that_writes_places_is_refused() {
        for writing in [
            descriptor("*", "sync", "id", &[]),
            descriptor("*", "full_sync", "", &["content"]),
        ] {
            let err = classify_for_net(&writing)
                .expect_err("a wildcard over real places must be refused, not excluded");
            assert!(
                err.to_string().contains("writes places"),
                "the refusal must say the premise broke; got: {err}"
            );
        }
    }

    /// The guard's teeth, part 2: a dotted entity that is not a sync marker is
    /// refused even when it is placeless. `.` is unencodable in a transition
    /// key, so there is no key to lower it under and no honest way to keep it.
    #[test]
    fn a_dotted_entity_that_is_not_a_sync_marker_is_refused() {
        let err = classify_for_net(&descriptor("orgmode.import", "run", "", &[]))
            .expect_err("a dotted non-marker entity must be refused");
        assert!(
            err.to_string().contains("dotted entity name"),
            "the refusal must name the dot as the reason; got: {err}"
        );
    }
}

#[cfg(test)]
mod owning_page_walk_tests {
    use std::collections::HashMap;

    use holon_api::block::Block;

    use super::*;

    /// `(id, parent, is_page)` rows; `children` is never asked by the walk.
    struct Rows(HashMap<EntityUri, (EntityUri, bool)>);

    impl Rows {
        fn new(rows: &[(&str, &str, bool)]) -> Self {
            let uri = |s: &str| EntityUri::parse(s).expect("test uri");
            Self(
                rows.iter()
                    .map(|(id, parent, page)| (uri(id), (uri(parent), *page)))
                    .collect(),
            )
        }
    }

    #[async_trait]
    impl WriteAuthorityReads for Rows {
        async fn block_exists(&self, id: &EntityUri) -> Result<bool> {
            Ok(self.0.contains_key(id))
        }
        async fn block_is_page(&self, id: &EntityUri) -> Result<bool> {
            Ok(self.0.get(id).is_some_and(|(_, page)| *page))
        }
        async fn block(&self, id: &EntityUri) -> Result<Option<holon_api::Block>> {
            Ok(self.0.get(id).map(|(parent, page)| {
                let mut block = Block::new_text(id.clone(), parent.clone(), "");
                block.set_page(*page);
                block
            }))
        }
        async fn subtree(&self, _: &EntityUri) -> Result<Option<Vec<holon_api::Block>>> {
            unreachable!("the owning-page walk reads no subtree")
        }
        async fn children(&self, _: &EntityUri) -> Result<Vec<EntityUri>> {
            unreachable!("the owning-page walk reads no children")
        }
    }

    fn uri(s: &str) -> EntityUri {
        EntityUri::parse(s).expect("test uri")
    }

    async fn walk(rows: &Rows, id: &str) -> String {
        match rows.owning_page(&uri(id)).await.expect("walk") {
            OwningPage::Page(page) => format!("Page({})", page.id),
            other => format!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn the_walk_names_each_answer() {
        let root = EntityUri::no_parent().to_string();
        let rows = Rows::new(&[
            ("block:p", &root, true),
            ("block:a", "block:p", false),
            ("block:b", "block:a", false),
            ("block:loose", &root, false),
            ("block:c1", "block:c2", false),
            ("block:c2", "block:c1", false),
            ("block:orphan", "block:gone", false),
        ]);
        assert_eq!(walk(&rows, "block:b").await, "Page(block:p)");
        assert_eq!(walk(&rows, "block:p").await, "Page(block:p)");
        assert_eq!(walk(&rows, "block:loose").await, "NoOwner");
        assert_eq!(walk(&rows, "block:nothing").await, "Absent");
        assert_eq!(
            walk(&rows, "block:c1").await,
            format!(
                "{:?}",
                OwningPage::Broken(ChainBreak::ParentCycle(uri("block:c1")))
            )
        );
        assert_eq!(
            walk(&rows, "block:orphan").await,
            format!(
                "{:?}",
                OwningPage::Broken(ChainBreak::MissingParent(uri("block:gone")))
            )
        );
    }

    #[tokio::test]
    async fn a_chain_longer_than_the_bound_is_broken() {
        let root = EntityUri::no_parent().to_string();
        let ids: Vec<String> = (0..=MAX_OWNING_PAGE_WALK)
            .map(|i| format!("block:n{i}"))
            .collect();
        let mut rows = vec![(ids[0].as_str(), root.as_str(), false)];
        for pair in ids.windows(2) {
            rows.push((pair[1].as_str(), pair[0].as_str(), false));
        }
        let rows = Rows::new(&rows);
        assert_eq!(
            walk(&rows, ids.last().expect("chain")).await,
            format!("{:?}", OwningPage::Broken(ChainBreak::TooDeep))
        );
    }
}

#[cfg(test)]
mod cell_leg_refusal_tests {
    use std::any::Any;
    use std::any::TypeId;
    use std::sync::Arc;

    use super::*;
    use crate::cell_registry::BlockNotInWriteAuthority;
    use crate::cell_registry::EntityCellRegistry;
    use crate::cell_registry::ProjectionRead;
    use crate::cell_registry::TreeDelete;

    /// A registry whose every removal leg refuses the block.
    struct Refusing;

    fn refusal() -> anyhow::Error {
        BlockNotInWriteAuthority::new(EntityUri::block("held-by-nobody"), ProjectionRead::NotRead)
            .into()
    }

    #[async_trait]
    impl EntityCellRegistry for Refusing {
        fn live_field_any(
            &self,
            _: &EntityUri,
            _: &str,
            _: TypeId,
        ) -> anyhow::Result<Arc<dyn Any + Send + Sync>> {
            unreachable!("the delete legs read no cell")
        }
        fn on_entity_deleted(&self, _: &EntityUri) {}
        async fn delete_entity(&self, _: &EntityUri) -> anyhow::Result<bool> {
            Err(refusal())
        }
        async fn is_share_root(&self, _: &EntityUri) -> anyhow::Result<bool> {
            Err(refusal())
        }
        async fn delete_exiting_shares(&self, _: &EntityUri) -> anyhow::Result<TreeDelete> {
            Err(refusal())
        }
    }

    fn assert_typed(what: &str, err: Box<dyn std::error::Error + Send + Sync>) {
        assert_eq!(
            err.downcast_ref::<BlockNotInWriteAuthority>(),
            Some(&BlockNotInWriteAuthority::new(
                EntityUri::block("held-by-nobody"),
                ProjectionRead::NotRead,
            )),
            "{what}: the refusal must stay downcastable, got: {err}"
        );
    }

    #[tokio::test]
    async fn the_removal_legs_keep_the_refusal_downcastable() {
        let id = EntityUri::block("held-by-nobody");
        let reg: &dyn EntityCellRegistry = &Refusing;
        assert_typed(
            "delete_block_via_cells",
            delete_block_via_cells(Some(reg), &id)
                .await
                .expect_err("refused"),
        );
        assert_typed(
            "refuse_share_exit",
            refuse_share_exit(
                Some(reg),
                &id,
                crate::cell_registry::RemovingAction::DeleteKeepingChildren,
            )
            .await
            .expect_err("refused"),
        );
        assert_typed(
            "delete_exiting_shares_via_cells",
            delete_exiting_shares_via_cells(Some(reg), &id)
                .await
                .expect_err("refused"),
        );
    }
}
