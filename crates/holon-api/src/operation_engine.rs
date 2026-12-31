//! The operation-execution capability trait (ADR 0004 — "Turso is one of
//! four").
//!
//! `OperationEngine` is the seam the frontend's mutation/operation path depends
//! on instead of a concrete backend. It covers dispatching operations,
//! discovering which operations an entity supports, and undo/redo. Operations
//! are *not* fundamentally Turso-bound — implementations live in
//! `holon::api::operation_engine` (`BackendEngine` and the dispatcher-backed
//! `DispatchingOperationEngine`); the frontend holds it as
//! `Option<Arc<dyn OperationEngine>>` so a session without the capability
//! reports its absence as a typed fact rather than panicking behind `engine()`.

use anyhow::Result;
use async_trait::async_trait;
use futures::future::BoxFuture;
use serde::Deserialize;
use serde::Serialize;

use crate::EntityName;
use crate::EntityUri;
use crate::OperationDescriptor;
use crate::StorageEntity;
use crate::Value;
use crate::admission::OpRequest;
use crate::admission::Ticket;

/// Provenance of an operation as it enters the engine — the "who caused this"
/// axis of ADR 0024's `fired-by: <transition-id>` slot.
///
/// This is the undo-provenance dimension, distinct from `EventOrigin`
/// (CDC/event routing). It decides whether an operation is user-authored
/// (and therefore belongs on the user undo stack) or system-authored
/// (rule firings, sync merges, ingest) which must NOT enter the user stack.
///
/// There is deliberately no `Default`: every dispatch site names its origin so
/// the "who caused this" question is answered by the compiler, not guessed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpOrigin {
    /// A direct human gesture in a frontend (UI edit, web-worker session). The
    /// only origin that pushes undo entries.
    User,
    /// Fired by a rule/transition. `transition_id` is ADR 0024's `fired-by`
    /// provenance slot. Never enters the user undo stack.
    Rule { transition_id: String },
    /// Executed on behalf of an AI agent driving the system over the embedded
    /// MCP server. `session_id`/`tool_call_id` are the supervision-view /
    /// revert-whole-call slots (ADR 0024 P8, VisionGapAnalysis C2a). Agent
    /// actions are reverted through the supervision surface, so they do NOT
    /// enter the human undo stack.
    Agent {
        session_id: String,
        tool_call_id: String,
    },
    /// Applied by a CRDT sync merge from a peer replica.
    Sync,
    /// Applied by org-file / external ingest at the boundary.
    Ingest,
}

impl OpOrigin {
    /// Whether an operation with this origin should push a user undo entry.
    pub fn is_user(&self) -> bool {
        matches!(self, OpOrigin::User)
    }

    /// Short tag for logs / persistence / the provenance stamp discriminator.
    pub fn tag(&self) -> &str {
        match self {
            OpOrigin::User => "user",
            OpOrigin::Rule { .. } => "rule",
            OpOrigin::Agent { .. } => "agent",
            OpOrigin::Sync => "sync",
            OpOrigin::Ingest => "ingest",
        }
    }
}

/// Whether an operation's effect is PROVEN to have taken hold.
///
/// Local operations are proven by construction: they committed, or they
/// returned `Err`. An external connector write is proven only when the remote
/// vouches for it — a provider that acks an effect it could not confirm
/// (`{"outcome":"unconfirmed"}`) has told us the truth, and reporting that as
/// delivery would turn its honesty into a fabricated record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
    Proven,
    /// Dispatched, delivery not proven. `detail` is the provider's own wording
    /// and is surfaced verbatim; never auto-retried.
    Unproven {
        detail: String,
    },
}

/// What an engine dispatch reports: the operation's response payload and
/// whether its effect is proven to have landed. The two travel together so a
/// caller cannot read the response and silently assume delivery.
#[derive(Debug, Clone)]
pub struct OpOutcome {
    pub response: Option<Value>,
    pub delivery: Delivery,
}

impl OpOutcome {
    /// An outcome from a path whose effect is proven by construction.
    pub fn proven(response: Option<Value>) -> Self {
        Self {
            response,
            delivery: Delivery::Proven,
        }
    }
}

/// The context of an error that came after a writer had started: the write may
/// be in the store, whole or in part. An error of a typed write without it
/// wrote nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MayBeWritten;

impl std::fmt::Display for MayBeWritten {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the write may be in the store in part")
    }
}

/// One commit of the editor's source channel: the block's whole vault source
/// line as the user typed it. It has no operation name, so no caller that
/// dispatches operations by name (MCP, a rule, a remote peer) can produce one.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceKeystroke {
    pub id: String,
    pub source: String,
    /// The source line the editor held before the key.
    pub before: String,
    /// The editor's ordering token, forwarded to the content write so the
    /// editor recognises its own echo.
    pub write_seq: Option<i64>,
}

/// Execute, discover, and undo/redo operations.
#[async_trait]
pub trait OperationEngine: Send + Sync {
    /// Take the operation's place in the write order now. Its writes land
    /// after those of every operation admitted earlier on an overlapping
    /// footprint, however late [`Self::run`]'s future is first polled.
    fn admit(&self, request: OpRequest) -> Result<Ticket>;

    /// Execute an operation this engine admitted. The future owns all it
    /// needs, so a fire-and-forget caller can spawn it.
    fn run(&self, ticket: Ticket) -> BoxFuture<'static, Result<OpOutcome>>;

    /// [`Self::admit`] at the call, then [`Self::run`].
    ///
    /// `origin` states who caused the operation (ADR 0024 `fired-by`
    /// provenance). Only [`OpOrigin::User`] operations push undo entries.
    fn execute_operation(
        &self,
        entity_name: &EntityName,
        op_name: &str,
        params: StorageEntity,
        origin: OpOrigin,
    ) -> BoxFuture<'static, Result<OpOutcome>> {
        let request = OpRequest {
            entity_name: entity_name.clone(),
            op_name: op_name.to_string(),
            params,
            origin,
        };
        match self.admit(request) {
            Ok(ticket) => self.run(ticket),
            Err(e) => Box::pin(std::future::ready(Err(e))),
        }
    }

    /// Commit the editor's typed source line as the user's gesture. Unlike a
    /// `set_field("source_text")`, which is judged like any other write, a
    /// keystroke lands even when it leaves a tagged shape broken (Model.md
    /// invariant 17): refusing a keystroke mid-word is hostile. Nothing
    /// discloses the broken shape yet. Admitted at the call, like
    /// [`Self::execute_operation`].
    fn commit_keystroke(&self, keystroke: SourceKeystroke)
    -> BoxFuture<'static, Result<OpOutcome>>;

    /// The operations registered for `entity_name`.
    async fn available_operations(&self, entity_name: &str) -> Vec<OperationDescriptor>;

    /// Whether `op_name` is registered for `entity_name`.
    async fn has_operation(&self, entity_name: &str, op_name: &str) -> bool;

    /// Whether the store that accepts block writes holds `id` now, however far
    /// the projections lag behind it.
    async fn block_exists(&self, id: &EntityUri) -> Result<bool>;

    /// Undo the last operation. See [`UndoOutcome`] — a stale entry is dropped
    /// loudly rather than silently skipped.
    async fn undo(&self) -> Result<UndoOutcome>;

    /// Redo the last undone operation. See [`UndoOutcome`].
    async fn redo(&self) -> Result<UndoOutcome>;

    /// Whether an undo is available.
    async fn can_undo(&self) -> bool;

    /// Whether a redo is available.
    async fn can_redo(&self) -> bool;
}

/// Result of an undo/redo request.
///
/// A stale entry (the state the inverse was computed against has since changed)
/// is DROPPED with `StaleDropped` — never silently skipped to the next entry —
/// so the frontend can surface it (banner) and the user knows the history point
/// was abandoned rather than applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UndoOutcome {
    /// An entry was successfully undone/redone.
    Applied,
    /// Nothing to undo/redo (the stack was empty).
    Empty,
    /// The top entry's precondition no longer matches current state, or its
    /// replay failed; the entry was dropped. `reason` is user-surfaceable and,
    /// after a failure part-way, names what was replayed and what was not.
    StaleDropped { reason: String },
    /// The entry was consumed but its inverse (or forward, on redo) replay
    /// produced NO observable state change — every reported field delta was
    /// vacuous (`old_value == new_value`). Distinguished from [`Self::Applied`]
    /// so the caller never claims "undone" for a press that changed nothing
    /// (fail-loud contract, CLAUDE.md): the entry is dropped and the outcome is
    /// surfaced to the user (MCP result + UI toast) as a no-op, not success.
    /// This closes the BugFunnel 2026-07-13 gap where consecutive undo calls
    /// reported success while a poison identical-content entry sat on top and
    /// the targeted delete stayed unreachable.
    NoChange,
}

/// The disclosure text for [`UndoOutcome::StaleDropped`]: what the user LOST
/// first, the state divergence that caused it second. `label` is `"undo"` or
/// `"redo"`.
///
/// Lives here, beside the outcome, because every surface must say the same
/// thing — the GPUI toast, the dispatch journal a test or an agent reads, and
/// the MCP reply. A dropped entry is permanent, so a surface that says only
/// "skipped" or "failed" invites the user to press again for a step that can
/// never come back.
pub fn undo_step_dropped_detail(label: &str, reason: &str) -> String {
    let lost = match label {
        "undo" => "undone",
        "redo" => "redone",
        _ => panic!("a press is an undo or a redo, not {label:?}"),
    };
    format!("{label}: history step dropped — this edit can no longer be {lost} ({reason})")
}

impl UndoOutcome {
    /// Back-compat helper: did an entry actually apply?
    pub fn applied(&self) -> bool {
        matches!(self, UndoOutcome::Applied)
    }
}
