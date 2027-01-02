//! The operation-execution capability (ADR 0004 — "Turso is one of four").
//!
//! `OperationEngine` is the seam the frontend's mutation/operation path depends
//! on instead of the concrete Turso
//! [`BackendEngine`](crate::api::BackendEngine). It covers dispatching
//! operations, discovering which operations an entity supports, and undo/redo.
//! Operations are *not* fundamentally Turso-bound — they flow through the
//! [`OperationDispatcher`](crate::api::OperationDispatcher) and a per-session
//! undo stack — so a future no-Turso wiring can provide this capability over
//! the Loro consolidator. Today only `BackendEngine` implements
//! it; the frontend holds it as `Option<Arc<dyn OperationEngine>>` so a
//! no-Turso session reports the capability's absence as a typed fact rather
//! than panicking behind `engine()`.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use async_trait::async_trait;
use futures::future::BoxFuture;
use holon_api::ACCEPT_PROPOSAL_OP;
use holon_api::ENGINE_OWNED_PARAM_KEYS;
use holon_api::EntityName;
use holon_api::HistoryEvent;
use holon_api::HistoryStore;
use holon_api::OpOrigin;
use holon_api::OpOutcome;
use holon_api::Operation;
use holon_api::OperationDescriptor;
use holon_api::PROPOSAL_PROPERTY;
use holon_api::PROPOSALS_ROOT_ID;
use holon_api::PROPOSED_BY_PROPERTY;
use holon_api::PROVENANCE_PROPERTY;
use holon_api::ProposalRecord;
use holon_api::ProposalStatus;
use holon_api::ProvenanceStamp;
use holon_api::REJECT_PROPOSAL_OP;
use holon_api::UndoOutcome;
use holon_api::Value;
use holon_api::admission::AdmissionOverlay;
use holon_api::admission::Footprint;
use holon_api::admission::OpRequest;
use holon_api::admission::Ticket;
use holon_api::clock::Clock;
use holon_api::effect_id::FiringKey;
use holon_api::effect_id::deterministic_proposal_id;
use holon_api::entity_uri::EntityUri;
pub use holon_api::operation_engine::OperationEngine;
use holon_core::FieldDelta;
use holon_core::OperationProvider;
use holon_core::Precondition;
use holon_core::UndoAction;
use holon_core::UndoEntry;
use holon_core::UndoStack;
use holon_core::UndoStateReader;
use holon_core::UndoStore;
use holon_core::storage::types::StorageEntity;
use holon_core::type_write_rule::WriteSchema;
use holon_core::verify_precondition;
use holon_org_format::OrgDocumentExt;
use holon_org_format::ParsedCarrier;
use holon_profiles::trust::TrustDecision;
use holon_profiles::trust::TrustPolicy;
use tokio::sync::RwLock;

use crate::api::BackendEngine;
use crate::api::operation_dispatcher::AuthoredInput;
use crate::api::operation_dispatcher::OperationDispatcher;
use crate::api::operation_dispatcher::text_has_markup;
use crate::api::running_write::RunningWrite;

#[async_trait]
impl OperationEngine for BackendEngine {
    fn admit(&self, request: OpRequest) -> Result<Ticket> {
        BackendEngine::admit(self, request)
    }

    fn run(&self, ticket: Ticket) -> BoxFuture<'static, Result<OpOutcome>> {
        self.run_ticket(ticket)
    }

    fn commit_keystroke(
        &self,
        keystroke: holon_api::SourceKeystroke,
    ) -> BoxFuture<'static, Result<OpOutcome>> {
        BackendEngine::commit_keystroke(self, keystroke)
    }

    async fn available_operations(&self, entity_name: &str) -> Vec<OperationDescriptor> {
        BackendEngine::available_operations(self, entity_name).await
    }

    async fn has_operation(&self, entity_name: &str, op_name: &str) -> bool {
        BackendEngine::has_operation(self, entity_name, op_name).await
    }

    async fn block_exists(&self, id: &EntityUri) -> Result<bool> {
        BackendEngine::block_exists(self, id).await
    }

    async fn undo(&self) -> Result<UndoOutcome> {
        BackendEngine::undo(self).await
    }

    async fn redo(&self) -> Result<UndoOutcome> {
        BackendEngine::redo(self).await
    }

    async fn can_undo(&self) -> bool {
        BackendEngine::can_undo(self).await
    }

    async fn can_redo(&self) -> bool {
        BackendEngine::can_redo(self).await
    }
}

/// A backend-agnostic [`OperationEngine`] over a bare
/// [`OperationDispatcher`](crate::api::OperationDispatcher) plus a per-session
/// [`UndoStack`]. This is the operation capability for a no-Turso (Loro-only)
/// session: it carries the same dispatch + undo/redo logic as the Turso
/// [`BackendEngine`] but without any of Turso's query/CDC machinery, so a
/// session that registers Loro-native operation providers (e.g.
/// `LoroBlockOperations`) gets full mutation + undo support.
///
/// A handle on shared [`EngineState`], so a ticket's run future owns the
/// engine it runs on.
pub struct DispatchingOperationEngine {
    state: Arc<EngineState>,
}

impl std::ops::Deref for DispatchingOperationEngine {
    type Target = EngineState;

    fn deref(&self) -> &EngineState {
        &self.state
    }
}

pub struct EngineState {
    dispatcher: Arc<OperationDispatcher>,
    undo_stack: Arc<RwLock<UndoStack>>,
    /// Live-state reader for precondition (staleness) verification. `None` on a
    /// non-persistent (Loro-only) wiring — entries there carry empty
    /// preconditions, so nothing needs reading.
    reader: Option<Arc<dyn UndoStateReader>>,
    /// Snapshot persistence. `None` for an in-memory-only stack.
    store: Option<Arc<dyn UndoStore>>,
    seq: AtomicI64,
    /// Wall-clock authority for provenance stamps (ADR 0024 P8 / C2a). Never a
    /// raw `SystemTime::now`.
    clock: Arc<dyn Clock>,
    /// Optional op/effect history relation (C2b). When wired, every successful
    /// op appends its field deltas to the stream. `None` on a wiring without a
    /// query substrate (the block `_provenance` stamp still lands regardless).
    history: Option<Arc<dyn HistoryStore>>,
    /// The text half of the user's undo stack (D115.A, Option A). Empty on a
    /// wiring without a CRDT, where every entry replays inverse operations.
    ///
    /// A `OnceLock` because the engine is already shared behind an `Arc` when
    /// the CRDT's manager becomes available: `enable_undo_persistence` REPLACES
    /// this engine, so the delegate cannot be a constructor argument.
    text_undo: std::sync::OnceLock<Arc<dyn holon_core::TextUndoDelegate>>,
    /// How many undo entries the previous session left behind and this boot
    /// discarded (D116.a). Non-zero is disclosed on the degraded bus by the
    /// session wiring; zero is the ordinary case.
    discarded_at_boot: usize,
    /// Whoever accepts block writes, read by `instantiate_template`
    /// (docs/Proposals/Templating-2026-07-12.md) so a template written moments
    /// ago is found, and for every block's document and `#+TODO:` ring. `None`
    /// disables the operation, disclosed, and fails every write that needs a
    /// ring.
    write_authority: Option<Arc<dyn holon_core::WriteAuthorityReads>>,
    /// Trust policy (VisionGapAnalysis C5): decides per (origin, entity, op)
    /// whether a dispatch executes against canonical state or is coerced into
    /// a proposal emission. Defaults to [`TrustPolicy::trust_all`] — the gate
    /// is a no-op until a policy is configured.
    trust_policy: Arc<TrustPolicy>,
    /// Orders every operation's writes by admission (see
    /// [`holon_api::admission`]). Undo and redo admit as fences.
    admission: AdmissionOverlay,
    #[cfg(feature = "dispatch-hold")]
    dispatch_hold: Arc<crate::api::dispatch_hold::DispatchHold>,
}

/// The engine-level compound operation name: expands into `create` ops routed
/// through whatever provider owns `block` creation in this session's wiring.
/// Single spelling shared with the frontend picker (`holon_api::template`).
use holon_api::INSTANTIATE_TEMPLATE_OP;

/// The engine-level compound that turns a block into a page (Option B,
/// `docs/Plans/BlockToPageTransform-Options-2026-07-17.md`): mint a new page,
/// move the origin's content + children onto it, leave a `[[page]]` link
/// behind, and re-point inbound backlinks. Composed from ordinary invertible
/// ops so the whole thing is ONE reversible [`UndoEntry`].
const CONVERT_BLOCK_TO_PAGE_OP: &str = "convert_block_to_page";

/// The engine-level compound that folds a duplicate identity into a canonical
/// one (`docs/Plans/MergeBlocksInc1-2026-07-30.md`): move the duplicate's
/// children over, collapse normalization-equal siblings, union tags/props, and
/// leave a REPLICATED redirect so the duplicate's id keeps resolving. Composed
/// from ordinary invertible ops so the whole merge is ONE reversible
/// [`UndoEntry`].
const MERGE_BLOCKS_OP: &str = "merge_blocks";

/// The engine-level compound behind a click on a dangling wiki-link: create the
/// page chain the target names and resolve the links that named it. The
/// creates go to whichever provider owns `block` creation in this wiring.
const CREATE_PAGE_FROM_LINK_OP: &str = "create_page_from_link";

/// Advance a block one step around its owning document's task-state ring
/// (Cmd+Enter). Intercepted at the engine because the ring is a function of the
/// DOCUMENT's declared `#+TODO:` vocabulary, and only the engine holds the
/// handle that resolves it — a storage provider sees one row and can do no
/// better than a hardcoded list, which is exactly the keyword the org parser
/// then refuses to read back.
pub const CYCLE_TASK_STATE_OP: &str = "cycle_task_state";

/// Names the writes that enforce the keyword-convergence rule in failure
/// messages and WARNs. Not a dispatchable op: convergence is a property of
/// every block write, not something a caller asks for.
const CONVERGE_TASK_KEYWORD_OP: &str = "converge_task_keyword";

pub use holon_api::SOURCE_TEXT_FIELD;

/// How a write can change the document, or the ring, its block's subtree is
/// judged by.
enum DocumentChange {
    Parent(String),
    Indent,
    Outdent,
    /// Whether the block becomes a page.
    Page(bool),
    /// The page's new `todo_keywords`; `None` removes the declaration.
    Ring(Option<Value>),
}

impl DocumentChange {
    const FIELDS: [&str; 3] = [
        "parent_id",
        holon_org_format::org_props::TODO_KEYWORDS,
        "tags",
    ];

    fn of_field(field: &str, value: &Value) -> Result<Option<Self>> {
        Ok(match field {
            "parent_id" => Some(Self::Parent(
                value
                    .as_string()
                    .ok_or_else(|| anyhow::anyhow!("`parent_id` must be a string, got {value:?}"))?
                    .to_string(),
            )),
            holon_org_format::org_props::TODO_KEYWORDS => Some(Self::Ring(match value {
                Value::Null => None,
                other => Some(other.clone()),
            })),
            "tags" => {
                let tags = match value {
                    Value::String(csv) => holon_api::Tags::from_csv(csv),
                    Value::Array(items) => items
                        .iter()
                        .map(|t| {
                            t.as_string().map(str::to_string).ok_or_else(|| {
                                anyhow::anyhow!("`tags` must hold strings, got {t:?}")
                            })
                        })
                        .collect::<Result<holon_api::Tags>>()?,
                    Value::Null => holon_api::Tags::default(),
                    other => {
                        bail!("`tags` must be a list or a comma-separated string, got {other:?}")
                    }
                };
                Some(Self::Page(tags.contains(holon_api::PAGE_TAG)))
            }
            _ => None,
        })
    }
}

/// Whether a write may leave a line without the page mark below nothing, where
/// no file holds it. `rehome_entity` moves a leaf there through the dispatcher,
/// so its inner move never meets this judgment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BelowNothing {
    Refused,
    /// Nobody puts the line there now: an undo gives its place back, or the
    /// write comes from a peer or a file, whose text may not be dropped.
    StoodThere,
    /// Holon creates one of its [`holon_api::own_places`].
    OwnPlace,
}

impl BelowNothing {
    fn of(origin: &OpOrigin) -> Self {
        let judged = match origin {
            OpOrigin::Sync | OpOrigin::Ingest => Self::StoodThere,
            _ => Self::Refused,
        };
        planted_faults::fault!(
            "holon::every-origin-leaves-lines-below-nothing",
            judged,
            Self::StoodThere
        )
    }

    fn of_leg(leg: HistoryLeg) -> Self {
        match leg {
            HistoryLeg::Undo => {
                planted_faults::fault!(
                    "holon::an-undo-is-refused-below-nothing",
                    Self::StoodThere,
                    Self::Refused
                )
            }
            HistoryLeg::Redo => Self::Refused,
        }
    }

    fn judge(self, op: &str, content: &str, id: &str) -> Result<()> {
        match self {
            Self::StoodThere => Ok(()),
            Self::Refused | Self::OwnPlace => {
                let way = if op == "create" {
                    "or put the page mark into this same create (`tags`: [\"Page\"])"
                } else {
                    "because only a page can stand there"
                };
                bail!(
                    "{op}: '{}' ({id}) would stand below nothing, where no file holds it: give a \
                     parent in `parent_id`, {way}.",
                    holon_api::block::title_of(content)
                )
            }
        }
    }
}

/// The block's stored task keyword; `None` for a block that is no task.
fn stored_keyword(block: &holon_api::block::Block) -> Option<String> {
    block
        .properties
        .get("task_state")
        .and_then(|v| v.as_string())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// `keyword` as `ring`, the ring of `document`, classifies it for `block`. A
/// keyword the ring does not declare is refused: org reads it as title text, so
/// the file could not hold the state. The empty keyword is the cleared state.
fn state_in_ring(
    op: &str,
    block: &str,
    keyword: &str,
    document: Option<&EntityUri>,
    ring: &holon_org_format::TaskKeywordVocabulary,
) -> Result<holon_api::TaskState> {
    if !keyword.is_empty() && !ring.all_keywords().iter().any(|k| k == keyword) {
        bail!(
            "{op}: task_state {keyword:?} of {block} is not a keyword of the document {}, whose \
             #+TODO: ring is {} | {} — org would read it as title text",
            document.map_or("(none: org's defaults)", |d| d.as_str()),
            ring.active_keywords().join(" "),
            ring.done_keywords().join(" ")
        );
    }
    Ok(holon_api::TaskState::from_keyword_with_done_list(
        keyword,
        ring.done_keywords(),
    ))
}

/// The `task_state` keyword of a stored block, or `None` when it carries none.
fn task_keyword_of(block: &holon_api::Block) -> Option<String> {
    block
        .get_property_str("task_state")
        .filter(|keyword| !keyword.is_empty())
}

/// The id of the child that parks a merged-away block's body when BOTH sides
/// carried content. Derived from the duplicate's id so a merge is idempotent
/// in the id it mints and the block is greppable back to its origin.
/// The writes one source line stands for. See
/// `DispatchingOperationEngine::plan_source_write`.
struct SourceWrite {
    content: String,
    keyword: String,
    content_params: StorageEntity,
    keyword_params: Option<StorageEntity>,
    keyword_changed: bool,
}

/// Who is writing a block's source line: the editor's keystroke surface, or
/// any other caller. Only [`OperationEngine::commit_keystroke`] names the
/// first.
#[derive(Clone, Copy)]
enum SourceChannel {
    Keystroke,
    Write,
}

/// Which undo bucket a merge constituent's inverse belongs to.
enum MergeStep {
    Field,
    Move,
    DedupeMove,
    DedupeField,
    DedupeDelete,
    Redirect,
    Rewrite,
    Delete,
}

#[derive(Default)]
struct MergeBuckets {
    forwards: Vec<Operation>,
    all_changes: Vec<FieldDelta>,
    field_invs: Vec<Operation>,
    move_invs: Vec<Operation>,
    dedupe_move_invs: Vec<Operation>,
    dedupe_field_invs: Vec<Operation>,
    dedupe_delete_invs: Vec<Operation>,
    redirect_inv: Option<Operation>,
    rewrite_inv: Option<Operation>,
    delete_inv: Option<Operation>,
}

/// The write of `absorbed` as `to_id`'s merge provenance. This ONE property
/// write is both the replicated redirect record and the `:merged-from:` the
/// org round-trip carries; the `block_redirects` index is re-derived from it at
/// the SQL write boundary, so the `set_field` inverse retracts both.
fn merged_from_params(to_id: &str, absorbed: &[(String, i64)]) -> StorageEntity {
    use crate::core::merge_blocks_plan::MERGED_FROM_FIELD;
    use crate::core::merge_blocks_plan::render_merged_from;

    let mut p = StorageEntity::new();
    p.insert("id".into(), Value::String(to_id.to_string()));
    p.insert("field".into(), Value::String(MERGED_FROM_FIELD.into()));
    p.insert("value".into(), Value::String(render_merged_from(absorbed)));
    p
}

fn merged_body_child_id(duplicate_id: &str) -> String {
    format!("{duplicate_id}-merged-body")
}

/// Re-parse a plan's `page_id` string into an `EntityUri` for the `[[P]]` link
/// mark. The id crosses the dispatch boundary as a plan `Value` string (the
/// planner minted it via `PageId::for_path`), so this is a genuine boundary.
fn convert_page_uri(page_id: &str) -> EntityUri {
    // ALLOW(entity_uri_from_raw): plan Value string across dispatch boundary
    EntityUri::from_raw(page_id)
}

/// Op names whose params are a block field-map written to `block_raw`, so an
/// injected `_provenance` property lands in the row's `properties` JSON through
/// the existing "unknown fields pack into properties" provider path (zero
/// provider edits). These are the *authoring* ops the vision cares about
/// (rule/agent-created and updated blocks). Chord ops (split/join/move) and the
/// single-field `set_field` shape are covered by the history relation (C2b),
/// not by this property stamp.
const PROVENANCE_STAMPED_OPS: &[&str] = &["create", "update"];

/// Param PAIRS where one param NAMES a field and the other carries its value.
///
/// `set_field`'s `(field, value)` is the whole vocabulary today, verified by
/// enumerating every declared `OperationParam` name — an op that lets the
/// caller choose which field to write declares that choice as a param, and this
/// is the spelling the descriptors use. Adding a second spelling means adding
/// it HERE, which is the one place [`reject_engine_owned_keys`] reads.
const FIELD_NAMING_PARAMS: &[(&str, &str)] = &[("field", "value")];

/// The property keys a whole-BAG value carries.
///
/// Two encodings reach this boundary and both must be read: a decoded `Object`,
/// and the JSON STRING live callers pass (`sql_operation_provider.rs` accepts
/// both when it merges the overflow column). A bag whose shape we cannot read
/// is REFUSED rather than waved through — "I could not tell whether this
/// carries a reserved key" is not evidence that it does not.
fn bag_keys(op_name: &str, value: &Value) -> Result<Vec<String>> {
    match value {
        Value::Object(map) => Ok(map.keys().map(|k| k.to_string()).collect()),
        Value::String(json) => {
            let parsed: serde_json::Value = serde_json::from_str(json).map_err(|e| {
                anyhow::anyhow!(
                    "'{op_name}' carries a '{bag}' bag that is not readable as JSON ({e}), so it \
                     cannot be shown free of the engine-owned keys {ENGINE_OWNED_PARAM_KEYS:?} — \
                     the write is REFUSED rather than trusted unread.",
                    bag = WriteSchema::OVERFLOW_COLUMN,
                )
            })?;
            match parsed {
                serde_json::Value::Object(map) => Ok(map.keys().cloned().collect()),
                other => anyhow::bail!(
                    "'{op_name}' carries a '{bag}' bag that is JSON but not an object (got \
                     {kind}), so it has no property keys to check — the write is REFUSED rather \
                     than trusted unread.",
                    bag = WriteSchema::OVERFLOW_COLUMN,
                    kind = match other {
                        serde_json::Value::Null => "null",
                        serde_json::Value::Bool(_) => "a boolean",
                        serde_json::Value::Number(_) => "a number",
                        serde_json::Value::String(_) => "a string",
                        serde_json::Value::Array(_) => "an array",
                        serde_json::Value::Object(_) => unreachable!("matched above"),
                    },
                ),
            }
        }
        other => anyhow::bail!(
            "'{op_name}' carries a '{bag}' bag of an unreadable shape ({other:?}), so it cannot \
             be shown free of the engine-owned keys {ENGINE_OWNED_PARAM_KEYS:?} — the write is \
             REFUSED rather than trusted unread.",
            bag = WriteSchema::OVERFLOW_COLUMN,
        ),
    }
}

/// Every property key `params` would write, whichever route names it.
///
/// THREE routes, differing only in how deep the key sits: `create`/`update` put
/// it in the param KEYS; `set_field` puts it in the VALUE of a field-naming
/// param; and either shape can instead hand over the whole property BAG, one
/// level deeper again. Reading all three, for every op, is what makes the
/// refusal route-agnostic — an op allowlist has to be extended per route and
/// silently admits the ones nobody remembered (measured twice: `set_field`,
/// then the bag).
///
/// Which param carries a bag comes from the SCHEMA
/// ([`WriteSchema::OVERFLOW_COLUMN`]), not from a list of operations, so a
/// fourth route cannot be opened by inventing another op name.
fn authored_property_keys(op_name: &str, params: &StorageEntity) -> Result<Vec<String>> {
    let mut keys: Vec<String> = params.keys().map(|k| k.to_string()).collect();
    for (name_param, _) in FIELD_NAMING_PARAMS {
        if let Some(named) = params.get(*name_param).and_then(|v| v.as_string()) {
            keys.push(named.to_string());
        }
    }
    keys.extend(bag_property_keys(op_name, params)?);
    Ok(keys)
}

/// The property keys `params` would write inside the property BAG.
fn bag_property_keys(op_name: &str, params: &StorageEntity) -> Result<Vec<String>> {
    let bag = WriteSchema::OVERFLOW_COLUMN;
    let mut keys = Vec::new();
    for (name_param, value_param) in FIELD_NAMING_PARAMS {
        // The named field IS the overflow column, so `value` is the whole bag.
        if params.get(*name_param).and_then(|v| v.as_string()) == Some(bag)
            && let Some(v) = params.get(*value_param)
        {
            keys.extend(bag_keys(op_name, v)?);
        }
    }
    // The bag handed over directly as a param (`create`/`update`).
    if let Some(v) = params.get(bag) {
        keys.extend(bag_keys(op_name, v)?);
    }
    Ok(keys)
}

/// Refuse ANY op that would write a key the ENGINE mints (ruling D5.a).
///
/// Two distinct silent failures, one refusal: on `create`/`update` the stamp
/// below is an `insert`, which REPLACES the authored value; through `set_field`
/// the authored value would instead be taken as authoritative by the
/// substrate-rebuild read (`history_store.rs`) and the trust supervision view.
/// Reserved by EXACT spelling, never by the `_` prefix: see
/// [`ENGINE_OWNED_PARAM_KEYS`].
fn reject_engine_owned_keys(op_name: &str, params: &StorageEntity) -> Result<()> {
    for key in authored_property_keys(op_name, params)? {
        if let Some(owned) = ENGINE_OWNED_PARAM_KEYS.iter().find(|k| **k == key) {
            anyhow::bail!(
                "'{op_name}' would write the engine-owned property key '{owned}', which the \
                 engine mints itself — the write is REFUSED rather than silently overwriting or \
                 forging the stamp. Remove '{owned}' from the operation; the stamp is derived \
                 from the operation's origin."
            );
        }
    }
    Ok(())
}

/// Refuse an op that would write a carrier only the org parser writes
/// ([`holon_org_format::org_props::PARSER_CARRIERS`]), unless the org ingest or
/// a peer merge applies it: from anyone else it is forged file layout.
fn reject_parser_carriers(op_name: &str, params: &StorageEntity, origin: &OpOrigin) -> Result<()> {
    if matches!(origin, OpOrigin::Ingest | OpOrigin::Sync) {
        return Ok(());
    }
    for key in authored_property_keys(op_name, params)? {
        if let Some(carrier) = holon_org_format::org_props::PARSER_CARRIERS
            .iter()
            .find(|k| **k == key)
        {
            anyhow::bail!(
                "'{op_name}' from origin '{}' would write '{carrier}', which only the org parser \
                 writes from a file — the write is REFUSED",
                origin.tag()
            );
        }
    }
    let file_drawer = holon_org_format::org_props::FILE_PROPERTIES;
    if bag_property_keys(op_name, params)?
        .iter()
        .any(|k| k == file_drawer)
    {
        anyhow::bail!(
            "'{op_name}' from origin '{}' would write '{file_drawer}' inside the '{}' bag, where \
             its keys and id go unchecked — the write is REFUSED; write the page drawer as the \
             '{file_drawer}' field",
            origin.tag(),
            WriteSchema::OVERFLOW_COLUMN,
        );
    }
    Ok(())
}

/// Inject the `_provenance` property into an authoring op's params. Pure and
/// clock-free (the timestamp is passed in) so it is directly unit-testable.
fn stamp_params(
    op_name: &str,
    mut params: StorageEntity,
    origin: &OpOrigin,
    now_millis: i64,
) -> Result<StorageEntity> {
    reject_engine_owned_keys(op_name, &params)?;
    if PROVENANCE_STAMPED_OPS.contains(&op_name) {
        let stamp = ProvenanceStamp::from_origin(origin, now_millis);
        params.insert(Arc::from(PROVENANCE_PROPERTY), stamp.to_value());
    }
    Ok(params)
}

/// Build the history events for one completed op — one per field delta, with
/// provenance ids derived from `origin` via [`ProvenanceStamp`] so the stream
/// and the block stamp never disagree. Pure and clock-free (unit-testable).
/// A change of a block property gives no event, and neither does a write that
/// leaves the value as it was.
fn history_events_for(
    entity_name: &str,
    op_name: &str,
    origin: &OpOrigin,
    changes: &[holon_core::FieldDelta],
    now_millis: i64,
) -> Vec<HistoryEvent> {
    let stamp = ProvenanceStamp::from_origin(origin, now_millis);
    let columns = holon_api::schema::BLOCK.columns();
    let is_property = |delta: &holon_core::FieldDelta| {
        entity_name == holon_api::schema::block::RELATION
            && delta.fingerprint == holon_core::DeltaFingerprint::Readable
            && !columns.contains(&delta.field.as_str())
    };
    changes
        .iter()
        .filter(|delta| !is_property(delta) && delta.old_value != delta.new_value)
        .map(|delta| HistoryEvent {
            entity_name: entity_name.to_string(),
            block_id: delta.entity_id.clone(),
            op_name: op_name.to_string(),
            origin: stamp.origin.clone(),
            transition_id: stamp.transition_id.clone(),
            session_id: stamp.session_id.clone(),
            tool_call_id: stamp.tool_call_id.clone(),
            // Reserved for ADR 0024 effect firings; the dispatch chokepoint
            // has no effect id yet, so the column stays NULL for now.
            effect_id: None,
            field: Some(delta.field.clone()),
            old_value: Some(render_value(&delta.old_value)),
            new_value: Some(render_value(&delta.new_value)),
            at_millis: stamp.at_millis,
            // Assigned by the store per record_batch call (one op = one group).
            op_group: None,
        })
        .collect()
}

/// Render a field value to the `new_value` string the history relation stores.
/// Scalars render naturally; structured values fall back to JSON so a query can
/// still match on them (disclosed, lossless-enough for state-transition
/// counts).
fn render_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Integer(i) => i.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Boolean(b) => b.to_string(),
        Value::DateTime(s) | Value::Json(s) => s.clone(),
        Value::Quantity(cell) => cell.original().to_string(),
        Value::Null => "null".to_string(),
        Value::Removed(_) => "removed".to_string(),
        Value::Array(_) | Value::Object(_) => {
            serde_json::to_string(v).unwrap_or_else(|_| format!("{v:?}"))
        }
    }
}

/// The origin's identity rendered for the deterministic proposal id: the
/// origin class plus its per-instance ids, so distinct sessions/tool calls/
/// rules mint distinct proposals while a re-fire of the SAME dispatch
/// converges (unit separators, same discipline as `deterministic_block_id`).
fn origin_identity_key(origin: &OpOrigin) -> String {
    match origin {
        OpOrigin::User | OpOrigin::Sync | OpOrigin::Ingest => origin.tag().to_string(),
        OpOrigin::Rule { transition_id } => format!("rule\x1f{transition_id}"),
        OpOrigin::Agent {
            session_id,
            tool_call_id,
        } => format!("agent\x1f{session_id}\x1f{tool_call_id}"),
    }
}

/// Normalize a block `properties` column value to its object form. The reader
/// may hand back raw JSON TEXT (`String`/`Json`) or an already-structured
/// `Object`; anything else is a loud error.
pub(crate) fn properties_object(value: &Value) -> Result<std::collections::HashMap<String, Value>> {
    match value {
        Value::Object(map) => Ok(map.clone()),
        Value::String(s) | Value::Json(s) => {
            let json: serde_json::Value = serde_json::from_str(s)
                .map_err(|e| anyhow::anyhow!("properties JSON parse failed: {e}"))?;
            match Value::from_json_value(json) {
                Value::Object(map) => Ok(map),
                other => anyhow::bail!("properties JSON is not an object, got {other:?}"),
            }
        }
        other => anyhow::bail!("properties column is neither JSON text nor an object: {other:?}"),
    }
}

/// The inverse of a confirmed constituent replays under the confirmation the
/// forward was given, so undo is admitted by the same net-gate answer.
fn carry_confirmation(
    forward_params: &std::collections::HashMap<String, Value>,
    mut inverse: Operation,
) -> Operation {
    if let Some(confirm) = forward_params.get(crate::api::net_guard::CONFIRM_BREAK_PARAM) {
        inverse.params.insert(
            crate::api::net_guard::CONFIRM_BREAK_PARAM.to_string(),
            confirm.clone(),
        );
    }
    inverse
}

impl DispatchingOperationEngine {
    /// Build an in-memory engine over the given dispatcher (no persistence, no
    /// staleness reader). Used by Loro-only sessions whose reversible ops carry
    /// no field-level preconditions.
    pub fn new(dispatcher: Arc<OperationDispatcher>, clock: Arc<dyn Clock>) -> Self {
        Self::from_state(EngineState {
            dispatcher,
            undo_stack: Arc::new(RwLock::new(UndoStack::default())),
            reader: None,
            store: None,
            seq: AtomicI64::new(0),
            clock,
            text_undo: std::sync::OnceLock::new(),
            discarded_at_boot: 0,
            history: None,
            write_authority: None,
            trust_policy: Arc::new(TrustPolicy::trust_all()),
            admission: AdmissionOverlay::default(),
            #[cfg(feature = "dispatch-hold")]
            dispatch_hold: Arc::default(),
        })
    }

    fn from_state(state: EngineState) -> Self {
        Self {
            state: Arc::new(state),
        }
    }

    fn share(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
        }
    }

    fn state_mut(&mut self) -> &mut EngineState {
        Arc::get_mut(&mut self.state).expect("an engine is configured before it is shared")
    }

    #[cfg(feature = "dispatch-hold")]
    pub fn dispatch_hold(&self) -> &Arc<crate::api::dispatch_hold::DispatchHold> {
        &self.dispatch_hold
    }

    pub fn admission(&self) -> &AdmissionOverlay {
        &self.admission
    }

    /// The footprint admission orders `entity_name.op_name` with `params` by.
    #[cfg(feature = "dispatch-hold")]
    pub fn admission_footprint(
        &self,
        entity_name: &EntityName,
        op_name: &str,
        params: &StorageEntity,
    ) -> Result<Footprint> {
        self.footprint(entity_name, op_name, |key| params.get(key))
    }

    /// Wire the text half of the undo stack (D115.A). Without it, a session
    /// journals no text-epoch markers and cmd-z takes back only operations —
    /// which is the correct behaviour on a leg with no CRDT.
    pub fn install_text_undo(
        &self,
        text_undo: Arc<dyn holon_core::TextUndoDelegate>,
    ) -> Result<()> {
        self.text_undo.set(text_undo).map_err(|_| {
            anyhow::anyhow!(
                "a text-undo delegate is already installed on this engine; a second one would \
                 give the journal two managers to count markers against"
            )
        })
    }

    /// Move `progress` after each change of the operations in flight.
    pub fn with_progress(mut self, progress: holon_api::query_engine::EngineProgress) -> Self {
        self.state_mut().admission = AdmissionOverlay::reporting_to(progress);
        self
    }

    /// Wire the op/effect history relation (C2b). Every successful op then
    /// appends its field deltas to the stream.
    pub fn with_history_store(mut self, history: Arc<dyn HistoryStore>) -> Self {
        self.state_mut().history = Some(history);
        self
    }

    /// Wire a live-state reader without undo persistence. The trust gate uses
    /// it for proposal idempotence checks and `accept_/reject_proposal` reads;
    /// undo preconditions benefit too.
    pub fn with_state_reader(mut self, reader: Arc<dyn UndoStateReader>) -> Self {
        self.state_mut().reader = Some(reader);
        self
    }

    /// Configure the trust policy (VisionGapAnalysis C5). Without this the
    /// default [`TrustPolicy::trust_all`] keeps the gate a no-op.
    pub fn with_trust_policy(mut self, policy: Arc<TrustPolicy>) -> Self {
        self.state_mut().trust_policy = policy;
        self
    }

    /// Wire the block write authority: the engine-level `instantiate_template`
    /// operation and every task-keyword write read documents from it.
    pub fn with_write_authority(
        mut self,
        authority: Arc<dyn holon_core::WriteAuthorityReads>,
    ) -> Self {
        self.state_mut().write_authority = Some(authority);
        self
    }

    /// Build a persistent engine. Loads any prior stack snapshot from `store`
    /// and re-verifies preconditions against live state via `reader` at replay.
    pub async fn new_persistent(
        dispatcher: Arc<OperationDispatcher>,
        reader: Arc<dyn UndoStateReader>,
        store: Arc<dyn UndoStore>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self> {
        // D116.a: undo does NOT survive a restart. The CRDT's text-undo manager
        // is rebuilt empty at every boot, so a text-epoch marker from a
        // previous session stands for typing nothing can take back; and a
        // journal half restored (operations kept, typing dropped) would replay
        // out of the order the user worked in. Clearing the whole thing is the
        // only shape that keeps ONE honest order. The previous session's
        // snapshot is read ONLY to count what is being discarded, so the boot
        // can disclose it.
        let discarded = match store.load().await? {
            Some(json) => serde_json::from_str::<UndoStack>(&json)
                // An unreadable snapshot still means a previous session left
                // history here; report at least one rather than none.
                .map_or(1, |prior| prior.undo_len()),
            None => 0,
        };
        let stack = UndoStack::default();
        let seq = if discarded > 0 {
            // Overwrite the stale snapshot now, so a crash before the first
            // journalled step cannot resurrect it on the next boot.
            store
                .save(&serde_json::to_string(&stack)?, 1)
                .await
                .map_err(|e| {
                    anyhow::anyhow!("clearing the previous session's undo journal: {e}")
                })?;
            1
        } else {
            0
        };
        Ok(Self::from_state(EngineState {
            discarded_at_boot: discarded,
            dispatcher,
            undo_stack: Arc::new(RwLock::new(stack)),
            reader: Some(reader),
            store: Some(store),
            seq: AtomicI64::new(seq),
            clock,
            text_undo: std::sync::OnceLock::new(),
            history: None,
            write_authority: None,
            trust_policy: Arc::new(TrustPolicy::trust_all()),
            admission: AdmissionOverlay::default(),
            #[cfg(feature = "dispatch-hold")]
            dispatch_hold: Arc::default(),
        }))
    }

    /// Persist the current stack snapshot (no-op without a store). Fails loud
    /// on a write error — a dropped persist would silently lose history.
    async fn persist(&self) -> Result<()> {
        if let Some(store) = &self.store {
            let json = {
                let stack = self.undo_stack.read().await;
                serde_json::to_string(&*stack)
                    .map_err(|e| anyhow::anyhow!("undo snapshot serialize: {e}"))?
            };
            let seq = self.seq.fetch_add(1, Ordering::SeqCst);
            store.save(&json, seq).await?;
        }
        Ok(())
    }

    /// [`OperationDispatcher::execute_judged`] over `ops` as the run hands
    /// them to the dispatcher, task-state writes classified: the judgement
    /// sees, and then matches, the op that runs.
    async fn judged_run<F, T>(
        &self,
        ops: &[Operation],
        origin: &OpOrigin,
        execute: F,
    ) -> holon_core::Result<T>
    where
        F: std::future::Future<Output = holon_core::Result<T>>,
    {
        let classified = self.classified(ops).await?;
        self.dispatcher
            .execute_judged(&classified, origin, execute)
            .await
    }

    /// `ops` with the task-state category each keyword write gets from its
    /// document. A create under a block the same plan creates is classified
    /// by the nearest ancestor that exists already.
    async fn classified(&self, ops: &[Operation]) -> Result<Vec<Operation>> {
        let mut planned_parents: HashMap<String, String> = HashMap::new();
        let mut out = Vec::with_capacity(ops.len());
        for op in ops {
            let mut params: StorageEntity = op
                .params
                .iter()
                .map(|(k, v)| (Arc::from(k.as_str()), v.clone()))
                .collect();
            if op.op_name == "create" {
                let text = |key: &str| op.params.get(key).and_then(|v| v.as_string());
                if let (Some(id), Some(parent)) = (text("id"), text("parent_id")) {
                    let mut anchor = parent.to_string();
                    while let Some(up) = planned_parents.get(&anchor) {
                        anchor = up.clone();
                    }
                    params.insert("parent_id".into(), Value::String(anchor));
                    planned_parents.insert(id.to_string(), parent.to_string());
                }
            }
            let mut classified = self
                .classify_task_state(&op.entity_name, &op.op_name, params)
                .await?;
            if let Some(parent) = op.params.get("parent_id") {
                classified.insert("parent_id".into(), parent.clone());
            }
            out.push(Operation::new(
                op.entity_name.clone(),
                &op.op_name,
                &op.display_name,
                classified
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v))
                    .collect(),
            ));
        }
        Ok(out)
    }

    /// Run `execute`, which dispatches exactly `ops`, with the shape gate
    /// judging them once as a whole, under a claim on what `ops` name. See
    /// [`OperationDispatcher::execute_judged`].
    pub async fn execute_judged<F, T>(
        &self,
        ops: &[Operation],
        origin: &OpOrigin,
        execute: F,
    ) -> Result<T>
    where
        F: std::future::Future<Output = Result<T>>,
    {
        let execute = async { execute.await.map_err(Into::into) };
        let mut footprints = Vec::with_capacity(ops.len());
        for op in ops {
            footprints
                .push(self.footprint(&op.entity_name, &op.op_name, |key| op.params.get(key))?);
        }
        let outcome = match footprints.into_iter().reduce(Footprint::union) {
            Some(footprint) => {
                self.claimed_judged_run(ops, footprint, origin, execute)
                    .await
            }
            None => self.judged_run(ops, origin, execute).await,
        };
        outcome.map_err(|e| anyhow::anyhow!("{e}"))
    }

    /// [`Self::judged_run`] holding `footprint` from the judgement to the
    /// plan's last op, so no other write to what the plan names lands between
    /// what was judged and what runs. Every op the plan dispatches must lie
    /// inside `footprint`.
    async fn claimed_judged_run<F, T>(
        &self,
        ops: &[Operation],
        footprint: Footprint,
        origin: &OpOrigin,
        execute: F,
    ) -> holon_core::Result<T>
    where
        F: std::future::Future<Output = holon_core::Result<T>>,
    {
        assert!(
            !self.runs_claimed_plan(),
            "a judged plan nested in another of the same engine would wait on its own claim"
        );
        // A plan whose shape claim closed a wait cycle was refused before
        // `execute` was first polled, so it wrote nothing: it gives up its
        // place and is admitted again, like a single write in `run_ticket`.
        let mut execute = Some(execute);
        let mut claim = self.admission.admit(footprint.clone());
        for attempt in 1..=SHAPE_CLAIM_ATTEMPTS {
            claim.released().await;
            let pending = &mut execute;
            // Boxed where it is built: every scope and combinator around it
            // then moves a pointer, not the plan's future.
            let plan = Box::pin(self.judged_run(ops, origin, async move {
                pending
                    .take()
                    .expect("a plan is run again only when its last attempt never started it")
                    .await
            }));
            let (outcome, run) = PLAN_CLAIM
                .scope(
                    (self.identity(), footprint.clone()),
                    self.running_write(&claim).run(plan),
                )
                .await;
            let started = execute.is_none();
            assert!(
                started || !run.ran,
                "a provider wrote for a plan whose ops never started"
            );
            if outcome.is_ok() || !run.refused || started {
                drop(claim);
                return outcome;
            }
            if attempt == SHAPE_CLAIM_ATTEMPTS {
                drop(claim);
                return outcome.map_err(|e| {
                    format!(
                        "{e}; the plan had its shape claim refused {SHAPE_CLAIM_ATTEMPTS} times \
                         and wrote nothing"
                    )
                    .into()
                });
            }
            let refused = claim.seq();
            drop(claim);
            claim = self.admission.admit(footprint.clone());
            tracing::warn!(
                refused,
                readmitted = claim.seq(),
                "[admission] a judged plan of {} ops closed a wait cycle at its shape claim; \
                 admitted again",
                ops.len()
            );
        }
        unreachable!("the last attempt returns")
    }

    /// [`Self::execute_admitted`] on the heap, built outside the caller's
    /// frame: the caller wraps it in a running write per attempt, and a debug
    /// build keeps a copy of the future per wrapper in that frame.
    #[inline(never)]
    fn boxed_admitted<'a>(
        &'a self,
        request: &'a OpRequest,
    ) -> std::pin::Pin<Box<impl std::future::Future<Output = Result<OpOutcome>> + 'a>> {
        Box::pin(self.execute_admitted(
            &request.entity_name,
            &request.op_name,
            request.params.clone(),
            request.origin.clone(),
        ))
    }

    fn running_write(&self, claim: &holon_api::admission::Claim) -> RunningWrite {
        RunningWrite::new(
            claim.handle(),
            #[cfg(feature = "dispatch-hold")]
            Arc::clone(&self.dispatch_hold),
        )
    }

    fn identity(&self) -> usize {
        Arc::as_ptr(&self.state) as usize
    }

    /// Whether this task runs a judged plan of this engine, under its claim.
    pub(crate) fn runs_claimed_plan(&self) -> bool {
        PLAN_CLAIM
            .try_with(|(engine, _)| *engine == self.identity())
            .unwrap_or(false)
    }

    /// Panics when `request` writes past the claim of the plan this task runs:
    /// a write admission never ordered could land under it.
    fn assert_plan_claim_covers(&self, request: &OpRequest) -> Result<()> {
        let inner = self.footprint_of(request)?;
        PLAN_CLAIM.with(|(_, claim)| {
            assert!(
                claim.covers(&inner),
                "'{}' on '{}' writes {inner:?}, outside its plan's claim {claim:?}",
                request.op_name,
                request.entity_name
            )
        });
        Ok(())
    }

    /// Dispatch `ops` as ONE gesture: the shape gate judges them as one plan
    /// (so a plan legal only as a whole lands, and an illegal one writes
    /// nothing), and a user's plan is one undo entry.
    pub async fn execute_plan(&self, ops: Vec<Operation>, origin: OpOrigin) -> Result<()> {
        // A source-line write is judged as the content and keyword writes it
        // stands for; the gate sees the writes, not the compound.
        let mut expanded = Vec::with_capacity(ops.len());
        for op in ops {
            let is_source = op.entity_name.as_str() == "block"
                && op.op_name == "set_field"
                && op.params.get("field").and_then(|v| v.as_string()) == Some(SOURCE_TEXT_FIELD);
            if !is_source {
                expanded.push(op);
                continue;
            }
            let params: StorageEntity = op
                .params
                .iter()
                .map(|(k, v)| (Arc::from(k.as_str()), v.clone()))
                .collect();
            let write = self.plan_source_write(&params).await?;
            for p in std::iter::once(write.content_params).chain(write.keyword_params) {
                expanded.push(Operation::new(
                    op.entity_name.clone(),
                    "set_field",
                    "set_field",
                    p.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(),
                ));
            }
        }
        let ops = expanded;
        // The fence, not the ops' footprints: the undo group opened below
        // takes every User-origin write of the engine, so a write running
        // beside the plan would join the plan's undo entry.
        self.claimed_judged_run(&ops, Footprint::Fence, &origin, async {
            self.begin_undo_group().await;
            let mut run: Result<()> = Ok(());
            for op in &ops {
                let params: StorageEntity = op
                    .params
                    .iter()
                    .map(|(k, v)| (Arc::from(k.as_str()), v.clone()))
                    .collect();
                if let Err(e) = self
                    .execute_nested(&op.entity_name, &op.op_name, params, origin.clone())
                    .await
                {
                    run = Err(e);
                    break;
                }
            }
            self.end_undo_group().await?;
            run.map_err(Into::into)
        })
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
    }

    /// Open a composite-undo group (Inc1). While open, every User-origin op
    /// dispatched through [`execute_operation`](Self::execute_operation) is
    /// buffered into ONE composite [`UndoEntry`] instead of pushing its own —
    /// so a multi-op compound (template instantiation) is ONE undo gesture.
    /// Nestable (flatten): only the outermost
    /// [`end_undo_group`](Self::end_undo_group) materializes the composite.
    /// Per-op provenance stamping and the history relation are UNCHANGED
    /// (they run per sub-op); only the undo bookkeeping is grouped. The
    /// lock is acquired and released here — the fan-out's own per-op pushes
    /// re-acquire it, so there is no re-entrant hold.
    pub async fn begin_undo_group(&self) {
        self.undo_stack.write().await.begin_group();
    }

    /// Close the innermost composite-undo group opened by
    /// [`begin_undo_group`](Self::begin_undo_group). At the outermost close the
    /// buffered sub-ops materialize as one composite entry (forward ops in
    /// order, inverses reversed leaf-first) and the snapshot is persisted. Loud
    /// on imbalance.
    pub async fn end_undo_group(&self) -> Result<()> {
        self.undo_stack.write().await.end_group();
        self.persist().await
    }

    /// Test-only: push a hand-crafted [`UndoEntry`] directly onto the stack.
    /// Used to exercise the composite-inverse REPLAY paths (e.g.
    /// partial-failure index naming) that natural provider ops cannot force
    /// — the SQL provider's `delete` cascades and its `create` is an
    /// idempotent upsert, so neither fails on a well-formed tree.
    #[cfg(test)]
    pub(crate) async fn push_undo_entry_for_test(&self, entry: UndoEntry) {
        self.undo_stack.write().await.push(entry);
    }

    /// Inject the `_provenance` stamp into an authoring op's params. For
    /// non-authoring ops (or a `set_field`/chord shape) the params pass through
    /// unchanged — those are covered by the C2b history relation, not the block
    /// property stamp. The timestamp is read from the injected clock seam.
    fn stamp_provenance(
        &self,
        op_name: &str,
        params: StorageEntity,
        origin: &OpOrigin,
    ) -> Result<StorageEntity> {
        stamp_params(op_name, params, origin, self.clock.now_millis())
    }

    /// Append one [`HistoryEvent`] per field delta of a completed op to the
    /// history relation, as ONE batch in one transaction (the store assigns
    /// the batch a shared `op_group`). Provenance ids are derived from
    /// `origin` (reusing the same [`ProvenanceStamp`] extraction as the block
    /// stamp, so the two surfaces never disagree). The timestamp is the
    /// injected clock.
    async fn record_history(
        &self,
        history: &dyn HistoryStore,
        entity_name: &str,
        op_name: &str,
        origin: &OpOrigin,
        changes: &[holon_core::FieldDelta],
    ) -> Result<()> {
        let events = history_events_for(
            entity_name,
            op_name,
            origin,
            changes,
            self.clock.now_millis(),
        );
        history.record_batch(events).await
    }

    /// Bring the journal's text-epoch markers level with the text manager.
    ///
    /// The manager decides what one undo step IS — it merges keystrokes that
    /// land inside its merge interval — so the journal cannot count steps for
    /// itself without re-implementing that policy and drifting from it. It
    /// reads the manager's own count instead, which makes *markers ↔ manager
    /// steps, 1:1* true by construction rather than by agreement.
    ///
    /// Called before journaling and before replaying, which is what puts a
    /// marker in the right PLACE: typing that happened before an operation is
    /// materialised before that operation's entry goes on the stack.
    ///
    /// A count that went DOWN needs no work: the only thing that lowers it is
    /// an undo this engine delegated, which popped the marker in the same
    /// gesture.
    pub async fn sync_text_epochs(&self) -> Result<()> {
        let Some(text_undo) = self.text_undo.get() else {
            return Ok(());
        };
        let depth = text_undo.undo_depth().map_err(|e| {
            anyhow::anyhow!("reading the text-undo manager's depth to place journal markers: {e:#}")
        })?;
        let mut stack = self.undo_stack.write().await;
        let markers = stack.text_epoch_count();
        if depth == markers {
            return Ok(());
        }
        if depth > markers {
            for _ in markers..depth {
                let group_id = stack.next_group_id();
                stack.push(UndoEntry::text_epoch(group_id));
            }
        } else {
            // The manager evicted its oldest groups at its cap. Their markers
            // now point at nothing, and the oldest markers are the ones that
            // lost their groups — the manager pops from the front too.
            let dropped = markers - depth;
            for _ in depth..markers {
                assert!(
                    stack.drop_oldest_text_epoch(),
                    "the marker count exceeded the manager depth but no marker was found to drop"
                );
            }
            // Disclosed, never silent: the user loses reachable undo steps
            // here. Ordinarily it is the oldest typing ageing out at the
            // manager's cap; it is also how a manager that lost groups it
            // should not have (a rebuilt manager, a peer-id change) stops
            // wedging the stack instead of erroring on every press.
            tracing::info!(
                target: "undo.superseded",
                dropped,
                depth,
                "dropped {dropped} text-undo marker(s) whose groups the manager no longer holds"
            );
        }
        drop(stack);
        self.persist().await
    }

    /// How many undo entries the previous session left behind and this boot
    /// discarded (D116.a). Zero on a fresh replica and on every boot after the
    /// first, because the journal is cleared as it is read.
    pub fn discarded_at_boot(&self) -> usize {
        self.discarded_at_boot
    }

    /// How many text-epoch markers the undo side currently holds.
    ///
    /// Does NOT sync first: a caller checking the 1:1 invariant must be able to
    /// read the two counts independently.
    pub async fn text_epoch_count(&self) -> usize {
        self.undo_stack.read().await.text_epoch_count()
    }

    /// Undo one text group and consume its marker.
    ///
    /// `Ok(None)` means the group was already SUPERSEDED — the manager popped
    /// it and reported nothing undone, because something else replaced that
    /// text since it was typed (a file change, or a field write). That is not
    /// an error: the user's edit really is gone, and the honest response is to
    /// consume the marker, say so, and carry on to the next entry. Refusing
    /// here instead would leave the marker on the stack and every later cmd-z
    /// would hit the same refusal — the stack would never move again.
    ///
    /// The genuinely impossible case is a marker with NO group behind it at
    /// all: that is a journal/manager desync, and it stays loud.
    async fn undo_text_epoch(&self) -> Result<Option<UndoOutcome>> {
        let text_undo = self.text_undo.get().ok_or_else(|| {
            anyhow::anyhow!(
                "undo: the top of the journal is a text-epoch marker but this session has no \
                 text-undo manager. The marker was written by a session that had one, so the \
                 typing it stands for cannot be taken back here."
            )
        })?;
        let depth = text_undo
            .undo_depth()
            .map_err(|e| anyhow::anyhow!("undo: reading the text-undo depth: {e:#}"))?;
        // Unreachable by construction: `sync_text_epochs` runs first on every
        // undo and drops markers whose groups are gone, so a marker can only be
        // on top when the manager still holds a group. Kept as the loud floor
        // for a future caller that reaches here without syncing.
        anyhow::ensure!(
            depth > 0,
            "undo: the journal holds a text-epoch marker but the text-undo manager holds no \
             groups at all. The journal and the manager have desynchronised; refusing rather \
             than reporting an undo that did nothing."
        );
        let undone = text_undo
            .undo_one()
            .map_err(|e| anyhow::anyhow!("undo: text-epoch marker: {e:#}"))?;
        // The marker is consumed either way: the group it stood for is gone
        // from the manager in both branches, so leaving it would desynchronise
        // the 1:1 invariant AND wedge the stack.
        self.undo_stack.write().await.commit_undo(Vec::new());
        self.persist().await?;
        if !undone {
            tracing::info!(
                target: "undo.superseded",
                "that edit was already replaced by a later change, so there was nothing to take \
                 back; continuing to the previous step"
            );
            return Ok(None);
        }
        Ok(Some(UndoOutcome::Applied))
    }

    /// Redo one text group, then restore its marker.
    async fn redo_text_epoch(&self) -> Result<Option<UndoOutcome>> {
        let text_undo = self.text_undo.get().ok_or_else(|| {
            anyhow::anyhow!(
                "redo: the top of the redo stack is a text-epoch marker but this session has no \
                 text-undo manager."
            )
        })?;
        let redone = text_undo
            .redo_one()
            .map_err(|e| anyhow::anyhow!("redo: text-epoch marker: {e:#}"))?;
        self.undo_stack.write().await.commit_redo(Vec::new());
        self.persist().await?;
        if !redone {
            tracing::info!(
                target: "undo.superseded",
                "that edit had already been replaced, so there was nothing to reapply; \
                 continuing to the next step"
            );
            return Ok(None);
        }
        Ok(Some(UndoOutcome::Applied))
    }

    /// Journal a completed step and persist the snapshot.
    async fn journal_step(&self, entry: UndoEntry) -> Result<()> {
        // Before this entry lands, materialise any typing that happened before
        // it, so the stack's order is the order the user worked in.
        self.sync_text_epochs().await?;
        self.undo_stack.write().await.push(entry);
        self.persist().await
    }

    /// Dispatch a stored op verbatim (used for inverse/forward replay). Never
    /// pushes an undo entry — replays bypass the push path by construction.
    /// Replay one undo/redo op through the dispatcher, returning the field
    /// deltas it produced. The caller aggregates these to decide whether the
    /// whole entry made an observable change (see
    /// [`Self::changes_are_vacuous`]): a provably-vacuous replay
    /// (identical-content set_field) must be reported
    /// as [`UndoOutcome::NoChange`], never as `Applied`.
    ///
    /// The replay of a typed text adds its opposite to `opposites`.
    async fn replay(
        &self,
        op: &Operation,
        leg: HistoryLeg,
        opposites: &mut Vec<Option<Operation>>,
    ) -> Result<Vec<FieldDelta>> {
        let params: StorageEntity = op
            .params
            .iter()
            .map(|(k, v)| (Arc::from(k.as_str()), v.clone()))
            .collect();
        // The replay of a text write converges like the write itself: undoing a
        // promotion restores keyword-headed text, which IS the task again.
        // Every other op gives lines back as they were stored, or has its
        // recorded repair behind it.
        let writes_field = op.op_name == "set_field";
        let (params, converged) = if writes_field {
            self.converge_block_write(&op.entity_name, &op.op_name, params)
                .await?
        } else {
            (params, None)
        };
        let params = self
            .classify_task_state(&op.entity_name, &op.op_name, params)
            .await?;
        let rehomed = self
            .rehomed_root(
                &op.entity_name,
                &op.op_name,
                &params,
                BelowNothing::of_leg(leg),
            )
            .await?;
        self.claim_follow_ups(
            &op.entity_name,
            &op.op_name,
            &params,
            rehomed.as_ref(),
            &OpOrigin::User,
        )
        .await?;
        let mut result = self
            .dispatcher
            .execute_operation(&op.entity_name, &op.op_name, params)
            .await
            .map_err(|e| match e.downcast::<holon_core::LinesBelowRefused>() {
                Ok(refusal) => anyhow::Error::new(*refusal),
                Err(e) => anyhow::anyhow!("undo/redo replay of '{}' failed: {e}", op.op_name),
            })?;
        let is_typed = |op: &Operation| op.params.contains_key(holon_api::BEFORE_TEXT_PARAM);
        if is_typed(op) {
            opposites.push(result.undo.into_option().filter(is_typed));
        } else if op.op_name == holon_core::undo::REMOVES_SPLIT_LINE {
            opposites.push(result.undo.into_option());
        } else if op.op_name == "delete" && op.entity_name == "block" {
            let puts_line = |op: &Operation| op.op_name == holon_core::undo::PUTS_LINE;
            let line = result.undo.into_option().filter(puts_line);
            opposites.extend(line.map(Some));
        }
        if let Some(root) = &rehomed {
            self.recategorize(root).await?;
        }
        // A replay is the user taking their own gesture back, so its
        // convergence repairs are judged as the user's too.
        if let Some((id, promotion)) = &converged {
            let (_, _, ch) = self
                .write_converged_task_state(id, promotion, &OpOrigin::User)
                .await?;
            result.changes.extend(ch);
        }
        if writes_field {
            let (_, _, post_ch) = self
                .converge_after_write(&op.entity_name, &result.changes, &OpOrigin::User)
                .await?;
            result.changes.extend(post_ch);
        }
        Ok(result.changes)
    }

    /// Whether a set of replayed field deltas PROVES the operation changed
    /// nothing: at least one delta was reported AND every reported delta is
    /// vacuous (`old_value == new_value`). An empty delta set is NOT provably
    /// vacuous — a write of an edge field can report none yet is a real change
    /// — so it conservatively reads as "changed" (single-writer safe).
    /// Column set_field always reports a delta, so an identical-content write
    /// (the poison entry this classifier exists to catch) is provably vacuous.
    fn changes_are_vacuous(changes: &[FieldDelta]) -> bool {
        !changes.is_empty() && changes.iter().all(|d| d.old_value == d.new_value)
    }

    /// Execute `instantiate_template`
    /// (docs/Proposals/Templating-2026-07-12.md): load the template
    /// subtree, build the deterministic instantiation plan, and dispatch
    /// one `create` per node through the NORMAL operation path —
    /// so C2a provenance stamping, the C2b history relation, and per-create
    /// undo classification all apply unchanged. Returns the instance root id.
    async fn run_instantiate_template(
        &self,
        params: &StorageEntity,
        origin: &OpOrigin,
    ) -> Result<Option<Value>> {
        use holon_api::template_instantiation::InstantiateRequest;
        use holon_api::template_instantiation::plan_instantiation;

        let authority = self.write_authority.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "instantiate_template requires the block write authority — not wired in this \
                 session"
            )
        })?;
        let request = InstantiateRequest::from_params(params)?;
        // Fail loud on a bogus target_parent — silently creating an orphaned
        // subtree violates the C2a invariant (every block has a reachable
        // parent chain to a page root).
        if !authority
            .block_exists(&EntityUri::parse(&request.target_parent)?)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?
        {
            bail!(
                "instantiate_template: target_parent '{}' does not exist",
                request.target_parent
            );
        }
        // Verify the block-to-replace exists BEFORE any create, so an empty→
        // in-place instantiation against a stale id fails loud without leaving
        // a half-instantiated orphan subtree behind.
        if let Some(replace_id) = &request.replace_block
            && !authority
                .block_exists(&EntityUri::parse(replace_id)?)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
        {
            bail!("instantiate_template: replace_block '{replace_id}' does not exist");
        }
        let nodes = authority
            .subtree(&EntityUri::parse(&request.template_id)?)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .ok_or_else(|| anyhow::anyhow!("template '{}' not found", request.template_id))?;
        let plan = plan_instantiation(&nodes, &request)?;
        self.refuse_template_keywords(&request.target_parent, &nodes)
            .await?;

        let block_entity = EntityName::new("block");
        let creates = plan.creates;
        let replace_block = request.replace_block.clone();
        let root_id = plan.root_id;

        // Composite undo (Inc3): the whole instantiation is ONE user gesture,
        // so wrap the per-create fan-out (+ any empty→in-place delete) in ONE
        // undo group. Each sub-op still runs the ordinary op path UNCHANGED —
        // C2a provenance stamping, the C2b history relation, and per-op undo
        // classification all apply verbatim; only the undo PUSH is buffered, so
        // the N per-create entries collapse into ONE composite entry (inverse =
        // leaf-first deletes, so one undo removes every instance block). A
        // Rule/Sync-origin instantiation buffers nothing (the push is
        // User-gated), so its group materializes NOTHING.
        let mut plan: Vec<Operation> = creates
            .iter()
            .map(|p| {
                Operation::new(
                    block_entity.clone(),
                    "create",
                    "create",
                    p.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(),
                )
            })
            .collect();
        if let Some(replace_id) = &replace_block {
            plan.push(Operation::new(
                block_entity.clone(),
                "delete",
                "delete",
                std::collections::HashMap::from([(
                    "id".to_string(),
                    Value::String(replace_id.clone()),
                )]),
            ));
        }
        self.judged_run(&plan, origin, async {
            self.begin_undo_group().await;
            let fanout: Result<()> = async {
                for create_params in creates {
                    // A nested instantiate cannot occur: the plan only emits
                    // `create`.
                    self.execute_nested(&block_entity, "create", create_params, origin.clone())
                        .await?;
                }
                // Empty→in-place placement (frontend picker): the instance
                // is created, now delete the empty block it supersedes.
                // Ordered AFTER the creates so a failed instantiation never
                // destroys the target.
                if let Some(replace_id) = &replace_block {
                    let mut del_params: StorageEntity = StorageEntity::default();
                    del_params.insert(Arc::from("id"), Value::String(replace_id.clone()));
                    self.execute_nested(&block_entity, "delete", del_params, origin.clone())
                        .await?;
                }
                Ok(())
            }
            .await;
            // ALWAYS close the group — even on a mid-fan-out failure — so a
            // partial instantiation is ONE undoable composite (of the sub-ops
            // that landed) and never leaks an open group into the next
            // operation.
            self.end_undo_group().await?;
            fanout.map_err(Into::into)
        })
        .await
        .map_err(|e| anyhow::anyhow!("instantiate_template: {e}"))?;
        Ok(Some(Value::String(root_id)))
    }

    /// Refuse an instantiation, naming every offender, when a template task
    /// carries a keyword the ring of `target_parent`'s document does not
    /// declare. Every instance block lands in that document.
    async fn refuse_template_keywords(
        &self,
        target_parent: &str,
        nodes: &[holon_api::Block],
    ) -> Result<()> {
        let op = "instantiate_template";
        let (document, ring) = self.document_ring(op, target_parent).await?;
        let refusals: Vec<String> = nodes
            .iter()
            .filter_map(|node| {
                let keyword = stored_keyword(node)?;
                state_in_ring(op, node.id.as_str(), &keyword, document.as_ref(), &ring).err()
            })
            .map(|refusal| format!("{refusal:#}"))
            .collect();
        if !refusals.is_empty() {
            bail!("{}", refusals.join("; "));
        }
        Ok(())
    }

    /// Route ONE constituent write of a compound to the dispatcher under the
    /// COMPOUND's origin.
    ///
    /// A constituent is not a gesture of its own: it is part of the operation
    /// that entered the engine, so every gate below — the write tier's above
    /// all — must judge it by that operation's provenance. Dispatching it as a
    /// user's edit would let an ingest-origin compound be refused for a rule
    /// no ingest is subject to. `Verbatim` because the compound computed these
    /// bytes; nothing here was freshly authored.
    async fn dispatch_constituent_op(
        &self,
        op_name: &str,
        params: StorageEntity,
        origin: &OpOrigin,
    ) -> Result<holon_core::OperationResult> {
        self.dispatch_constituent_placed(op_name, params, origin, BelowNothing::of(origin))
            .await
    }

    async fn dispatch_constituent_placed(
        &self,
        op_name: &str,
        params: StorageEntity,
        origin: &OpOrigin,
        below_nothing: BelowNothing,
    ) -> Result<holon_core::OperationResult> {
        let block = EntityName::new("block");
        let params = self.classify_task_state(&block, op_name, params).await?;
        let rehomed = self
            .rehomed_root(&block, op_name, &params, below_nothing)
            .await?;
        self.claim_follow_ups(&block, op_name, &params, rehomed.as_ref(), origin)
            .await?;
        let result = self
            .dispatcher
            .execute_operation_with_provenance(
                &block,
                op_name,
                params,
                AuthoredInput::Verbatim,
                origin.clone(),
            )
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        if let Some(root) = &rehomed {
            self.recategorize(root).await?;
        }
        Ok(result)
    }

    /// Dispatch ONE constituent write of the block→page compound through the
    /// normal dispatcher path (exactly as the UI would), returning the stored
    /// FORWARD op (for redo), its exact op-level INVERSE (for undo), and the
    /// field deltas it produced. Fails loud if the constituent cannot describe
    /// an inverse — sub-ruling 5: a partial-undo transform is never shipped.
    async fn dispatch_constituent(
        &self,
        op_name: &str,
        params: StorageEntity,
        origin: &OpOrigin,
    ) -> Result<(Operation, Operation, Vec<FieldDelta>)> {
        let block = EntityName::new("block");
        let params = self.classify_task_state(&block, op_name, params).await?;
        let forward = Operation::new(
            block.clone(),
            op_name,
            op_name,
            params
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        );
        let forward_params = forward.params.clone();
        let result = self
            .dispatch_constituent_op(op_name, params, origin)
            .await
            .map_err(|e| {
                anyhow::anyhow!("convert_block_to_page: constituent '{op_name}' failed: {e}")
            })?;
        let inverse = match result.undo {
            UndoAction::Undo(inv) => inv,
            UndoAction::DeclaredIrreversible(reason) => bail!(
                "convert_block_to_page: constituent '{op_name}' is irreversible ({reason}) — \
                 refusing to ship a partial-undo transform (sub-ruling 5)"
            ),
            UndoAction::Undeclared => bail!(
                "convert_block_to_page: constituent '{op_name}' returned an Undeclared undo \
                 classification"
            ),
        };
        Ok((
            forward,
            carry_confirmation(&forward_params, inverse),
            result.changes,
        ))
    }

    /// The block that holds the page id `id` now, for a plan that puts the page
    /// under `parent`. Read from the write authority: a projection can lag
    /// behind text typed into the page.
    async fn standing_page(
        &self,
        op: &str,
        id: &EntityUri,
        parent: &str,
    ) -> Result<Option<crate::core::block_to_page_plan::StandingPage>> {
        let authority = self.block_authority(op)?;
        let unread = |e| anyhow::anyhow!("{op}: reading page {id}: {e}");
        let Some(held) = authority.block(id).await.map_err(unread)? else {
            return Ok(None);
        };
        let moved_to = if held.parent_id.as_str() == parent {
            None
        } else if held.parent_id.is_no_parent() {
            Some("the top level".to_string())
        } else {
            let above = authority
                .block(&held.parent_id)
                .await
                .map_err(unread)?
                .ok_or_else(|| anyhow::anyhow!("{op}: the parent of page {id} is missing"))?;
            Some(format!(
                "\"{}\"",
                holon_api::block::title_of(&above.content)
            ))
        };
        Ok(Some(crate::core::block_to_page_plan::StandingPage {
            children: authority.children(id).await.map_err(unread)?.len(),
            page: held,
            moved_to,
        }))
    }

    /// The writes that make the `missing` pages of a path, root→leaf. Every
    /// page is looked up here, so a refusal comes before the first write.
    async fn path_page_ops(
        &self,
        op: &str,
        command: &str,
        missing: &[crate::core::block_to_page_plan::PlanSegment],
        origin: &OpOrigin,
    ) -> Result<Vec<(&'static str, StorageEntity)>> {
        use crate::core::block_to_page_plan::PageIdCheck;
        use crate::core::block_to_page_plan::check_page_id;

        let mut ops = Vec::new();
        for seg in missing {
            // ALLOW(entity_uri_from_raw): a page id the planner derived.
            let id = EntityUri::from_raw(&seg.id);
            let holder = self.standing_page(op, &id, &seg.parent_id).await?;
            let name = Value::String(seg.name.clone());
            let tags = Value::Array(vec![Value::String(holon_api::PAGE_TAG.to_string())]);
            let check = holder
                .map(|held| check_page_id(command, &seg.name, &held))
                .transpose()?;
            match check {
                None => {
                    let mut p = StorageEntity::new();
                    p.insert("id".into(), Value::String(seg.id.clone()));
                    p.insert("content".into(), name);
                    p.insert("parent_id".into(), Value::String(seg.parent_id.clone()));
                    p.insert("tags".into(), tags);
                    ops.push(("create", self.stamp_provenance("create", p, origin)?));
                }
                // Field by field, so that undo keeps the page.
                Some(PageIdCheck::Untitled) => {
                    for (field, value) in [("content", name), ("tags", tags)] {
                        let mut p = StorageEntity::new();
                        p.insert("id".into(), Value::String(seg.id.clone()));
                        p.insert("field".into(), Value::String(field.into()));
                        p.insert("value".into(), value);
                        ops.push(("set_field", p));
                    }
                }
                Some(PageIdCheck::Titled { .. }) => {}
            }
        }
        Ok(ops)
    }

    /// Execute [`CREATE_PAGE_FROM_LINK_OP`]. Params: `target` (the `/`-joined
    /// wiki-link target). Returns the leaf page id. Records no undo entry:
    /// undoing a chain creation would leave the healed links dangling again.
    async fn run_create_page_from_link(
        &self,
        params: &StorageEntity,
        origin: &OpOrigin,
    ) -> Result<Option<Value>> {
        use crate::core::page_chain_plan::PageChainPlan;

        let block = EntityName::new("block");
        let target = params
            .get("target")
            .and_then(|v| v.as_string())
            .ok_or_else(|| anyhow::anyhow!("create_page_from_link: missing 'target' parameter"))?
            .to_string();
        let plan_result = self
            .dispatcher
            .execute_operation(&block, "page_chain_plan", params.clone())
            .await
            .map_err(|e| anyhow::anyhow!("create_page_from_link: planning failed: {e}"))?;
        let plan_value = plan_result.response.ok_or_else(|| {
            anyhow::anyhow!("create_page_from_link: planner returned no plan payload")
        })?;
        let plan = PageChainPlan::from_value(&plan_value)
            .map_err(|e| anyhow::anyhow!("create_page_from_link: {e}"))?;

        let mut all_changes = Vec::new();
        let path_ops = self
            .path_page_ops(
                CREATE_PAGE_FROM_LINK_OP,
                "Create page",
                &plan.missing,
                origin,
            )
            .await?;
        for (name, p) in path_ops {
            let page = p.get("id").cloned();
            let result = self
                .dispatch_constituent_op(name, p, origin)
                .await
                .map_err(|e| {
                    anyhow::anyhow!("create_page_from_link: {name} of page {page:?} failed: {e}")
                })?;
            all_changes.extend(result.changes);
        }

        let mut heal = StorageEntity::new();
        heal.insert("page_id".into(), Value::String(plan.leaf_id.clone()));
        heal.insert("target".into(), Value::String(target));
        self.dispatcher
            .execute_operation(&block, "heal_page_links", heal)
            .await
            .map_err(|e| anyhow::anyhow!("create_page_from_link: {e}"))?;

        if let Some(history) = &self.history {
            self.record_history(
                history.as_ref(),
                "block",
                CREATE_PAGE_FROM_LINK_OP,
                origin,
                &all_changes,
            )
            .await?;
        }

        Ok(Some(Value::String(plan.leaf_id)))
    }

    /// Execute the block → page transform (Option B). See
    /// [`CONVERT_BLOCK_TO_PAGE_OP`]. Params: `target` (origin block id) and
    /// optional `destination_path` (`/`-joined page path; empty = vault root,
    /// missing segments are created). Returns the new page id.
    async fn run_convert_block_to_page(
        &self,
        params: &StorageEntity,
        origin: &OpOrigin,
    ) -> Result<Option<Value>> {
        use holon_api::PAGE_TAG;
        use holon_api::inline_mark::EntityRef;
        use holon_api::inline_mark::InlineMark;
        use holon_api::inline_mark::MarkSpan;
        use holon_api::inline_mark::marks_to_json;

        use crate::core::block_to_page_plan::BlockToPagePlan;
        use crate::core::block_to_page_plan::PageWrite;
        use crate::core::block_to_page_plan::TURN_INTO_PAGE;

        // Runs under its admission fence, so no other write lands between the
        // plan's read and the composite entry's journal.
        let block = EntityName::new("block");

        // 1. Plan (read-only): origin content+marks, ordered children, resolved
        //    destination chain. Provider-side because it needs DB reads.
        let plan_result = self
            .dispatcher
            .execute_operation(&block, "block_to_page_plan", params.clone())
            .await
            .map_err(|e| anyhow::anyhow!("convert_block_to_page: planning failed: {e}"))?;
        let plan_value = plan_result.response.ok_or_else(|| {
            anyhow::anyhow!("convert_block_to_page: planner returned no plan payload")
        })?;
        let plan = BlockToPagePlan::from_value(&plan_value)
            .map_err(|e| anyhow::anyhow!("convert_block_to_page: {e}"))?;

        // The window a test must be able to force: everything this compound
        // read above is about to be rewritten below, and a competing write must
        // not land here. Wide enough for a whole competing write.
        #[cfg(feature = "test-yield")]
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        // Read from the write authority: a projection can lag behind text typed
        // into the page. Refused before any constituent writes.
        // ALLOW(entity_uri_from_raw): plan.page_id is a stored or a derived
        // page id.
        let page = EntityUri::from_raw(&plan.page_id);
        let authority = self.block_authority(CONVERT_BLOCK_TO_PAGE_OP)?;
        let holder = self
            .standing_page(CONVERT_BLOCK_TO_PAGE_OP, &page, &plan.destination_parent_id)
            .await?;
        // ALLOW(entity_uri_from_raw): the id the planner read the line by.
        let line = EntityUri::from_raw(&plan.origin_id);
        let line_marks = authority
            .block(&line)
            .await
            .map_err(|e| anyhow::anyhow!("convert_block_to_page: reading line {line}: {e}"))?
            .ok_or_else(|| anyhow::anyhow!("convert_block_to_page: line {line} is gone"))?
            .marks
            .unwrap_or_default();
        let page_write = plan.page_write(holder.as_ref(), &line_marks)?;
        let path_ops = self
            .path_page_ops(
                CONVERT_BLOCK_TO_PAGE_OP,
                TURN_INTO_PAGE,
                &plan.missing_segments,
                origin,
            )
            .await?;

        // P declares the ring of the document it leaves, so its children keep
        // their keywords' ring.
        let source = self
            .document_page(CONVERT_BLOCK_TO_PAGE_OP, &plan.origin_id)
            .await?;
        let ring = holon_org_format::TaskKeywordVocabulary::from_declared(
            source.as_ref().and_then(|page| page.todo_keywords()),
        );
        let declared_ring = source
            .filter(|_| ring != holon_org_format::TaskKeywordVocabulary::default())
            .and_then(|page| page.get_property(holon_org_format::org_props::TODO_KEYWORDS));
        for child in &plan.child_ids {
            // ALLOW(entity_uri_from_raw): a child id the planner read from the
            // store.
            let child = EntityUri::from_raw(child);
            self.refuse_move_into(CONVERT_BLOCK_TO_PAGE_OP, &child, Some(&page), &ring)
                .await?;
        }

        // Inverses are bucketed per step, NOT blanket-reversed: the undo order
        // must reverse the STEPS while keeping the child re-homes in FORWARD
        // order (each child's move-back anchors on its original predecessor, so
        // C1 must land before C2), and delete the hierarchy leaf→root.
        let page_tag = || Value::Array(vec![Value::String(PAGE_TAG.to_string())]);

        // 2. The missing destination-hierarchy pages, root→leaf: `path_ops`.

        // 3. Create the new page P, moving the origin's content (+ marks) onto
        //    it. `create` inverse = delete(P) (leaf-exact: its children are
        //    re-homed BACK before P is deleted on undo).
        let mut pc = StorageEntity::new();
        pc.insert("id".into(), Value::String(plan.page_id.clone()));
        pc.insert("content".into(), Value::String(plan.page_title.clone()));
        pc.insert(
            "parent_id".into(),
            Value::String(plan.destination_parent_id.clone()),
        );
        pc.insert("tags".into(), page_tag());
        if let Some(declared) = declared_ring {
            pc.insert(holon_org_format::org_props::TODO_KEYWORDS.into(), declared);
        }
        if let Value::String(marks) = &plan.origin_marks
            && !marks.is_empty()
            && marks != "[]"
        {
            pc.insert("marks".into(), Value::String(marks.clone()));
        }
        let page_ops: Vec<(&str, StorageEntity)> = match page_write {
            PageWrite::Create => vec![("create", self.stamp_provenance("create", pc, origin)?)],
            PageWrite::Fill {
                content,
                tag,
                marks,
            } => [
                (content, "content"),
                (tag, "tags"),
                (marks, "marks"),
                (true, holon_org_format::org_props::TODO_KEYWORDS),
            ]
            .into_iter()
            .filter(|(wanted, _)| *wanted)
            .filter_map(|(_, field)| {
                let mut p = StorageEntity::new();
                p.insert("id".into(), Value::String(plan.page_id.clone()));
                p.insert("field".into(), Value::String(field.into()));
                p.insert("value".into(), pc.remove(field)?);
                Some(("set_field", p))
            })
            .collect(),
        };

        // 4. Re-home each child under P, preserving sibling order
        //    (after_block_id = the previous child). move_block inverse restores
        //    the child's original parent + predecessor exactly.
        let mut move_params = Vec::new();
        let mut prev: Option<String> = None;
        for child in &plan.child_ids {
            let mut mp = StorageEntity::new();
            mp.insert("id".into(), Value::String(child.clone()));
            mp.insert("parent_id".into(), Value::String(plan.page_id.clone()));
            // EVERY child travels, so rule machinery among them keeps the
            // siblings it is read with and the net gate's separation refusal
            // does not apply. One move's delta cannot show that, so this loop
            // states it.
            mp.insert(
                crate::api::net_guard::CONFIRM_BREAK_PARAM.into(),
                Value::String(
                    crate::api::net_guard::ConfirmableClass::MachineryContainment
                        .as_str()
                        .to_string(),
                ),
            );
            match &prev {
                Some(pid) => {
                    mp.insert("after_block_id".into(), Value::String(pid.clone()));
                }
                None => {
                    mp.insert("after_block_id".into(), Value::Null);
                }
            }
            move_params.push(mp);
            prev = Some(child.clone());
        }

        // 5. Leave a `[[P]]` link behind. The origin's TEXT is unchanged; only
        //    its marks become the Link to P. A DIRECT `set_field(marks=…)` (not
        //    a `content=Object` write, whose dispatcher-split marks follow-up
        //    drops the marks inverse) yields the exact `set_field(marks=old)`
        //    inverse — so undo restores the origin's original marks faithfully.
        //
        //    The link covers the title text of the stored title line, when org
        // can    hold it as a link (`linkable_title`).
        let link_marks: Vec<MarkSpan> =
            holon_org_format::parser::linkable_title(&plan.origin_content, &plan.origin_tags)
                .map(|(start, label)| {
                    MarkSpan::new(
                        start,
                        start + label.chars().count(),
                        InlineMark::Link {
                            target: EntityRef::from_uri(&convert_page_uri(&plan.page_id)),
                            label,
                        },
                    )
                })
                .into_iter()
                .collect();
        let mut sf = StorageEntity::new();
        sf.insert("id".into(), Value::String(plan.origin_id.clone()));
        sf.insert("field".into(), Value::String("marks".into()));
        sf.insert("value".into(), Value::String(marks_to_json(&link_marks)));

        // 6. Re-point inbound backlinks origin → P (exact capture-based inverse
        //    `restore_link_resolution`).
        let mut rw = StorageEntity::new();
        rw.insert("from".into(), Value::String(plan.origin_id.clone()));
        rw.insert("to".into(), Value::String(plan.page_id.clone()));

        // The whole transform is ONE plan to the shape gate.
        let as_op = |name: &str, p: &StorageEntity| {
            Operation::new(
                block.clone(),
                name,
                name,
                p.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(),
            )
        };
        let mut plan_ops: Vec<Operation> =
            path_ops.iter().map(|(name, p)| as_op(name, p)).collect();
        plan_ops.extend(page_ops.iter().map(|(name, p)| as_op(name, p)));
        plan_ops.extend(move_params.iter().map(|p| as_op("move_block", p)));
        plan_ops.push(as_op("set_field", &sf));
        plan_ops.push(as_op("rewrite_link_resolution", &rw));

        // Inverses are bucketed per step, NOT blanket-reversed: the undo order
        // must reverse the STEPS while keeping the child re-homes in FORWARD
        // order (each child's move-back anchors on its original predecessor, so
        // C1 must land before C2), and delete the hierarchy leaf→root.
        let (
            forwards,
            mut seg_invs,
            mut page_invs,
            child_invs,
            marks_inv,
            rewrite_inv,
            all_changes,
        ) = self
            .judged_run(&plan_ops, origin, async {
                let mut forwards: Vec<Operation> = Vec::new();
                let mut seg_invs: Vec<Operation> = Vec::new();
                let mut page_invs: Vec<Operation> = Vec::new();
                let mut child_invs: Vec<Operation> = Vec::new();
                let mut all_changes: Vec<FieldDelta> = Vec::new();
                for (name, p) in path_ops {
                    let (fwd, inv, ch) = self.dispatch_constituent(name, p, origin).await?;
                    forwards.push(fwd);
                    seg_invs.push(inv);
                    all_changes.extend(ch);
                }
                for (name, p) in page_ops {
                    let (fwd, inv, ch) = self.dispatch_constituent(name, p, origin).await?;
                    forwards.push(fwd);
                    page_invs.push(inv);
                    all_changes.extend(ch);
                }
                for mp in move_params {
                    let (fwd, inv, ch) =
                        self.dispatch_constituent("move_block", mp, origin).await?;
                    forwards.push(fwd);
                    child_invs.push(inv);
                    all_changes.extend(ch);
                }
                let (fwd, marks_inv, ch) =
                    self.dispatch_constituent("set_field", sf, origin).await?;
                forwards.push(fwd);
                all_changes.extend(ch);
                let (fwd, rewrite_inv, ch) = self
                    .dispatch_constituent("rewrite_link_resolution", rw, origin)
                    .await?;
                forwards.push(fwd);
                all_changes.extend(ch);
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>((
                    forwards,
                    seg_invs,
                    page_invs,
                    child_invs,
                    marks_inv,
                    rewrite_inv,
                    all_changes,
                ))
            })
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        // Compose ONE undo entry. Redo re-executes the forward constituents in
        // order. Undo replays the STEPS in reverse: restore inbound links →
        // restore origin marks (drops the link) → re-home children to origin
        // (in FORWARD order, so predecessors land first) → delete P, or restore
        // the empty page → delete the minted hierarchy leaf→root.
        if origin.is_user() {
            let mut inverse_ops: Vec<Operation> = Vec::new();
            inverse_ops.push(rewrite_inv);
            inverse_ops.push(marks_inv);
            inverse_ops.extend(child_invs);
            page_invs.reverse();
            inverse_ops.extend(page_invs);
            seg_invs.reverse();
            inverse_ops.extend(seg_invs);
            // Staleness fingerprint: guard the LITERALLY-restored fields
            // (parent_id, content, marks, resolved link state) and EXCLUDE the
            // derived order key `sort_key`. Structural ops RECOMPUTE it from
            // the live tree rather than restoring the captured value, so its
            // post-undo value is a function of the current sibling set, not the
            // pre-op value — fingerprinting it makes a legitimate undo→redo
            // trip spuriously "stale". (The moved blocks' parent_id — the field
            // that actually defines the re-home — is still fingerprinted, so
            // real external edits are caught.)
            let fp_changes: Vec<FieldDelta> = all_changes
                .iter()
                .filter(|d| d.field != "sort_key")
                .cloned()
                .collect();
            let entry = UndoEntry {
                kind: holon_core::EntryKind::Ops {
                    ops: forwards,
                    inverse_ops,
                },
                origin: OpOrigin::User,
                group_id: 0,
                precondition: Precondition::forward(&fp_changes),
                redo_precondition: Precondition::inverse(&fp_changes),
            };
            // The second forced window: this entry describes state the
            // constituents just wrote, and a competing write landing here would
            // leave it born stale.
            #[cfg(feature = "test-yield")]
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            self.journal_step(entry).await?;
        }

        if let Some(history) = &self.history {
            self.record_history(
                history.as_ref(),
                "block",
                CONVERT_BLOCK_TO_PAGE_OP,
                origin,
                &all_changes,
            )
            .await?;
        }

        Ok(Some(Value::String(plan.page_id)))
    }

    /// One `set_field` constituent of a task-keyword compound, dispatched
    /// straight to the dispatcher (so the compound's admission is never
    /// re-entered) and returning its forward op, its inverse and its field
    /// deltas. `op` names the compound in the failure messages.
    async fn dispatch_task_keyword_constituent(
        &self,
        op: &str,
        params: StorageEntity,
        origin: &OpOrigin,
    ) -> Result<(Operation, Operation, Vec<FieldDelta>)> {
        let block = EntityName::new("block");
        let params = self
            .classify_task_state(&block, "set_field", params)
            .await?;
        let forward = Operation::new(
            block.clone(),
            "set_field",
            "set_field",
            params
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        );
        let result = self
            .dispatch_constituent_op("set_field", params, origin)
            .await
            .map_err(|e| anyhow::anyhow!("{op}: constituent set_field failed: {e}"))?;
        let inverse = match result.undo {
            UndoAction::Undo(inv) => inv,
            UndoAction::DeclaredIrreversible(reason) => bail!(
                "{op}: constituent set_field is irreversible ({reason}) — refusing to ship a \
                 partial-undo gesture"
            ),
            UndoAction::Undeclared => {
                bail!("{op}: constituent set_field returned an Undeclared undo classification")
            }
        };
        Ok((forward, inverse, result.changes))
    }

    /// The guard's view of live state: the block's persisted content and the
    /// keyword of its `task_state`, if any. Fails loud on a missing block —
    /// writing a task keyword onto a row that is not there would write a ghost.
    async fn read_task_keyword_prior_state(
        &self,
        op: &str,
        id: &str,
    ) -> Result<(String, Option<String>)> {
        let block = self
            .stored_block(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("{op}: block {id} does not exist"))?;
        let keyword = task_keyword_of(&block);
        Ok((block.content, keyword))
    }

    /// `params` of a `create` with the parent it leaves out: a block that is
    /// there keeps its own, a new one goes below nothing. A null parent counts
    /// as left out. An engine that cannot read blocks passes a create from a
    /// peer or a file on as it came.
    async fn name_parent(
        &self,
        entity_name: &EntityName,
        op: &str,
        mut params: StorageEntity,
        origin: &OpOrigin,
    ) -> Result<StorageEntity> {
        let arrives_unread = self.write_authority.is_none()
            && planted_faults::fault!(
                "holon::a-synced-create-needs-the-authority",
                matches!(origin, OpOrigin::Sync | OpOrigin::Ingest),
                false
            );
        if entity_name.as_str() != "block"
            || op != "create"
            || arrives_unread
            || params.get("parent_id").is_some_and(|p| !p.is_null())
            || planted_faults::fault!("holon::a-create-may-leave-its-parent-out", false, true)
        {
            return Ok(params);
        }
        let stored = match params.get("id").and_then(|v| v.as_string()) {
            Some(id) => self
                .block_authority(op)?
                // ALLOW(entity_uri_from_raw): the operation's own block id.
                .block(&EntityUri::from_raw(id))
                .await
                .map_err(|e| anyhow::anyhow!("{op}: reading {id}: {e}"))?,
            None => None,
        };
        let stored = planted_faults::fault!("holon::a-re-create-loses-its-parent", stored, None);
        let parent = stored.map_or_else(EntityUri::no_parent, |block| block.parent_id);
        params.insert("parent_id".into(), Value::String(parent.to_string()));
        Ok(params)
    }

    /// `params` with the category the block's own document ring gives the
    /// `task_state` keyword they write. The category is derived here and never
    /// taken from a caller: a `set_field` carries the pair as a
    /// [`holon_api::TaskStateWrite`], a create or update carries
    /// `task_state_category` beside `task_state`. A write already classified
    /// passes through unchanged.
    async fn classify_task_state(
        &self,
        entity_name: &EntityName,
        op_name: &str,
        mut params: StorageEntity,
    ) -> Result<StorageEntity> {
        if entity_name.as_str() != "block" {
            return Ok(params);
        }
        let text = |params: &StorageEntity, key: &str| {
            params
                .get(key)
                .and_then(|v| v.as_string())
                .map(str::to_string)
        };
        match op_name {
            "set_field" if text(&params, "field").as_deref() == Some("task_state") => {
                let Some(Value::String(keyword)) = params.get("value") else {
                    return Ok(params);
                };
                let keyword = keyword.clone();
                let id = text(&params, "id")
                    .ok_or_else(|| anyhow::anyhow!("set_field('task_state') has no `id`"))?;
                let state = self.task_state_in_document(op_name, &id, &keyword).await?;
                params.insert(
                    "value".into(),
                    holon_api::TaskStateWrite::Set(state).to_value(),
                );
            }
            "create" | "update" => {
                let Some(keyword) = text(&params, "task_state") else {
                    return Ok(params);
                };
                // A create with no parent lands at the root, which no
                // document holds: org's own keywords classify it.
                let anchor = if op_name == "create" {
                    "parent_id"
                } else {
                    "id"
                };
                let state = match text(&params, anchor) {
                    Some(anchor) => {
                        self.task_state_in_document(op_name, &anchor, &keyword)
                            .await?
                    }
                    None if op_name == "create" => {
                        holon_api::TaskState::from_keyword_with_done_list(
                            &keyword,
                            holon_org_format::TaskKeywordVocabulary::default().done_keywords(),
                        )
                    }
                    None => bail!("update writing `task_state` has no `id`"),
                };
                params.insert(
                    "task_state_category".into(),
                    Value::String(state.category.as_str().to_string()),
                );
            }
            _ => {}
        }
        Ok(params)
    }

    /// `keyword` as the `#+TODO:` ring of the document holding `block`
    /// classifies it (see [`state_in_ring`]).
    async fn task_state_in_document(
        &self,
        op: &str,
        block: &str,
        keyword: &str,
    ) -> Result<holon_api::TaskState> {
        let (document, ring) = self.document_ring(op, block).await?;
        state_in_ring(op, block, keyword, document.as_ref(), &ring)
    }

    /// The block at the root of the subtree `op` hands to another document or
    /// re-rings, after refusing it by name when a task block of that subtree
    /// carries a keyword its prospective ring does not declare. `None` when
    /// the write leaves every block's ring as it is.
    async fn rehomed_root(
        &self,
        entity_name: &EntityName,
        op: &str,
        params: &StorageEntity,
        below_nothing: BelowNothing,
    ) -> Result<Option<EntityUri>> {
        if entity_name.as_str() != "block" {
            return Ok(None);
        }
        let text = |key: &str| params.get(key).and_then(|v| v.as_string());
        let change = match op {
            "create"
                if planted_faults::fault!("holon::a-create-skips-the-root-door", true, false) =>
            {
                if self.creates_own_place(params, below_nothing)? {
                    return Ok(None);
                }
                // ALLOW(entity_uri_from_raw): the operation's own `parent_id`.
                let parent = text("parent_id").map(EntityUri::from_raw);
                if parent.is_none_or(|p| p.is_no_parent()) {
                    self.refuse_new_line_below_nothing(params, below_nothing)
                        .await?;
                }
                return Ok(None);
            }
            "move_block" => text("parent_id").map(|p| DocumentChange::Parent(p.to_string())),
            "move_to_position"
                if planted_faults::fault!(
                    "holon::a-move-to-position-skips-the-door",
                    true,
                    false
                ) =>
            {
                text("parent_id").map(|p| DocumentChange::Parent(p.to_string()))
            }
            "indent" => Some(DocumentChange::Indent),
            "outdent" => Some(DocumentChange::Outdent),
            "add_tag" | "remove_tag" if text("tag") == Some(holon_api::PAGE_TAG) => {
                Some(DocumentChange::Page(op == "add_tag"))
            }
            "set_field" => match text("field") {
                Some(field) => params
                    .get("value")
                    .map(|value| DocumentChange::of_field(field, value))
                    .transpose()?
                    .flatten(),
                None => None,
            },
            "update" => {
                let mut changes = DocumentChange::FIELDS
                    .iter()
                    .filter_map(|field| params.get(*field).map(|v| (*field, v)));
                match (changes.next(), changes.next()) {
                    (None, _) => None,
                    (Some((field, value)), None) => DocumentChange::of_field(field, value)?,
                    (Some(_), Some(_)) => bail!(
                        "update: writes more than one of {:?} at once; send them as separate \
                         writes so each re-homing is judged on its own",
                        DocumentChange::FIELDS
                    ),
                }
            }
            _ => None,
        };
        let Some(change) = change else {
            return Ok(None);
        };
        let id = text("id").ok_or_else(|| anyhow::anyhow!("{op}: no `id` param"))?;
        let authority = self.block_authority(op)?;
        // ALLOW(entity_uri_from_raw): `id` is the operation's own block id.
        let root = EntityUri::from_raw(id);
        let Some(stored) = authority
            .block(&root)
            .await
            .map_err(|e| anyhow::anyhow!("{op}: reading {root}: {e}"))?
        else {
            return Ok(None);
        };
        let is_page = stored.is_page();
        if let DocumentChange::Parent(parent) = &change
            // ALLOW(entity_uri_from_raw): the operation's own `parent_id` param.
            && EntityUri::from_raw(parent).is_no_parent()
            && planted_faults::fault!("holon::the-door-refuses-pages-too", !is_page, true)
        {
            below_nothing.judge(op, &stored.content, root.as_str())?;
        }
        let parent = stored.parent_id.clone();
        let destination = match change {
            DocumentChange::Parent(parent) if !is_page => {
                // ALLOW(entity_uri_from_raw): the operation's own `parent_id`
                // param.
                Some(EntityUri::from_raw(&parent))
            }
            DocumentChange::Indent if !is_page => {
                let siblings = authority
                    .children(&parent)
                    .await
                    .map_err(|e| anyhow::anyhow!("{op}: reading the siblings of {root}: {e}"))?;
                siblings
                    .iter()
                    .position(|s| *s == root)
                    .and_then(|i| i.checked_sub(1))
                    .map(|i| siblings[i].clone())
            }
            DocumentChange::Outdent if !is_page => authority
                .block(&parent)
                .await
                .map_err(|e| anyhow::anyhow!("{op}: reading {parent}: {e}"))?
                .map(|p| p.parent_id),
            DocumentChange::Page(becomes_page) if becomes_page != is_page => {
                if becomes_page {
                    let ring = holon_org_format::TaskKeywordVocabulary::from_declared(
                        stored.todo_keywords(),
                    );
                    self.refuse_undeclared_keywords(op, &root, Some(&root), &ring)
                        .await?;
                    return Ok(Some(root));
                }
                Some(parent)
            }
            DocumentChange::Ring(declared) if is_page => {
                let mut edited = stored.clone();
                match declared {
                    Some(value) => {
                        edited.set_property(holon_org_format::org_props::TODO_KEYWORDS, value)
                    }
                    None => {
                        edited
                            .properties
                            .remove(holon_org_format::org_props::TODO_KEYWORDS);
                    }
                }
                let ring =
                    holon_org_format::TaskKeywordVocabulary::from_declared(edited.todo_keywords());
                self.refuse_undeclared_keywords(op, &root, Some(&root), &ring)
                    .await?;
                return Ok(Some(root));
            }
            _ => None,
        };
        let Some(destination) = destination else {
            return Ok(None);
        };
        let (document, ring) = self.document_ring(op, destination.as_str()).await?;
        if self.document_ring(op, root.as_str()).await? == (document.clone(), ring.clone()) {
            return Ok(None);
        }
        self.refuse_undeclared_keywords(op, &root, document.as_ref(), &ring)
            .await?;
        Ok(Some(root))
    }

    /// Whether a `create` carries the id of one of Holon's own places; an
    /// error when neither Holon nor a sync merge creates it.
    fn creates_own_place(
        &self,
        params: &StorageEntity,
        below_nothing: BelowNothing,
    ) -> Result<bool> {
        let Some(id) = params
            .get("id")
            .and_then(|v| v.as_string())
            // ALLOW(entity_uri_from_raw): the operation's own block id.
            .map(EntityUri::from_raw)
            .filter(holon_api::own_places::is_own_place)
        else {
            return Ok(false);
        };
        let refused = planted_faults::fault!(
            "holon::a-command-creates-holons-own-place",
            below_nothing == BelowNothing::Refused,
            false
        );
        if refused {
            bail!(
                "create: the id {id} belongs to one of Holon's own places, which Holon alone \
                 creates; give the new block another id."
            );
        }
        Ok(true)
    }

    /// [`BelowNothing::judge`] for a `create` below nothing. A create without
    /// `tags` keeps those of the block that holds its id already.
    async fn refuse_new_line_below_nothing(
        &self,
        params: &StorageEntity,
        below_nothing: BelowNothing,
    ) -> Result<()> {
        if below_nothing == BelowNothing::StoodThere {
            return Ok(());
        }
        let op = "create";
        let text = |key: &str| params.get(key).and_then(|v| v.as_string());
        let id = text("id");
        let is_page = match (params.get("tags"), id) {
            (Some(tags), _) => matches!(
                DocumentChange::of_field("tags", tags)?,
                Some(DocumentChange::Page(true))
            ),
            (None, Some(id)) => self
                .block_authority(op)?
                // ALLOW(entity_uri_from_raw): the operation's own block id.
                .block(&EntityUri::from_raw(id))
                .await
                .map_err(|e| anyhow::anyhow!("{op}: reading {id}: {e}"))?
                .is_some_and(|stored| stored.is_page()),
            (None, None) => false,
        };
        if is_page {
            return Ok(());
        }
        below_nothing.judge(
            op,
            text("content").unwrap_or(""),
            id.unwrap_or("a new block"),
        )
    }

    /// Refuse, naming every offender, when a task block the write hands to
    /// `document` carries a keyword `ring` does not declare. Blocks under a
    /// page inside the subtree stay in that page's document and are not judged.
    async fn refuse_undeclared_keywords(
        &self,
        op: &str,
        root: &EntityUri,
        document: Option<&EntityUri>,
        ring: &holon_org_format::TaskKeywordVocabulary,
    ) -> Result<()> {
        let blocks = self
            .block_authority(op)?
            .subtree(root)
            .await
            .map_err(|e| anyhow::anyhow!("{op}: reading the subtree of {root}: {e}"))?
            .ok_or_else(|| anyhow::anyhow!("{op}: block {root} is not in the store"))?;
        let mut elsewhere: HashSet<EntityUri> = HashSet::new();
        let mut refusals = Vec::new();
        for stored in &blocks {
            let block = &stored;
            if block.id != *root && (block.is_page() || elsewhere.contains(&block.parent_id)) {
                elsewhere.insert(block.id.clone());
                continue;
            }
            if let Some(keyword) = stored_keyword(block)
                && let Err(refusal) = state_in_ring(op, block.id.as_str(), &keyword, document, ring)
            {
                refusals.push(format!("{refusal:#}"));
            }
        }
        if !refusals.is_empty() {
            bail!("{}", refusals.join("; "));
        }
        Ok(())
    }

    /// [`Self::refuse_undeclared_keywords`] for a move of `root` into
    /// `document`; a page keeps its own document wherever it moves.
    async fn refuse_move_into(
        &self,
        op: &str,
        root: &EntityUri,
        document: Option<&EntityUri>,
        ring: &holon_org_format::TaskKeywordVocabulary,
    ) -> Result<()> {
        if self.page_block(op, root).await?.is_some() {
            return Ok(());
        }
        self.refuse_undeclared_keywords(op, root, document, ring)
            .await
    }

    /// `id` when it is a page, else `None`. Fails loud on a missing block.
    async fn page_block(&self, op: &str, id: &EntityUri) -> Result<Option<holon_api::Block>> {
        let stored = self
            .block_authority(op)?
            .block(id)
            .await
            .map_err(|e| anyhow::anyhow!("{op}: reading {id}: {e}"))?
            .ok_or_else(|| anyhow::anyhow!("{op}: block {id} is not in the store"))?;
        Ok(stored.is_page().then_some(stored))
    }

    /// The document `id` belongs to as a child of a block of `parent`.
    async fn document_as_child(
        &self,
        op: &str,
        id: EntityUri,
        parent: &(Option<EntityUri>, holon_org_format::TaskKeywordVocabulary),
    ) -> Result<(Option<EntityUri>, holon_org_format::TaskKeywordVocabulary)> {
        Ok(match self.page_block(op, &id).await? {
            Some(page) => (
                Some(id),
                holon_org_format::TaskKeywordVocabulary::from_declared(page.todo_keywords()),
            ),
            None => parent.clone(),
        })
    }

    /// Refuse a merge before its first write when one of its constituents
    /// would be refused by [`Self::rehomed_root`]. Judges the constituents in
    /// dispatch order, each against the tree it will meet; a block a
    /// constituent deletes is still judged, so this can only be stricter.
    async fn refuse_merge_rehomes(
        &self,
        plan: &crate::core::merge_blocks_plan::MergeBlocksPlan,
    ) -> Result<()> {
        use holon_org_format::TaskKeywordVocabulary;

        let op = MERGE_BLOCKS_OP;
        // ALLOW(entity_uri_from_raw): ids the merge planner read from the
        // store.
        let uri = |id: &str| EntityUri::from_raw(id);
        let canonical = uri(&plan.canonical_id);
        let (canonical_document, canonical_ring) =
            self.document_ring(op, canonical.as_str()).await?;

        let Some(stored) = self
            .block_authority(op)?
            .block(&canonical)
            .await
            .map_err(|e| anyhow::anyhow!("{op}: reading {canonical}: {e}"))?
        else {
            bail!("{op}: canonical {canonical} is not in the store");
        };
        let becomes_page =
            !stored.is_page() && plan.union_tags.iter().any(|t| t == holon_api::PAGE_TAG);
        let adopted_ring = plan
            .adopted_properties
            .iter()
            .find(|(key, _)| key == holon_org_format::org_props::TODO_KEYWORDS)
            .filter(|_| becomes_page || stored.is_page())
            .map(|(_, declared)| {
                let mut adopting = stored.clone();
                adopting.set_property(holon_org_format::org_props::TODO_KEYWORDS, declared.clone());
                TaskKeywordVocabulary::from_declared(adopting.todo_keywords())
            });
        // The adopted ring arrives after the moves, and undo removes it before
        // moving the blocks back, so it cannot admit a moved keyword.
        let before_adoption = |refusal: anyhow::Error| match &adopted_ring {
            Some(ring) => anyhow::anyhow!(
                "{refusal:#}; {canonical} adopts the ring {} | {} in this merge only after it \
                 moves the duplicate's blocks, so they are judged by its current ring",
                ring.active_keywords().join(" "),
                ring.done_keywords().join(" ")
            ),
            None => refusal,
        };

        let moved: Vec<EntityUri> = plan
            .merged_children
            .iter()
            .skip(plan.canonical_child_count as usize)
            .map(|c| uri(&c.id))
            .collect();
        for child in &moved {
            if self.document_ring(op, child.as_str()).await?
                != (canonical_document.clone(), canonical_ring.clone())
            {
                self.refuse_move_into(op, child, canonical_document.as_ref(), &canonical_ring)
                    .await
                    .map_err(before_adoption)?;
            }
        }

        // Keeper and losers are the canonical's children by the time the
        // dedupe runs.
        let under_canonical = (canonical_document.clone(), canonical_ring.clone());
        let mut from_pages: Vec<EntityUri> = Vec::new();
        for group in &plan.dedupe_groups {
            let (keeper_document, keeper_ring) = self
                .document_as_child(op, uri(&group.keeper), &under_canonical)
                .await?;
            for loser in &group.losers {
                let (loser_document, _) = self
                    .document_as_child(op, uri(&loser.id), &under_canonical)
                    .await?;
                if loser_document == keeper_document {
                    continue;
                }
                for orphan in &loser.children {
                    self.refuse_move_into(op, &uri(orphan), keeper_document.as_ref(), &keeper_ring)
                        .await
                        .map_err(before_adoption)?;
                    if keeper_document == canonical_document {
                        from_pages.push(uri(orphan));
                    }
                }
            }
        }

        let mut rings = Vec::new();
        if becomes_page {
            rings.push(TaskKeywordVocabulary::from_declared(stored.todo_keywords()));
        }
        rings.extend(adopted_ring);
        for ring in &rings {
            self.refuse_undeclared_keywords(op, &canonical, Some(&canonical), ring)
                .await?;
            for root in moved.iter().chain(&from_pages) {
                self.refuse_move_into(op, root, Some(&canonical), ring)
                    .await?;
            }
        }
        Ok(())
    }

    /// Claim, before `op_name` runs, the tagged blocks its follow-up writes
    /// can shape: the categories [`Self::recategorize`] re-derives below
    /// `rehomed`, and the keyword repair [`Self::converge_after_write`] makes
    /// of a text the provider computes. Those writes are known only after the
    /// op landed, and a claim refused then would leave it landed in part.
    async fn claim_follow_ups(
        &self,
        entity_name: &EntityName,
        op_name: &str,
        params: &StorageEntity,
        rehomed: Option<&EntityUri>,
        origin: &OpOrigin,
    ) -> Result<()> {
        if entity_name.as_str() != "block" {
            return Ok(());
        }
        let targets = match op_name {
            "split_block" | "join_block" => {
                let id = params
                    .get("id")
                    .and_then(|v| v.as_string())
                    .ok_or_else(|| anyhow::anyhow!("{op_name}: no `id` param"))?;
                // ALLOW(entity_uri_from_raw): the operation's own block id.
                vec![EntityUri::from_raw(id)]
            }
            _ => Vec::new(),
        };
        let subtrees: Vec<EntityUri> = rehomed.into_iter().cloned().collect();
        if targets.is_empty() && subtrees.is_empty() {
            return Ok(());
        }
        self.dispatcher
            .claim_neighbourhood(op_name, &targets, &subtrees, origin)
            .await
            .map_err(|e| {
                anyhow::anyhow!("Operation '{op_name}' on entity '{entity_name}' failed: {e}")
            })
    }

    /// Re-derive the stored `task_state_category` of every task block at or
    /// below `root` from its document's ring, read from the write authority.
    /// The category is derived data, so the write takes no undo step: every
    /// path that moves a block or edits a ring runs this, undo and redo
    /// included. Rings are read once per document: a block takes its parent's
    /// document unless it is a page itself.
    async fn recategorize(&self, root: &EntityUri) -> Result<()> {
        let op = "recategorize";
        let Some(blocks) = self
            .block_authority(op)?
            .subtree(root)
            .await
            .map_err(|e| anyhow::anyhow!("reading the subtree of {root}: {e}"))?
        else {
            return Ok(());
        };
        let block_entity = EntityName::new("block");
        let mut rings: HashMap<
            EntityUri,
            (
                Option<EntityUri>,
                Arc<holon_org_format::TaskKeywordVocabulary>,
            ),
        > = HashMap::new();
        for stored in blocks {
            let block = &stored;
            let (document, ring) = if block.is_page() {
                (
                    Some(block.id.clone()),
                    Arc::new(holon_org_format::TaskKeywordVocabulary::from_declared(
                        block.todo_keywords(),
                    )),
                )
            } else if let Some(inherited) = rings.get(&block.parent_id) {
                inherited.clone()
            } else {
                let (document, ring) = self.document_ring(op, block.id.as_str()).await?;
                (document, Arc::new(ring))
            };
            rings.insert(block.id.clone(), (document.clone(), ring.clone()));
            let Some(keyword) = stored_keyword(block) else {
                continue;
            };
            let want = state_in_ring(op, block.id.as_str(), &keyword, document.as_ref(), &ring)?;
            let stored_category = block
                .properties
                .get("task_state_category")
                .and_then(|v| v.as_string());
            if stored_category == Some(want.category.as_str()) {
                continue;
            }
            let mut params = StorageEntity::new();
            params.insert("id".into(), Value::String(block.id.as_str().to_string()));
            params.insert("field".into(), Value::String("task_state".into()));
            params.insert(
                "value".into(),
                holon_api::TaskStateWrite::Set(want).to_value(),
            );
            self.dispatcher
                .execute_operation(&block_entity, "set_field", params)
                .await
                .map_err(|e| anyhow::anyhow!("re-deriving the category of {}: {e}", block.id))?;
        }
        Ok(())
    }

    fn block_authority(&self, op: &str) -> Result<&Arc<dyn holon_core::WriteAuthorityReads>> {
        self.write_authority.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "{op}: this engine has no block write authority, so it cannot know a document's \
                 #+TODO: ring; a composition that writes blocks must wire one"
            )
        })
    }

    async fn document_vocabulary(
        &self,
        op: &str,
        id: &str,
    ) -> Result<holon_org_format::TaskKeywordVocabulary> {
        Ok(self.document_ring(op, id).await?.1)
    }

    /// The document holding `id` and its `#+TODO:` ring, read from the write
    /// authority: a write right after a move must see the move, which a
    /// lagging projection does not hold yet. `None` when no document holds
    /// `id`, which then takes org's defaults.
    async fn document_ring(
        &self,
        op: &str,
        id: &str,
    ) -> Result<(Option<EntityUri>, holon_org_format::TaskKeywordVocabulary)> {
        Ok(match self.document_page(op, id).await? {
            Some(page) => (
                Some(page.id.clone()),
                holon_org_format::TaskKeywordVocabulary::from_declared(page.todo_keywords()),
            ),
            None => (None, holon_org_format::TaskKeywordVocabulary::default()),
        })
    }

    /// The page of the document holding `id`; `None` when no document holds it.
    async fn document_page(&self, op: &str, id: &str) -> Result<Option<holon_api::Block>> {
        // ALLOW(entity_uri_from_raw): `id` is an operation's own block id.
        let uri = EntityUri::from_raw(id);
        let owner = self
            .block_authority(op)?
            .owning_page(&uri)
            .await
            .map_err(|e| anyhow::anyhow!("{op}: reading the document holding {id}: {e}"))?;
        match owner {
            holon_core::OwningPage::Page(page) => Ok(Some(*page)),
            holon_core::OwningPage::NoOwner | holon_core::OwningPage::Absent => Ok(None),
            holon_core::OwningPage::Broken(why) => {
                bail!("{op}: the document holding {id} cannot be resolved: {why:?}")
            }
        }
    }

    /// The block's stored `task_state` keyword, or `None` when it carries none
    /// — or when the row is not there yet (a `create` converges on its own
    /// params). Unlike [`Self::read_task_keyword_prior_state`] this tolerates a
    /// missing row, because it runs on writes that mint one. Read from the
    /// write authority: a keystroke must see the previous keystroke's demotion,
    /// which a lagging projection does not hold yet.
    async fn stored_task_keyword(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .stored_block(id)
            .await?
            .as_ref()
            .and_then(task_keyword_of))
    }

    /// The block as the write authority holds it now.
    async fn stored_block(&self, id: &str) -> Result<Option<holon_api::Block>> {
        let authority = self.write_authority.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "reading block {id}'s task keyword needs the block write authority, which this \
                 engine was built without"
            )
        })?;
        // ALLOW(entity_uri_from_raw): `id` is the operation's own `id` param.
        let uri = holon_api::EntityUri::from_raw(id);
        authority
            .block(&uri)
            .await
            .map_err(|e| anyhow::anyhow!("task-keyword convergence: reading {id}: {e}"))
    }

    /// The vault format's illegal-state rule: a block that carries no task
    /// state and whose content is keyword-headed in its OWN document's
    /// vocabulary is not representable — org reads exactly those bytes back as
    /// a task, so the store would hold a reading the file disagrees with.
    /// Returns the task the content already IS.
    ///
    /// The vocabulary-free shape gate runs first, so an ordinary content write
    /// costs no document read at all; a format provider that declares no
    /// keywords converges nothing.
    async fn keyword_convergence(
        &self,
        id: &str,
        ring_of: &str,
        content: &str,
        params: &StorageEntity,
    ) -> Result<Option<holon_org_format::Promotion>> {
        if params.contains_key("task_state") || !holon_org_format::could_converge(content) {
            return Ok(None);
        }
        let stored = self.stored_block(id).await?;
        if stored.as_ref().and_then(task_keyword_of).is_some()
            || !text_has_markup(content, params, stored.as_ref())
                .map_err(|e| anyhow::anyhow!("{e}"))?
        {
            return Ok(None);
        }
        let vocabulary = self
            .document_vocabulary(CONVERGE_TASK_KEYWORD_OP, ring_of)
            .await?;
        if self.reader.is_none() && holon_org_format::keyword_headed(content, &vocabulary).is_some()
        {
            tracing::warn!(
                block = %id,
                "content is keyword-headed but this engine has no live-state reader, so the block \
                 cannot be proven untasked; leaving the unconverged state"
            );
            return Ok(None);
        }
        Ok(holon_org_format::converge_keyword_headed(
            content,
            &vocabulary,
        ))
    }

    /// The content value a block write would land. `None` for writes that set
    /// no content.
    fn intended_content<'a>(op_name: &str, params: &'a StorageEntity) -> Option<&'a str> {
        match op_name {
            "set_field" => (params.get("field").and_then(|v| v.as_string()) == Some("content"))
                .then(|| {
                    params
                        .get("value")
                        .and_then(|v| v.as_string())
                        .unwrap_or("")
                }),
            "create" | "update" => params.get("content").and_then(|v| v.as_string()),
            _ => None,
        }
    }

    /// Refuse a write that would turn a page into a line by a tag list that
    /// leaves `Page` out, or a `remove_tag` of `Page` on a page below nothing.
    /// A list from a file or another device already stands there, so it is not
    /// judged.
    async fn refuse_lost_page_mark(
        &self,
        entity_name: &EntityName,
        op_name: &str,
        params: &StorageEntity,
        origin: &OpOrigin,
    ) -> Result<()> {
        if entity_name.as_str() != "block" || matches!(origin, OpOrigin::Ingest | OpOrigin::Sync) {
            return Ok(());
        }
        let text = |key: &str| params.get(key).and_then(|v| v.as_string());
        let list = match op_name {
            "set_field" if text("field") == Some("tags") => params.get("value"),
            "create" | "update" => params.get("tags"),
            _ => None,
        };
        let list_without_page = match list {
            Some(list) => matches!(
                DocumentChange::of_field("tags", list)?,
                Some(DocumentChange::Page(false))
            ),
            None => false,
        };
        let list_without_page = planted_faults::fault!(
            "holon::a-list-without-page-passes",
            list_without_page,
            false
        );
        let removes_mark = op_name == "remove_tag" && text("tag") == Some(holon_api::PAGE_TAG);
        // A `create` without an id makes a new block.
        let Some(id) = text("id").filter(|_| list_without_page || removes_mark) else {
            return Ok(());
        };
        // ALLOW(entity_uri_from_raw): `id` is the operation's own block id.
        let uri = EntityUri::from_raw(id);
        let stored = self
            .block_authority(op_name)?
            .block(&uri)
            .await
            .map_err(|e| anyhow::anyhow!("{op_name}: reading {id}: {e}"))?;
        let Some(page) = stored.filter(|block| block.is_page()) else {
            return Ok(());
        };
        let below_nothing = page.parent_id.is_no_parent();
        if list_without_page {
            let way_out = if below_nothing {
                ""
            } else {
                ", or use remove_tag to make it a line"
            };
            bail!(
                "{} is a page; keep 'Page' in its tags{way_out}.",
                page.content
            );
        }
        if below_nothing {
            bail!(
                "{} is a page below nothing, and a line needs a page above it; move it below \
                 another page first, then use remove_tag to make it a line.",
                page.content
            );
        }
        Ok(())
    }

    /// Refuse a write that would give a block the `?` keyword over empty
    /// content: org reads `* ?` back as the title `?`, so no file can hold it.
    async fn refuse_empty_question(
        &self,
        entity_name: &EntityName,
        op_name: &str,
        params: &StorageEntity,
    ) -> Result<()> {
        let param = |key: &str| params.get(key).and_then(|v| v.as_string());
        if entity_name.as_str() != "block" {
            return Ok(());
        }
        let (keyword, content) = match op_name {
            "set_field" if param("field") == Some("task_state") => (param("value"), None),
            "create" | "update" => (param("task_state"), param("content")),
            _ => return Ok(()),
        };
        if keyword != Some(holon_org_format::QUESTION_KEYWORD) {
            return Ok(());
        }
        let id = param("id").ok_or_else(|| {
            anyhow::anyhow!("{op_name}: a `?` task_state write names no block id")
        })?;
        let content = match (content, op_name) {
            (Some(content), _) => content.to_string(),
            (None, "create") => String::new(),
            (None, _) => self.read_task_keyword_prior_state(op_name, id).await?.0,
        };
        if holon_org_format::asks_nothing(holon_org_format::QUESTION_KEYWORD, &content) {
            bail!(
                "{op_name}: refusing task_state `?` on block {id}: its content {content:?} asks \
                 nothing, and a question needs text"
            );
        }
        Ok(())
    }

    /// Refuse a block write that names a property under a key an org drawer
    /// cannot hold, or gives a block an id an org `:ID:` line cannot carry.
    /// The renderer would leave such a key, or such an id, out of the file.
    /// A block's properties may render as a headline drawer or as source
    /// header arguments; the headline drawer's key rule is the stricter one.
    fn refuse_undrawable_property_key(
        entity_name: &EntityName,
        op_name: &str,
        params: &StorageEntity,
    ) -> Result<()> {
        if entity_name.as_str() != "block" {
            return Ok(());
        }
        let written: Vec<(&str, &Value)> = match op_name {
            "set_field" => match (
                params.get("field").and_then(|v| v.as_string()),
                params.get("value"),
            ) {
                (Some(field), Some(value)) => vec![(field, value)],
                _ => return Ok(()),
            },
            "create" | "update" => params.iter().map(|(k, v)| (k.as_ref(), v)).collect(),
            _ => return Ok(()),
        };
        let id = params.get("id").and_then(|v| v.as_string());
        if let (Some(id), "create") = (id, op_name) {
            let Some(bare) = EntityUri::schemed(id)
                .filter(EntityUri::is_block)
                .and_then(|_| id.strip_prefix("block:"))
            else {
                bail!("create: refusing block id {id:?}: a created block's id is a `block:` URI");
            };
            if let Err(e) = holon_org_format::DrawerId::parse(bare) {
                bail!("create: refusing block id {id:?}: {e}");
            }
        }
        let block = id.unwrap_or("<no id>");
        for (field, value) in written {
            let file_drawer = field == holon_org_format::org_props::FILE_PROPERTIES;
            let carrier = if file_drawer {
                holon_org_format::ValueCarrier::FileDrawer
            } else {
                holon_org_format::ValueCarrier::HeadlineDrawer
            };
            let headline_bag =
                ["properties", holon_org_format::org_props::ORG_PROPERTIES].contains(&field);
            for (key, value) in Self::drawer_entries(field, value)? {
                let names_the_id = key == "ID" || (file_drawer && key.eq_ignore_ascii_case("ID"));
                if !names_the_id {
                    if let Err(e) = carrier.key(&key) {
                        bail!("{op_name}: refusing a property of block {block} via `{field}`: {e}");
                    }
                    if !file_drawer && Self::reads_back_as_a_typed_field(&key, headline_bag) {
                        bail!(
                            "{op_name}: refusing property key {key:?} of block {block} via \
                             `{field}`: the org parser reads that drawer key back as the block's \
                             typed field (an edge or a storage column), not as a property"
                        );
                    }
                    continue;
                }
                let Some(text) = value.as_str() else {
                    bail!(
                        "{op_name}: refusing `{key}` of block {block} via `{field}`: an id is \
                         text, got {value}"
                    );
                };
                // An empty `:ID:` in the file drawer is authored text, not an
                // identity.
                if file_drawer && text.is_empty() {
                    continue;
                }
                if let Err(e) = holon_org_format::DrawerId::parse(text) {
                    bail!("{op_name}: refusing `{key}` of block {block} via `{field}`: {e}");
                }
            }
        }
        Ok(())
    }

    /// Whether a headline drawer key reads back as a typed block field, as the
    /// org ingest decides it ([`holon_org_format::TypedDrawerKey`]), or as a
    /// storage column. A flat write naming an edge column, and `priority`,
    /// which the store keeps in the properties bag, are that field's own write.
    fn reads_back_as_a_typed_field(key: &str, in_properties_bag: bool) -> bool {
        use holon_org_format::TypedDrawerKey;
        match TypedDrawerKey::parse(key) {
            None => in_properties_bag && holon_api::schema::is_block_column(key),
            Some(TypedDrawerKey::Priority) => key != holon_org_format::org_props::PRIORITY,
            Some(TypedDrawerKey::Dependency | TypedDrawerKey::Edge(_)) => {
                in_properties_bag || !holon_api::EdgeField::is_edge_column(key)
            }
            Some(_) => true,
        }
    }

    /// The `(key, value)` entries `field = value` puts into an org drawer.
    /// The property bag and the drawer carriers hold one per entry.
    fn drawer_entries(field: &str, value: &Value) -> Result<Vec<(String, serde_json::Value)>> {
        use anyhow::Context;
        use holon_org_format::org_props;
        // A removal writes no drawer entry.
        if (field.starts_with('_') && field != org_props::FILE_PROPERTIES) || value.is_removed() {
            return Ok(Vec::new());
        }
        if [
            "properties",
            org_props::ORG_PROPERTIES,
            org_props::FILE_PROPERTIES,
        ]
        .contains(&field)
        {
            let object: serde_json::Map<String, serde_json::Value> = match value {
                Value::Object(_) => match value
                    .clone()
                    .try_into_json()
                    .with_context(|| format!("`{field}` is not a JSON object"))?
                {
                    serde_json::Value::Object(map) => map,
                    other => unreachable!("an Object converts to a JSON object, got {other}"),
                },
                Value::String(json) | Value::Json(json) => serde_json::from_str(json)
                    .with_context(|| format!("`{field}` is not a JSON object: {json:?}"))?,
                other => bail!("`{field}` must be an object or a JSON object, got {other:?}"),
            };
            return Ok(object
                .into_iter()
                .filter(|(k, _)| !k.starts_with('_'))
                .collect());
        }
        let is_property = matches!(
            holon_api::BlockWriteField::parse(field),
            Ok(holon_api::BlockWriteField::Property(_))
        );
        Ok(if is_property {
            let value = value
                .clone()
                .try_into_json()
                .with_context(|| format!("property `{field}` is not a value"))?;
            vec![(field.to_string(), value)]
        } else {
            Vec::new()
        })
    }

    /// Whether a content write left block `id` a `?` question with no text,
    /// which the same gesture then demotes.
    async fn leaves_empty_question(&self, id: &str, content: &str) -> Result<bool> {
        if !holon_org_format::asks_nothing(holon_org_format::QUESTION_KEYWORD, content) {
            return Ok(false);
        }
        Ok(self.stored_task_keyword(id).await?.as_deref()
            == Some(holon_org_format::QUESTION_KEYWORD))
    }

    /// Rewrite a block write that would land the illegal state into the task it
    /// already is, BEFORE it reaches the store. Pre-rewriting rather than
    /// repairing afterwards is what keeps the unconverged content from ever
    /// being observable — and keeps the editor's `write_seq` matched to exactly
    /// one content write, so its echo discriminator still recognises its own
    /// keystroke.
    async fn converge_block_write(
        &self,
        entity_name: &EntityName,
        op_name: &str,
        mut params: StorageEntity,
    ) -> Result<(StorageEntity, Option<(String, holon_org_format::Promotion)>)> {
        if entity_name.as_str() != "block" {
            return Ok((params, None));
        }
        let Some(id) = params
            .get("id")
            .and_then(|v| v.as_string())
            .map(str::to_string)
        else {
            return Ok((params, None));
        };
        let Some(content) = Self::intended_content(op_name, &params) else {
            return Ok((params, None));
        };
        let content = content.to_string();
        // A created block is not in the store yet: its parent's document
        // holds it.
        let ring_of = match op_name {
            "create" => params
                .get("parent_id")
                .and_then(|v| v.as_string())
                .map_or_else(|| id.clone(), str::to_string),
            _ => id.clone(),
        };
        let Some(promotion) = self
            .keyword_convergence(&id, &ring_of, &content, &params)
            .await?
        else {
            return Ok((params, None));
        };
        let field = if op_name == "set_field" {
            "value"
        } else {
            "content"
        };
        params.insert(Arc::from(field), Value::String(promotion.stripped.clone()));
        Ok((params, Some((id, promotion))))
    }

    /// Converge every block whose content a write LEFT keyword-headed. The
    /// pre-rewrite above covers writes that name their content; this covers the
    /// ones that compute it inside the provider (`split_block`, the merge
    /// family), which surface only as field deltas.
    async fn converge_after_write(
        &self,
        entity_name: &EntityName,
        changes: &[FieldDelta],
        origin: &OpOrigin,
    ) -> Result<(Vec<Operation>, Vec<Operation>, Vec<FieldDelta>)> {
        let mut forwards = Vec::new();
        let mut inverses = Vec::new();
        let mut extra_changes = Vec::new();
        if entity_name.as_str() != "block" {
            return Ok((forwards, inverses, extra_changes));
        }
        for delta in changes {
            if delta.field != "content" {
                continue;
            }
            let Some(content) = delta.new_value.as_string() else {
                continue;
            };
            let written = |field: &str| {
                changes
                    .iter()
                    .rfind(|d| d.entity_id == delta.entity_id && d.field == field)
            };
            let mut task_state = None;
            let writes = match self
                .keyword_convergence(
                    &delta.entity_id,
                    &delta.entity_id,
                    content,
                    &StorageEntity::new(),
                )
                .await?
            {
                Some(promotion) => {
                    let marks = written("marks").and_then(|d| Some((d, d.new_value.as_string()?)));
                    let stripped = match marks {
                        Some((marks, json)) => {
                            let kept = holon_api::split_content_marks(
                                content,
                                &holon_api::marks_from_json(json)?,
                                promotion.consumed_prefix,
                            )
                            .right
                            .marks;
                            extra_changes.push(FieldDelta {
                                new_value: match kept.as_slice() {
                                    [] => Value::Null,
                                    kept => holon_api::marks_to_json(kept).into(),
                                },
                                ..marks.clone()
                            });
                            holon_core::rich_content_value(&promotion.stripped, &kept)
                        }
                        None => promotion.stripped.into(),
                    };
                    task_state = Some(promotion.keyword.clone());
                    vec![
                        ("content", stripped),
                        ("task_state", promotion.keyword.keyword.into()),
                    ]
                }
                // An empty question is not a question.
                None if self
                    .leaves_empty_question(&delta.entity_id, content)
                    .await? =>
                {
                    vec![("task_state", String::new().into())]
                }
                None => continue,
            };
            for (field, value) in writes {
                let mut p = StorageEntity::new();
                p.insert("id".into(), Value::String(delta.entity_id.clone()));
                p.insert("field".into(), Value::String(field.to_string()));
                p.insert("value".into(), value);
                let (fwd, inv, ch) = self
                    .dispatch_task_keyword_constituent(CONVERGE_TASK_KEYWORD_OP, p, origin)
                    .await?;
                forwards.push(fwd);
                // Leaf-first: undo drops the task state before restoring the
                // text it was derived from.
                inverses.insert(0, inv);
                extra_changes.extend(ch);
            }
            // The undo check compares the whole bag of a new line.
            if let Some(state) = task_state
                && let Some(bag) = written("properties")
                && let Value::Object(mut properties) = bag.new_value.clone()
            {
                let category = state.category.as_str().to_string();
                properties.insert("task_state".into(), state.keyword.into());
                properties.insert("task_state_category".into(), category.into());
                extra_changes.push(FieldDelta {
                    new_value: Value::Object(properties),
                    ..bag.clone()
                });
            }
        }
        Ok((forwards, inverses, extra_changes))
    }

    /// The `task_state` write that pairs a pre-rewritten content write.
    async fn write_converged_task_state(
        &self,
        id: &str,
        promotion: &holon_org_format::Promotion,
        origin: &OpOrigin,
    ) -> Result<(Operation, Operation, Vec<FieldDelta>)> {
        self.dispatch_task_keyword_constituent(
            CONVERGE_TASK_KEYWORD_OP,
            converged_task_state(id, promotion),
            origin,
        )
        .await
    }

    /// Write a block's full vault source: parse [`SOURCE_TEXT_FIELD`] under the
    /// owning document's vocabulary and land `content` + `task_state` as ONE
    /// reversible gesture. Params: `id`, `value` (the raw source) and an
    /// optional `write_seq` forwarded to the content write so the editor still
    /// recognises its own echo.
    ///
    /// With the text before the edit ([`holon_api::BEFORE_TEXT_PARAM`]) the
    /// keyword is written only when the edit changed it.
    ///
    /// The parse is total — there is no refusal. Source that is keyword-headed
    /// yields the task it spells; source that is not yields plain content AND
    /// clears any `task_state` the block carried, which is how a user deletes
    /// the keyword out of the editable surface and demotes the block.
    /// The writes a source line stands for: its content, and its keyword when
    /// it has one or the block had one to clear.
    async fn plan_source_write(&self, params: &StorageEntity) -> Result<SourceWrite> {
        use holon_org_format::converge_keyword_headed;

        let id = params
            .get("id")
            .and_then(|v| v.as_string())
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("set_field({SOURCE_TEXT_FIELD}): missing 'id' param"))?;
        let source = params
            .get("value")
            .and_then(|v| v.as_string())
            .map(str::to_string)
            .ok_or_else(|| {
                anyhow::anyhow!("set_field({SOURCE_TEXT_FIELD}): missing 'value' param")
            })?;
        let write_seq = params.get("write_seq").cloned();

        let vocabulary = self.document_vocabulary(SOURCE_TEXT_FIELD, &id).await?;
        let stored = self.stored_block(&id).await?;
        let prior_keyword = stored.as_ref().and_then(task_keyword_of);
        // The editor shows a stored task state before the text, also on code.
        let has_keyword = prior_keyword.is_some()
            || text_has_markup(&source, params, stored.as_ref())
                .map_err(|e| anyhow::anyhow!("{e}"))?;
        let keyword_of =
            |text: &str| converge_keyword_headed(text, &vocabulary).filter(|_| has_keyword);
        let parsed = keyword_of(&source);
        // A keyword that stands in the stored text itself is no task state
        // yet: the write turns it into one.
        let keyword_in_text =
            prior_keyword.is_none() && stored.is_some_and(|b| keyword_of(&b.content).is_some());
        let before = params
            .get(holon_api::BEFORE_TEXT_PARAM)
            .and_then(|v| v.as_string())
            .map(
                |before| match keyword_of(before).filter(|_| !keyword_in_text) {
                    Some(p) => (p.stripped, p.keyword.keyword),
                    None => (before.to_string(), String::new()),
                },
            );
        let (content, keyword) = match &parsed {
            Some(p) => (p.stripped.clone(), p.keyword.keyword.clone()),
            // Empty string is how `set_field("task_state")` clears the property
            // — the same value `cycle_task_state` writes for the blank ring
            // slot, so demotion reuses the existing clearing path rather than
            // inventing one.
            None => (source.clone(), String::new()),
        };

        let constituent = |field: &str, value: &str| {
            let mut p = StorageEntity::new();
            p.insert("id".into(), Value::String(id.clone()));
            p.insert("field".into(), Value::String(field.to_string()));
            p.insert("value".into(), Value::String(value.to_string()));
            if field == "content" {
                if let Some(seq) = &write_seq {
                    p.insert("write_seq".into(), seq.clone());
                }
                if let Some((before, _)) = &before {
                    p.insert(
                        holon_api::BEFORE_TEXT_PARAM.into(),
                        Value::String(before.clone()),
                    );
                }
            }
            p
        };

        // Source that carries no keyword on a block that carries no task state
        // has nothing to clear. Writing the empty keyword anyway would ADD a
        // blank `task_state` property to every plain block whose text merely
        // has the SHAPE of a keyword — a state no other write path produces.
        let clears_nothing = parsed.is_none() && prior_keyword.is_none();
        let prior_keyword = prior_keyword.unwrap_or_default();
        // A person who left the keyword alone says nothing about the state,
        // which another device can have set since. An empty question is not a
        // question, so there the person's keyword counts.
        let keyword_typed = before.as_ref().is_none_or(|(_, shown)| *shown != keyword)
            || holon_org_format::asks_nothing(&prior_keyword, &content);
        let keyword_params =
            (keyword_typed && !clears_nothing).then(|| constituent("task_state", &keyword));
        let keyword = if keyword_typed {
            keyword
        } else {
            prior_keyword.clone()
        };
        // A task-state change is a change even when the content constituent is
        // a no-op (`TODO ` on an empty block re-writes the same empty content).
        let keyword_changed = prior_keyword != keyword;
        Ok(SourceWrite {
            content_params: constituent("content", &content),
            keyword_params,
            content,
            keyword,
            keyword_changed,
        })
    }

    async fn run_set_source_text(
        &self,
        params: &StorageEntity,
        origin: &OpOrigin,
        channel: SourceChannel,
    ) -> Result<Option<Value>> {
        let SourceWrite {
            content,
            keyword,
            content_params,
            keyword_params,
            keyword_changed,
        } = self.plan_source_write(params).await?;

        let write = async {
            let (c_fwd, c_inv, mut changes) = self
                .dispatch_task_keyword_constituent(
                    SOURCE_TEXT_FIELD,
                    content_params.clone(),
                    origin,
                )
                .await?;
            let mut forwards = vec![c_fwd];
            // Leaf-first: undo drops the task state before restoring the
            // text it was derived from.
            let mut inverses = vec![c_inv];
            if let Some(keyword_params) = &keyword_params {
                let (t_fwd, t_inv, t_changes) = self
                    .dispatch_task_keyword_constituent(
                        SOURCE_TEXT_FIELD,
                        keyword_params.clone(),
                        origin,
                    )
                    .await?;
                changes.extend(t_changes);
                forwards.push(t_fwd);
                inverses.insert(0, t_inv);
            }
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>((forwards, inverses, changes))
        };
        let (forwards, inverses, changes) = match channel {
            // The editor's typing surface: a keystroke is never refused by a
            // tagged shape (Model.md invariant 17).
            SourceChannel::Keystroke => self.dispatcher.as_keystroke(write).await,
            // Any other caller's source write is judged like any other write:
            // its content and keyword writes as one plan.
            SourceChannel::Write => {
                let block = EntityName::new("block");
                let as_op = |p: &StorageEntity| {
                    Operation::new(
                        block.clone(),
                        "set_field",
                        "set_field",
                        p.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(),
                    )
                };
                let plan: Vec<Operation> = std::iter::once(&content_params)
                    .chain(keyword_params.as_ref())
                    .map(as_op)
                    .collect();
                self.judged_run(&plan, origin, write).await
            }
        }
        .map_err(|e| anyhow::anyhow!("{e}"))?;

        if origin.is_user() && (keyword_changed || !Self::changes_are_vacuous(&changes)) {
            let entry = UndoEntry {
                kind: holon_core::EntryKind::Ops {
                    ops: forwards,
                    inverse_ops: inverses,
                },
                origin: OpOrigin::User,
                group_id: 0,
                precondition: Precondition::forward(&changes),
                redo_precondition: Precondition::inverse(&changes),
            };
            self.journal_step(entry).await?;
        }

        if let Some(history) = &self.history {
            self.record_history(history.as_ref(), "block", "set_field", origin, &changes)
                .await?;
        }

        let mut payload = std::collections::HashMap::new();
        payload.insert("content".to_string(), Value::String(content));
        payload.insert("task_state".to_string(), Value::String(keyword));
        Ok(Some(Value::Object(payload)))
    }

    /// Advance a block one step around its document's task-state ring. See
    /// [`CYCLE_TASK_STATE_OP`]. Params: `id`. Returns the keyword written.
    ///
    /// The vocabulary is read at use and never cached: a document's `#+TODO:`
    /// line is ordinary editable content, so a ring resolved once would go
    /// stale the moment the user edits it.
    async fn run_cycle_task_state(
        &self,
        params: &StorageEntity,
        origin: &OpOrigin,
    ) -> Result<Option<Value>> {
        use crate::core::task_keyword_cycle::cycle_ring;

        let id = params
            .get("id")
            .and_then(|v| v.as_string())
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("cycle_task_state: missing 'id' param"))?;

        let vocabulary = self.document_vocabulary(CYCLE_TASK_STATE_OP, &id).await?;
        let (content, prior_keyword) = self
            .read_task_keyword_prior_state(CYCLE_TASK_STATE_OP, &id)
            .await?;
        // A block with no text cannot be a question, so its ring skips `?`.
        let mut ring = cycle_ring(&vocabulary);
        if holon_org_format::asks_nothing(holon_org_format::QUESTION_KEYWORD, &content) {
            ring.retain(|k| k != holon_org_format::QUESTION_KEYWORD);
        }
        let next = holon_api::render_eval::cycle_state(
            prior_keyword.as_deref().unwrap_or_default(),
            &ring,
        );

        let mut set_field_params = StorageEntity::new();
        set_field_params.insert("id".into(), Value::String(id.clone()));
        set_field_params.insert("field".into(), Value::String("task_state".into()));
        set_field_params.insert("value".into(), Value::String(next.clone()));
        // `set_field("task_state")` pairs the `task_state_category` sidecar in
        // the same write, so the pair invariant holds without a second op.
        let (forward, inverse, changes) = self
            .dispatch_task_keyword_constituent(CYCLE_TASK_STATE_OP, set_field_params, origin)
            .await?;

        if origin.is_user() {
            let entry = UndoEntry {
                kind: holon_core::EntryKind::Ops {
                    ops: vec![forward],
                    inverse_ops: vec![inverse],
                },
                origin: OpOrigin::User,
                group_id: 0,
                precondition: Precondition::forward(&changes),
                redo_precondition: Precondition::inverse(&changes),
            };
            self.journal_step(entry).await?;
        }

        if let Some(history) = &self.history {
            self.record_history(
                history.as_ref(),
                "block",
                CYCLE_TASK_STATE_OP,
                origin,
                &changes,
            )
            .await?;
        }

        Ok(Some(Value::String(next)))
    }

    /// Execute the duplicate-identity merge. See [`MERGE_BLOCKS_OP`]. Params:
    /// `canonical` and `duplicate` (block ids). Returns the canonical id.
    async fn run_merge_blocks(
        &self,
        params: &StorageEntity,
        origin: &OpOrigin,
    ) -> Result<Option<Value>> {
        use crate::core::merge_blocks_plan::MergeBlocksPlan;
        use crate::core::merge_blocks_plan::normalize_content;

        let block = EntityName::new("block");

        // 1. Plan (read-only). Every precondition is enforced here, so a
        //    refusal happens before the first write.
        let plan_result = self
            .dispatcher
            .execute_operation(&block, "merge_blocks_plan", params.clone())
            .await
            .map_err(|e| anyhow::anyhow!("merge_blocks: {e}"))?;
        let plan_value = plan_result
            .response
            .ok_or_else(|| anyhow::anyhow!("merge_blocks: planner returned no plan payload"))?;
        let plan = MergeBlocksPlan::from_value(&plan_value)
            .map_err(|e| anyhow::anyhow!("merge_blocks: {e}"))?;

        self.refuse_merge_rehomes(&plan).await?;

        // Same forced window as the block→page compound: see there.
        #[cfg(feature = "test-yield")]
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        // Every constituent is planned first, so the shape gate judges the
        // whole merge as ONE plan. Rows this merge REMOVES are collected too:
        // their deltas must stay out of the staleness fingerprint, since the
        // guard reads the field back from `block_raw` and a deleted row answers
        // nothing.
        let mut steps: Vec<(MergeStep, &'static str, StorageEntity)> = Vec::new();
        let mut removed: Vec<String> = vec![plan.duplicate_id.clone()];

        // 2. Content: the canonical wins. An empty canonical adopts the
        //    duplicate's body; two differing bodies park the duplicate's as the
        //    canonical's FIRST CHILD rather than dropping it.
        //
        // Ordered BEFORE the moves and the dedupe so the parked body is an
        // ordinary child by the time collapsing runs — otherwise a parked body
        // equal to an existing child would leave a normalized-equal pair
        // behind. When its content ALREADY appears among the merged children,
        // parking it would BE that duplicate, so it is not created: the content
        // survives in the child that already carries it.
        let canonical_norm = normalize_content(&plan.canonical_content);
        let duplicate_norm = normalize_content(&plan.duplicate_content);
        let body_already_present = plan
            .merged_children
            .iter()
            .any(|c| normalize_content(&c.content) == duplicate_norm);
        if canonical_norm.is_empty() && !duplicate_norm.is_empty() {
            let mut sf = StorageEntity::new();
            sf.insert("id".into(), Value::String(plan.canonical_id.clone()));
            sf.insert("field".into(), Value::String("content".into()));
            sf.insert(
                "value".into(),
                Value::String(plan.duplicate_content.clone()),
            );
            steps.push((MergeStep::Field, "set_field", sf));
        } else if !duplicate_norm.is_empty()
            && duplicate_norm != canonical_norm
            && !body_already_present
        {
            let mut cp = StorageEntity::new();
            cp.insert(
                "id".into(),
                Value::String(merged_body_child_id(&plan.duplicate_id)),
            );
            cp.insert(
                "content".into(),
                Value::String(plan.duplicate_content.clone()),
            );
            cp.insert("parent_id".into(), Value::String(plan.canonical_id.clone()));
            cp.insert("after_block_id".into(), Value::Null);
            let cp = self.stamp_provenance("create", cp, origin)?;
            steps.push((MergeStep::Field, "create", cp));
        }

        // 3. Move the duplicate's children under the canonical, appended after
        //    its last existing child, order preserved.
        //
        // The children are moved in REVERSE document order, each anchored on
        // the SAME `tail` — which lands them in their original order all the
        // same, because each one is inserted just after the tail and thus ahead
        // of the ones already moved. The reason to do it this way is the
        // INVERSE: `move_block` captures the block's predecessor as it runs, so
        // moving front-to-back strips each child's predecessor out of the
        // source parent before the next one is captured, and every inverse
        // degrades to "become the first child" — replaying them then reverses
        // the siblings. Going back-to-front leaves each child's predecessor in
        // place at capture time.
        let own = plan.canonical_child_count as usize;
        let tail: Option<String> = plan
            .merged_children
            .get(own.wrapping_sub(1))
            .map(|c| c.id.clone());
        for child in plan.merged_children.iter().skip(own).rev() {
            let mut mp = StorageEntity::new();
            mp.insert("id".into(), Value::String(child.id.clone()));
            mp.insert("parent_id".into(), Value::String(plan.canonical_id.clone()));
            mp.insert(
                "after_block_id".into(),
                match &tail {
                    Some(t) => Value::String(t.clone()),
                    None => Value::Null,
                },
            );
            // The duplicate's whole child set lands under the canonical, so
            // rule machinery among them keeps the siblings it is read with and
            // the net gate's separation refusal does not apply. One move's
            // delta cannot show that, so this loop states it.
            mp.insert(
                crate::api::net_guard::CONFIRM_BREAK_PARAM.into(),
                Value::String(
                    crate::api::net_guard::ConfirmableClass::MachineryContainment
                        .as_str()
                        .to_string(),
                ),
            );
            steps.push((MergeStep::Move, "move_block", mp));
        }

        // 4. One-level dedupe: each loser's children are re-homed under the
        //    keeper BEFORE the loser is deleted behind its own redirect, so no
        //    subtree is ever orphaned.
        for group in &plan.dedupe_groups {
            let mut anchor: Option<String> = group.keeper_last_child.clone();
            let mut absorbed = group.keeper_merged_from.clone();
            for loser in &group.losers {
                // Back-to-front against a fixed anchor, for the same reason as
                // the child moves above: it preserves each orphan's predecessor
                // in the loser until `move_block` has captured it.
                for orphan in loser.children.iter().rev() {
                    let mut mp = StorageEntity::new();
                    mp.insert("id".into(), Value::String(orphan.clone()));
                    mp.insert("parent_id".into(), Value::String(group.keeper.clone()));
                    mp.insert(
                        "after_block_id".into(),
                        match &anchor {
                            Some(a) => Value::String(a.clone()),
                            None => Value::Null,
                        },
                    );
                    // Every orphan of the loser lands under the keeper, so this
                    // relocation carries a rule whole exactly as the child move
                    // above does.
                    mp.insert(
                        crate::api::net_guard::CONFIRM_BREAK_PARAM.into(),
                        Value::String(
                            crate::api::net_guard::ConfirmableClass::MachineryContainment
                                .as_str()
                                .to_string(),
                        ),
                    );
                    steps.push((MergeStep::DedupeMove, "move_block", mp));
                }
                // The next loser's orphans append after this loser's, which now
                // sit at the keeper's tail.
                if let Some(last) = loser.children.last() {
                    anchor = Some(last.clone());
                }
                // The loser's id keeps resolving, to the keeper.
                absorbed.push((loser.id.clone(), plan.merged_at));
                steps.push((
                    MergeStep::DedupeField,
                    "set_field",
                    merged_from_params(&group.keeper, &absorbed),
                ));

                let mut dp = StorageEntity::new();
                dp.insert("id".into(), Value::String(loser.id.clone()));
                steps.push((MergeStep::DedupeDelete, "delete", dp));
                removed.push(loser.id.clone());
            }
        }

        // 5. Tags union (a Page tag on either side survives) and the properties
        //    the canonical lacks.
        let mut tp = StorageEntity::new();
        tp.insert("id".into(), Value::String(plan.canonical_id.clone()));
        tp.insert("field".into(), Value::String("tags".into()));
        tp.insert(
            "value".into(),
            Value::Array(
                plan.union_tags
                    .iter()
                    .map(|t| Value::String(t.clone()))
                    .collect(),
            ),
        );
        steps.push((MergeStep::Field, "set_field", tp));

        for (key, value) in &plan.adopted_properties {
            let mut pp = StorageEntity::new();
            pp.insert("id".into(), Value::String(plan.canonical_id.clone()));
            pp.insert("field".into(), Value::String(key.clone()));
            pp.insert("value".into(), value.clone());
            steps.push((MergeStep::Field, "set_field", pp));
        }

        // 6. Provenance + redirect in ONE write: `merged_from` is the
        //    replicated fact, and `block_redirects` is re-derived from it at
        //    the SQL write boundary (so undo's property removal retracts the
        //    redirect too).
        let mut absorbed = plan.existing_merged_from.clone();
        absorbed.push((plan.duplicate_id.clone(), plan.merged_at));
        steps.push((
            MergeStep::Redirect,
            "set_field",
            merged_from_params(&plan.canonical_id, &absorbed),
        ));

        // 7. Re-point inbound links duplicate → canonical (exact capture-based
        //    inverse).
        let mut rw = StorageEntity::new();
        rw.insert("from".into(), Value::String(plan.duplicate_id.clone()));
        rw.insert("to".into(), Value::String(plan.canonical_id.clone()));
        steps.push((MergeStep::Rewrite, "rewrite_link_resolution", rw));

        // 8. The duplicate is now childless and its id redirects; delete it.
        let mut dp = StorageEntity::new();
        dp.insert("id".into(), Value::String(plan.duplicate_id.clone()));
        steps.push((MergeStep::Delete, "delete", dp));

        let plan_ops: Vec<Operation> = steps
            .iter()
            .map(|(_, name, p)| {
                Operation::new(
                    block.clone(),
                    *name,
                    *name,
                    p.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(),
                )
            })
            .collect();

        // Inverses are bucketed per STEP so undo can replay the steps in
        // reverse, each bucket in strict LIFO of its own forward ops (see the
        // assembly).
        let mut buckets = self
            .judged_run(&plan_ops, origin, async {
                let mut buckets = MergeBuckets::default();
                for (step, name, p) in steps {
                    let (fwd, inv, ch) = self.dispatch_merge_constituent(name, p, origin).await?;
                    buckets.forwards.push(fwd);
                    buckets.all_changes.extend(ch);
                    match step {
                        MergeStep::Field => buckets.field_invs.push(inv),
                        MergeStep::Move => buckets.move_invs.push(inv),
                        MergeStep::DedupeMove => buckets.dedupe_move_invs.push(inv),
                        MergeStep::DedupeField => buckets.dedupe_field_invs.push(inv),
                        MergeStep::DedupeDelete => buckets.dedupe_delete_invs.push(inv),
                        MergeStep::Redirect => buckets.redirect_inv = Some(inv),
                        MergeStep::Rewrite => buckets.rewrite_inv = Some(inv),
                        MergeStep::Delete => buckets.delete_inv = Some(inv),
                    }
                }
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(buckets)
            })
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let forwards = std::mem::take(&mut buckets.forwards);
        let all_changes = std::mem::take(&mut buckets.all_changes);
        let mut field_invs = std::mem::take(&mut buckets.field_invs);
        let mut move_invs = std::mem::take(&mut buckets.move_invs);
        let mut dedupe_move_invs = std::mem::take(&mut buckets.dedupe_move_invs);
        let mut dedupe_field_invs = std::mem::take(&mut buckets.dedupe_field_invs);
        let mut dedupe_delete_invs = std::mem::take(&mut buckets.dedupe_delete_invs);
        let redirect_inv = buckets
            .redirect_inv
            .take()
            .expect("the merge plan always writes the redirect");
        let rewrite_inv = buckets
            .rewrite_inv
            .take()
            .expect("the merge plan always rewrites inbound links");
        let delete_inv = buckets
            .delete_inv
            .take()
            .expect("the merge plan always deletes the duplicate");

        // Undo replays the steps in reverse: re-create the duplicate → restore
        // inbound links → drop the redirect → restore fields → undo the dedupe
        // → move the children back (each bucket in FORWARD order so
        // predecessors land before their followers).
        if origin.is_user() {
            let mut inverse_ops: Vec<Operation> = vec![delete_inv, rewrite_inv, redirect_inv];
            field_invs.reverse();
            inverse_ops.extend(field_invs);
            // Every bucket replays in strict LIFO of its forward ops: an
            // inverse anchors on the tree as it stood just before its own op,
            // so the ops after it must already have been undone. For the move
            // buckets that means each move-back finds its predecessor restored,
            // since the forward moves ran back-to-front.
            dedupe_delete_invs.reverse();
            inverse_ops.extend(dedupe_delete_invs);
            dedupe_field_invs.reverse();
            inverse_ops.extend(dedupe_field_invs);
            dedupe_move_invs.reverse();
            inverse_ops.extend(dedupe_move_invs);
            move_invs.reverse();
            inverse_ops.extend(move_invs);
            // Same rule as the block→page transform: fingerprint the literally
            // restored fields, never the order key structural ops recompute
            // from the live tree — and never a row this merge removes.
            let fp_changes: Vec<FieldDelta> = all_changes
                .iter()
                .filter(|d| d.field != "sort_key")
                .filter(|d| !removed.contains(&d.entity_id))
                .cloned()
                .collect();
            let entry = UndoEntry {
                kind: holon_core::EntryKind::Ops {
                    ops: forwards,
                    inverse_ops,
                },
                origin: OpOrigin::User,
                group_id: 0,
                precondition: Precondition::forward(&fp_changes),
                redo_precondition: Precondition::inverse(&fp_changes),
            };
            // Same second forced window as the block→page compound: see there.
            #[cfg(feature = "test-yield")]
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            self.journal_step(entry).await?;
        }

        if let Some(history) = &self.history {
            self.record_history(
                history.as_ref(),
                "block",
                MERGE_BLOCKS_OP,
                origin,
                &all_changes,
            )
            .await?;
        }

        Ok(Some(Value::String(plan.canonical_id)))
    }

    /// Dispatch ONE constituent of the merge, returning the forward op (for
    /// redo), its exact inverse (for undo) and its deltas. A constituent that
    /// cannot describe an inverse aborts the merge — a half-undoable merge is
    /// worse than a refused one.
    async fn dispatch_merge_constituent(
        &self,
        op_name: &str,
        params: StorageEntity,
        origin: &OpOrigin,
    ) -> Result<(Operation, Operation, Vec<FieldDelta>)> {
        let block = EntityName::new("block");
        let forward = Operation::new(
            block.clone(),
            op_name,
            op_name,
            params
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        );
        let forward_params = forward.params.clone();
        let result = self
            .dispatch_constituent_op(op_name, params, origin)
            .await
            .map_err(|e| anyhow::anyhow!("merge_blocks: constituent '{op_name}' failed: {e}"))?;
        let inverse = match result.undo {
            UndoAction::Undo(inv) => inv,
            UndoAction::DeclaredIrreversible(reason) => bail!(
                "merge_blocks: constituent '{op_name}' is irreversible ({reason}) — refusing to \
                 ship a partial-undo merge"
            ),
            UndoAction::Undeclared => bail!(
                "merge_blocks: constituent '{op_name}' returned an Undeclared undo classification"
            ),
        };
        Ok((
            forward,
            carry_confirmation(&forward_params, inverse),
            result.changes,
        ))
    }

    /// The synthetic descriptor advertising the engine-level `merge_blocks` op
    /// so MCP discovers it like any provider op.
    pub(crate) fn merge_blocks_descriptor() -> OperationDescriptor {
        use holon_api::render_types::TypeHint;
        // Both name a block of THIS entity. Neither is `id` nor `*_id`, so the
        // name rule cannot see them: the declaration is the only thing that
        // tells a READER of this descriptor — MCP discovery, the profile
        // resolver, the net — that these values are entity references.
        let block_ref = |name: &str, description: &str| {
            holon_api::OperationParam::from_hint(
                name.to_string(),
                TypeHint::EntityId {
                    entity_name: EntityName::new("block"),
                },
                description.to_string(),
            )
        };
        OperationDescriptor {
            entity_name: EntityName::new("block"),
            entity_short_name: "block".to_string(),
            id_column: "id".to_string(),
            name: MERGE_BLOCKS_OP.to_string(),
            display_name: "Merge duplicate".to_string(),
            description: "Fold a duplicate block into the canonical one: move its children and \
                          content over, and keep its id resolving via a redirect."
                .to_string(),
            required_params: vec![
                block_ref("canonical", "The surviving block id"),
                block_ref("duplicate", "The block id folded away"),
            ],
            optional_params: vec![],
            target_scope: holon_api::TargetScope::Block,
            // Repair surface, not an authoring gesture: reached through MCP and
            // the identity tooling, never the slash menu.
            menu_exposure: holon_api::MenuExposure::NotListed {
                surface: holon_api::NonMenuSurface::Internal,
            },
            // Both blocks already share an identity and thus an audience; the
            // merge moves nothing across a replication boundary.
            boundary_behavior: holon_api::BoundaryBehavior::PrivateOnly,
            trigger: None,
            bound_params: Default::default(),
            affected_fields: vec![],
            marking_delta: holon_api::marking::MarkingDelta::Undeclared,
            guard: holon_api::pattern::OpGuard::None,
            arcs: holon_api::arcs::TransitionArcs::Undeclared,
        }
    }

    /// The synthetic descriptor advertising the engine-level
    /// `convert_block_to_page` op so MCP / the slash menu discover it like any
    /// provider op.
    pub(crate) fn convert_block_to_page_descriptor() -> OperationDescriptor {
        use holon_api::render_types::TypeHint;
        OperationDescriptor {
            entity_name: EntityName::new("block"),
            entity_short_name: "block".to_string(),
            id_column: "id".to_string(),
            name: CONVERT_BLOCK_TO_PAGE_OP.to_string(),
            display_name: "Turn into page".to_string(),
            description: "Turn this block into a page: move its content and children onto a new \
                          page and leave a link behind."
                .to_string(),
            // `target` is the subject, so a plain slash-menu click on a block
            // turns THAT block into a page. `destination_path` is optional and
            // defaults, backend-side, to the nearest page ancestor.
            required_params: vec![holon_api::OperationParam {
                role: holon_api::ParamRole::Subject,
                ..holon_api::OperationParam::from_hint(
                    "target",
                    TypeHint::EntityId {
                        entity_name: EntityName::new("block"),
                    },
                    "Origin block id to convert",
                )
            }],
            optional_params: vec![],
            target_scope: holon_api::TargetScope::Block,
            menu_exposure: holon_api::MenuExposure::Listed {
                surfaces: holon_api::SurfaceSet {
                    slash_menu: true,
                    action_bar: false,
                },
            },
            // Restructures a block into a new page at the same placement,
            // within the SAME replication container (C1 containers are
            // replication units, not every page) — content stays in its current
            // audience.
            boundary_behavior: holon_api::BoundaryBehavior::PrivateOnly,
            trigger: None,
            bound_params: Default::default(),
            affected_fields: vec![],
            marking_delta: holon_api::marking::MarkingDelta::Undeclared,
            guard: holon_api::pattern::OpGuard::None,
            arcs: holon_api::arcs::TransitionArcs::Undeclared,
        }
    }

    fn create_page_from_link_descriptor() -> OperationDescriptor {
        use holon_api::render_types::TypeHint;
        OperationDescriptor {
            entity_name: EntityName::new("block"),
            entity_short_name: "block".to_string(),
            id_column: "id".to_string(),
            name: CREATE_PAGE_FROM_LINK_OP.to_string(),
            display_name: "Create Page From Link".to_string(),
            description: "Create a page chain from a wiki-link target".to_string(),
            required_params: vec![holon_api::OperationParam::from_hint(
                "target".to_string(),
                TypeHint::String,
                "Wiki-link target (e.g. Projects/X)".to_string(),
            )],
            optional_params: vec![],
            target_scope: holon_api::TargetScope::Block,
            menu_exposure: holon_api::MenuExposure::NotListed {
                surface: holon_api::NonMenuSurface::Internal,
            },
            boundary_behavior: holon_api::BoundaryBehavior::PrivateOnly,
            trigger: None,
            bound_params: Default::default(),
            affected_fields: vec![],
            marking_delta: holon_api::marking::MarkingDelta::Undeclared,
            guard: holon_api::pattern::OpGuard::None,
            arcs: holon_api::arcs::TransitionArcs::Undeclared,
        }
    }

    /// The synthetic descriptor advertising the engine-level
    /// `instantiate_template` op so MCP/UI discover it like any provider op.
    fn instantiate_template_descriptor() -> OperationDescriptor {
        use holon_api::render_types::TypeHint;
        let param = |name: &str, hint: TypeHint, description: &str| {
            holon_api::OperationParam::from_hint(name.to_string(), hint, description.to_string())
        };
        OperationDescriptor {
            entity_name: EntityName::new("block"),
            entity_short_name: "block".to_string(),
            id_column: "id".to_string(),
            name: INSTANTIATE_TEMPLATE_OP.to_string(),
            display_name: "Instantiate template".to_string(),
            description: "Deep-copy a template block subtree under target_parent, substituting \
                          {{var}} slots from bindings. Instance ids are deterministic per \
                          (template_id, context_key), so rule re-fires converge. Fails loud on \
                          missing bindings."
                .to_string(),
            required_params: vec![
                // Both name a block of THIS entity. `template_id` is a real
                // template root; `target_parent` is a parent POSITION, so the
                // ROOT sentinel is a legal value there — a template is not.
                param(
                    "template_id",
                    TypeHint::EntityId {
                        entity_name: EntityName::new("block"),
                    },
                    "Id of the template root block (must carry the 'template' property)",
                ),
                param(
                    "target_parent",
                    TypeHint::EntityIdOrRoot {
                        entity_name: EntityName::new("block"),
                    },
                    "Block id the instance root is created under",
                ),
                param(
                    "context_key",
                    TypeHint::String,
                    "Idempotence key: rules pass their firing key; manual callers a fresh key",
                ),
            ],
            // Passed by the frontend picker's empty→in-place placement.
            optional_params: vec![param(
                "replace_block",
                TypeHint::EntityId {
                    entity_name: EntityName::new("block"),
                },
                "Id of the empty block the instance root replaces in place",
            )],
            affected_fields: vec![],
            target_scope: holon_api::TargetScope::Block,
            menu_exposure: holon_api::MenuExposure::PickerBacked {
                picker: holon_api::PickerKind::Template,
            },
            // Deep-copies a template subtree under target_parent within the
            // same container — never crosses an audience boundary.
            boundary_behavior: holon_api::BoundaryBehavior::PrivateOnly,
            trigger: None,
            bound_params: Default::default(),
            marking_delta: holon_api::marking::MarkingDelta::Undeclared,
            guard: holon_api::pattern::OpGuard::None,
            arcs: holon_api::arcs::TransitionArcs::Undeclared,
        }
    }

    /// The engine-synthetic `block` operations that are NOT
    /// dispatcher-registered providers — the SINGLE source for both
    /// injection sites (the profile resolver's `entity_operations` map in
    /// `di::registration` and the MCP `available_operations` discovery
    /// list), so the two can never drift. `convert_block_to_page` is always
    /// present; `instantiate_template` only when a template source is wired
    /// (it is `PickerBacked`, surfaced via the template picker, never as a
    /// bare menu op).
    /// The engine-synthetic descriptors are a DECLARATION like a provider's —
    /// MCP discovery, the profile resolver and the net all read them as the
    /// operation surface — so the rule that polices a provider's descriptors
    /// polices them too, HERE, where the set is built: one place the injection
    /// sites inherit from rather than a check each of them must remember.
    pub fn block_synthetic_descriptors(
        include_template_picker: bool,
    ) -> Result<Vec<OperationDescriptor>> {
        let mut ops = Vec::with_capacity(4);
        if include_template_picker {
            ops.push(Self::instantiate_template_descriptor());
        }
        ops.push(Self::convert_block_to_page_descriptor());
        ops.push(Self::merge_blocks_descriptor());
        ops.push(Self::create_page_from_link_descriptor());
        holon_api::validate_entity_references(&ops).map_err(|e| {
            anyhow::anyhow!(
                "the engine-synthetic block descriptors are a declaration like any provider's, \
                 and one of them breaks the entity-reference rule: {e}"
            )
        })?;
        Ok(ops)
    }

    /// The engine-synthetic `block` descriptors that can actually FIRE in this
    /// wiring — what the ADR 0032 net must describe.
    ///
    /// `include_template_picker` is the FIRING question here, not the menu
    /// question: [`Self::has_operation`] admits `instantiate_template` exactly
    /// when a template source is wired. `di::registration` passes `false` to
    /// the same builder because it fills the profile MENU, where the op is
    /// reached through the template picker rather than as a bare entry — a
    /// different question, not a disagreement about what runs.
    pub fn firable_block_synthetic_descriptors(&self) -> Result<Vec<OperationDescriptor>> {
        Self::block_synthetic_descriptors(self.write_authority.is_some())
    }

    /// Coerce a sub-trust-threshold dispatch into a proposal emission
    /// (VisionGapAnalysis C5). The wrapped op never reaches canonical state:
    /// it is recorded verbatim in a proposal block under `block:proposals`,
    /// stamped with the proposer's provenance. The proposal id is
    /// deterministic per (origin identity, entity, op, params) — a re-fire
    /// converges on the same proposal instead of stacking duplicates
    /// (ADR 0024 P4). Anything that cannot be recorded as a proposal is a
    /// loud error, never a silent drop.
    async fn coerce_to_proposal(
        &self,
        entity_name: &EntityName,
        op_name: &str,
        params: StorageEntity,
        origin: &OpOrigin,
    ) -> Result<Option<Value>> {
        use anyhow::Context;

        let proposal_id = deterministic_proposal_id(
            &origin_identity_key(origin),
            entity_name.as_str(),
            op_name,
            &FiringKey::from_row(&params),
        );

        let disclosed = |status: &str| {
            let mut response = std::collections::HashMap::new();
            response.insert(
                "proposal_id".to_string(),
                Value::String(proposal_id.as_str().to_string()),
            );
            response.insert("status".to_string(), Value::String(status.to_string()));
            Ok(Some(Value::Object(response)))
        };

        // Idempotent re-fire: the deterministic id already exists → nothing to
        // create. Without a reader the create itself must be id-convergent
        // (Loro upsert semantics), so the check is skipped, disclosed by type.
        if let Some(reader) = &self.reader
            && reader
                .field_value(&proposal_id, "id")
                .await
                .context("trust gate: proposal existence check")?
                .is_some()
        {
            return disclosed("already_proposed");
        }

        self.ensure_proposals_root(origin).await?;

        let record = ProposalRecord::pending(
            entity_name.clone(),
            op_name,
            params
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        );
        let mut create: StorageEntity = StorageEntity::new();
        create.insert("id".into(), Value::String(proposal_id.as_str().to_string()));
        create.insert(
            "parent_id".into(),
            Value::String(EntityUri::block(PROPOSALS_ROOT_ID).as_str().to_string()),
        );
        create.insert(
            "content".into(),
            Value::String(format!(
                "Proposal: {op_name} on {entity_name} (by {})",
                origin.tag()
            )),
        );
        create.insert(Arc::from(PROPOSAL_PROPERTY), record.to_value());
        // The proposal block's `_provenance` names the PROPOSER — that is the
        // fact the supervision view groups by.
        let create = self.stamp_provenance("create", create, origin)?;

        let result = self
            .dispatch_constituent_op("create", create, origin)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "trust gate: coercing '{op_name}' on '{entity_name}' from origin '{}' into a \
                     proposal failed: {e}",
                    origin.tag()
                )
            })?;

        if let Some(history) = &self.history {
            self.record_history(history.as_ref(), "block", "create", origin, &result.changes)
                .await?;
        }

        disclosed("proposed")
    }

    /// Ensure the proposal place root (`block:proposals`) exists. With a
    /// reader the check is a direct read; without one the create relies on
    /// deterministic-id upsert semantics (same id, same content — convergent).
    async fn ensure_proposals_root(&self, origin: &OpOrigin) -> Result<()> {
        use anyhow::Context;

        let root_uri = EntityUri::block(PROPOSALS_ROOT_ID);
        if let Some(reader) = &self.reader
            && reader
                .field_value(&root_uri, "id")
                .await
                .context("trust gate: proposals root existence check")?
                .is_some()
        {
            return Ok(());
        }
        let mut create: StorageEntity = StorageEntity::new();
        create.insert("id".into(), Value::String(root_uri.as_str().to_string()));
        create.insert(
            "parent_id".into(),
            Value::String(EntityUri::no_parent().as_str().to_string()),
        );
        create.insert("content".into(), Value::String("Proposals".to_string()));
        let create = self.stamp_provenance("create", create, origin)?;
        self.dispatch_constituent_placed("create", create, origin, BelowNothing::OwnPlace)
            .await
            .map_err(|e| anyhow::anyhow!("trust gate: creating proposals root failed: {e}"))?;
        Ok(())
    }

    /// Resolve a pending proposal: `accept` re-dispatches the wrapped op with
    /// the CONFIRMER's origin through the normal path (gate, stamping, undo,
    /// history), preserving the proposer's stamp as `_proposed_by`; `reject`
    /// retracts without executing. Both flip the proposal to a terminal
    /// status carrying the resolver's provenance, so the supervision view
    /// keeps acceptance stats per origin.
    async fn run_resolve_proposal(
        &self,
        params: &StorageEntity,
        origin: &OpOrigin,
        accept: bool,
    ) -> Result<Option<Value>> {
        use anyhow::Context;

        let verb = if accept { "accept" } else { "reject" };
        let proposal_id = params
            .get("id")
            .and_then(|v| v.as_string())
            .ok_or_else(|| anyhow::anyhow!("{verb}_proposal requires an 'id' param"))?
            .to_string();
        let reader = self.reader.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "{verb}_proposal requires a live-state reader — not wired in this session"
            )
        })?;

        // ALLOW(entity_uri_from_raw): `proposal_id` is the operation's `id`
        // param.
        let proposal_uri = holon_api::EntityUri::from_raw(&proposal_id);
        let properties = reader
            .field_value(&proposal_uri, "properties")
            .await
            .with_context(|| format!("{verb}_proposal: reading proposal '{proposal_id}'"))?
            .ok_or_else(|| {
                anyhow::anyhow!("{verb}_proposal: proposal '{proposal_id}' not found")
            })?;
        let properties = properties_object(&properties).with_context(|| {
            format!("{verb}_proposal: proposal '{proposal_id}' properties malformed")
        })?;
        let record =
            ProposalRecord::from_value(properties.get(PROPOSAL_PROPERTY).ok_or_else(|| {
                anyhow::anyhow!(
                    "{verb}_proposal: block '{proposal_id}' carries no '{PROPOSAL_PROPERTY}' \
                     property — not a proposal"
                )
            })?)?;
        if record.status != ProposalStatus::Pending {
            anyhow::bail!(
                "{verb}_proposal: proposal '{proposal_id}' is already {}",
                record.status.as_str()
            );
        }

        let resolver_stamp =
            ProvenanceStamp::from_origin(origin, self.clock.now_millis()).to_value();

        let response = if accept {
            let proposer_stamp = properties.get(PROVENANCE_PROPERTY).ok_or_else(|| {
                anyhow::anyhow!(
                    "accept_proposal: proposal '{proposal_id}' carries no proposer \
                     '{PROVENANCE_PROPERTY}' stamp — refusing to promote without provenance"
                )
            })?;
            let mut wrapped: StorageEntity = record
                .params
                .iter()
                .map(|(k, v)| (Arc::from(k.as_str()), v.clone()))
                .collect();
            if PROVENANCE_STAMPED_OPS.contains(&record.op_name.as_str()) {
                wrapped.insert(Arc::from(PROPOSED_BY_PROPERTY), proposer_stamp.clone());
            }
            // Promotion IS an ordinary dispatch with the confirmer's origin —
            // gate, `_provenance` stamp, undo classification, and history all
            // apply unchanged.
            self.execute_nested(&record.entity, &record.op_name, wrapped, origin.clone())
                .await
                .with_context(|| {
                    format!(
                        "accept_proposal: promoting proposal '{proposal_id}' ('{}' on '{}') failed",
                        record.op_name, record.entity
                    )
                })?
                .response
        } else {
            let mut response = std::collections::HashMap::new();
            response.insert(
                "proposal_id".to_string(),
                Value::String(proposal_id.clone()),
            );
            response.insert(
                "status".to_string(),
                Value::String(ProposalStatus::Rejected.as_str().to_string()),
            );
            Some(Value::Object(response))
        };

        let status = if accept {
            ProposalStatus::Accepted
        } else {
            ProposalStatus::Rejected
        };
        let resolved = record.resolved(status, resolver_stamp);
        let mut update: StorageEntity = StorageEntity::new();
        update.insert("id".into(), Value::String(proposal_id.clone()));
        update.insert(Arc::from(PROPOSAL_PROPERTY), resolved.to_value());
        self.dispatch_constituent_op("update", update, origin)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "{verb}_proposal: marking proposal '{proposal_id}' {} failed: {e}",
                    status.as_str()
                )
            })?;

        Ok(response)
    }

    /// Replay `entry`, the top step of `leg`, and take it off its list. Every
    /// failure drops the step with a reason, so no step can stay on top and
    /// refuse each later press.
    async fn take_step(&self, leg: HistoryLeg, entry: UndoEntry) -> Result<UndoOutcome> {
        let (ops, precondition) = match leg {
            HistoryLeg::Undo => (entry.inverse_ops(), &entry.precondition),
            HistoryLeg::Redo => (entry.ops(), &entry.redo_precondition),
        };
        let step = entry.ops().first().map(|op| self.part_in_words(op));
        let step = step.unwrap_or_else(|| "a step without parts".to_string());
        match self.check_stale(precondition).await {
            Ok(None) => {}
            Ok(Some(reason)) => return self.drop_step(leg, reason).await,
            Err(e) => {
                let reason = format!(
                    "{step} failed; no part of it was {}; cause: the text and fields it changed \
                     cannot be read: {e:#}",
                    leg.past()
                );
                return self.drop_step(leg, reason).await;
            }
        }

        // An op that reports no delta (a write of an edge field) can have
        // changed something, whatever the other ops of its step report.
        let mut vacuous = true;
        let mut done = 0;
        let mut opposites = Vec::new();
        let count = ops.len();
        let replay_all = async {
            for (idx, op) in ops.iter().enumerate() {
                let replayed = self.replay(op, leg, &mut opposites).await.map_err(|e| {
                    if idx == 0 && e.is::<holon_core::LinesBelowRefused>() {
                        return e.into_boxed_dyn_error();
                    }
                    anyhow::anyhow!(
                        "composite {} op {idx} of {count} ('{}' on '{}') failed: {e}",
                        leg.op_kind(),
                        op.op_name,
                        op.entity_name
                    )
                    .into()
                })?;
                vacuous &= Self::changes_are_vacuous(&replayed);
                done = idx + 1;
            }
            Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
        };
        if let Err(e) = self.judged_run(ops, &OpOrigin::User, replay_all).await {
            let parts = |ops: &[Operation]| {
                let names: Vec<String> = ops.iter().map(|op| self.part_in_words(op)).collect();
                names.join(", ")
            };
            let halves = match (done, count - done) {
                (0, _) => format!("no part of it was {}", leg.past()),
                (_, 0) => format!("all of it was {}", leg.past()),
                _ => format!(
                    "{past}: {}; not {past}: {}",
                    parts(&ops[..done]),
                    parts(&ops[done..]),
                    past = leg.past(),
                ),
            };
            return self
                .drop_step(leg, format!("{step} failed; {halves}; cause: {e}"))
                .await;
        }

        // A step that changed nothing is consumed too, but never reported as
        // undone.
        {
            let mut stack = self.undo_stack.write().await;
            match leg {
                HistoryLeg::Undo => stack.commit_undo(opposites),
                HistoryLeg::Redo => stack.commit_redo(opposites),
            };
        }
        self.persist().await?;
        if vacuous {
            tracing::warn!("{leg:?}: the replay produced no observable change (no-op entry)");
            return Ok(UndoOutcome::NoChange);
        }
        Ok(UndoOutcome::Applied)
    }

    /// Take the top step of `leg` off its list for `reason`. The step is gone
    /// from memory also when the list cannot be saved, so the notice always
    /// names it and carries the error of the save.
    async fn drop_step(&self, leg: HistoryLeg, reason: String) -> Result<UndoOutcome> {
        {
            let mut stack = self.undo_stack.write().await;
            match leg {
                HistoryLeg::Undo => stack.drop_undo(),
                HistoryLeg::Redo => stack.drop_redo(),
            };
        }
        tracing::error!("{leg:?}: dropped the top step ({reason})");
        let reason = match self.persist().await {
            Ok(()) => reason,
            Err(e) => {
                tracing::error!("{leg:?}: the list without the dropped step is not saved: {e:#}");
                format!("{reason}; the list of steps cannot be saved: {e:#}")
            }
        };
        Ok(UndoOutcome::StaleDropped { reason })
    }

    /// `op` as a person knows it: the field it sets, or the name its entity
    /// gives the operation.
    fn part_in_words(&self, op: &Operation) -> String {
        if let ("set_field", Some(field)) = (
            op.op_name.as_str(),
            op.params.get("field").and_then(|v| v.as_string()),
        ) {
            return match field {
                "content" => "the change of the text".to_string(),
                "collapsed" => "the fold or unfold of a line".to_string(),
                field => format!("the change of \"{field}\""),
            };
        }
        self.dispatcher
            .operations()
            .into_iter()
            .find(|known| known.entity_name == op.entity_name && known.name == op.op_name)
            .map_or_else(
                || format!("\"{}\"", op.op_name),
                |known| format!("\"{}\"", known.display_name),
            )
    }

    /// Verify a precondition against live state. An EMPTY precondition asserts
    /// nothing and needs no reader. A non-empty one cannot be verified without
    /// a reader: every reversible op journals one, so refusing outright would
    /// take undo away entirely on a reader-less wiring. The replay proceeds
    /// UNVERIFIED and says so at WARN — degraded, disclosed, never silent
    /// (task #47).
    async fn check_stale(&self, precondition: &Precondition) -> Result<Option<String>> {
        if precondition.is_empty() {
            return Ok(None);
        }
        match &self.reader {
            Some(reader) => verify_precondition(reader.as_ref(), precondition).await,
            None => {
                tracing::warn!(
                    "undo/redo entry carries a {}-field precondition but this engine has no \
                     live-state reader wired, so staleness cannot be verified; replaying \
                     UNVERIFIED — an external write to these fields will be overwritten. \
                     Build the engine with `new_persistent` or `with_state_reader`.",
                    precondition.fields.len()
                );
                Ok(None)
            }
        }
    }
}

/// The list of steps a press takes from.
#[derive(Clone, Copy, Debug)]
enum HistoryLeg {
    Undo,
    Redo,
}

impl HistoryLeg {
    fn past(self) -> &'static str {
        match self {
            Self::Undo => "undone",
            Self::Redo => "redone",
        }
    }

    fn op_kind(self) -> &'static str {
        match self {
            Self::Undo => "inverse",
            Self::Redo => "forward",
        }
    }
}

/// `params` of a block `op_name` with `carriers` written alongside: a `create`
/// takes each carrier the text gives as a property, and a `set_field` names
/// its one carrier as the field.
pub fn with_parsed_carriers(
    entity_name: &EntityName,
    op_name: &str,
    mut params: StorageEntity,
    carriers: &[ParsedCarrier],
) -> Result<StorageEntity> {
    if carriers.is_empty() {
        return Ok(params);
    }
    anyhow::ensure!(
        entity_name.as_str() == "block",
        "parser carriers are block properties; '{op_name}' on '{entity_name}' cannot write them"
    );
    match op_name {
        "create" => {
            for carrier in carriers {
                if let Some(value) = carrier.value() {
                    let displaced =
                        params.insert(carrier.key().into(), Value::String(value.into()));
                    assert!(
                        displaced.is_none(),
                        "reject_parser_carriers admitted a create naming {}",
                        carrier.key()
                    );
                }
            }
        }
        "set_field" => {
            let [carrier] = carriers else {
                anyhow::bail!(
                    "a set_field writes one parser carrier, not {}",
                    carriers.len()
                );
            };
            anyhow::ensure!(
                !params.contains_key("field") && !params.contains_key("value"),
                "a set_field of the parser carrier {} takes its field and value from the carrier",
                carrier.key()
            );
            params.insert("field".into(), Value::String(carrier.key().into()));
            params.insert(
                "value".into(),
                carrier
                    .value()
                    .map_or(Value::REMOVED, |v| Value::String(v.into())),
            );
        }
        _ => anyhow::bail!("'{op_name}' cannot write parser carriers; create and set_field can"),
    }
    Ok(params)
}

tokio::task_local! {
    /// The engine (by [`DispatchingOperationEngine::identity`]) whose judged
    /// plan this task runs, and the plan's claim: the plan's own ops run
    /// inside the claim instead of queueing behind it.
    static PLAN_CLAIM: (usize, Footprint);
}

/// How often a write whose shape claim closes a wait cycle runs before its
/// error stands.
const SHAPE_CLAIM_ATTEMPTS: usize = 3;

/// The `task_state` write that pairs a converged content write.
fn converged_task_state(id: &str, promotion: &holon_org_format::Promotion) -> StorageEntity {
    let mut p = StorageEntity::new();
    p.insert("id".into(), Value::String(id.to_string()));
    p.insert("field".into(), Value::String("task_state".into()));
    p.insert(
        "value".into(),
        Value::String(promotion.keyword.keyword.clone()),
    );
    p
}

/// Refuse what no caller may send and fold the parser's `carriers` into the
/// params.
fn prepare_request(
    entity_name: &EntityName,
    op_name: &str,
    params: StorageEntity,
    carriers: &[ParsedCarrier],
    origin: OpOrigin,
) -> Result<OpRequest> {
    // Ruling D5.a, and it runs before the trust gate for that reason: a
    // sub-threshold op is captured into a proposal record VERBATIM, so a
    // refusal further down would store the reserved key and only reject it at
    // accept time, an operation the author never performed.
    reject_engine_owned_keys(op_name, &params)?;
    reject_parser_carriers(op_name, &params, &origin)?;
    let params = with_parsed_carriers(entity_name, op_name, params, carriers)?;
    Ok(OpRequest {
        entity_name: entity_name.clone(),
        op_name: op_name.to_string(),
        params,
        origin,
    })
}

/// Once per `entity.op` in the process: every run of it serializes against the
/// whole relation, which costs latency on every write to that relation.
fn warn_relation_fallback_once(entity_name: &EntityName, op_name: &str) {
    static WARNED: std::sync::LazyLock<std::sync::Mutex<std::collections::BTreeSet<String>>> =
        std::sync::LazyLock::new(std::sync::Mutex::default);
    let name = format!("{entity_name}.{op_name}");
    if WARNED
        .lock()
        .expect("the warned-set mutex is never held across a panic")
        .insert(name.clone())
    {
        tracing::warn!(
            entity = %entity_name,
            op = op_name,
            "[admission] {name} names no schemed entity in its params, so it is admitted \
             against the whole '{entity_name}' relation and waits for every write to it"
        );
    }
}

impl DispatchingOperationEngine {
    /// What `request` may write, as admission orders it: the entities its
    /// params name. Compounds reach past those, so they run alone. A
    /// source-line write writes only its own block's content and keyword.
    fn footprint_of(&self, request: &OpRequest) -> Result<Footprint> {
        self.footprint(&request.entity_name, &request.op_name, |key| {
            request.params.get(key)
        })
    }

    /// [`Self::footprint_of`] an `entity_name.op_name` write whose params
    /// `param` reads by name. Its subjects are the params the op declares as
    /// entity references, never text that parses as a URI.
    fn footprint<'p>(
        &self,
        entity_name: &EntityName,
        op_name: &str,
        param: impl Fn(&str) -> Option<&'p Value>,
    ) -> Result<Footprint> {
        const FENCED_OPS: [&str; 9] = [
            "delete_subtree",
            "delete_keep_children",
            INSTANTIATE_TEMPLATE_OP,
            CONVERT_BLOCK_TO_PAGE_OP,
            MERGE_BLOCKS_OP,
            CREATE_PAGE_FROM_LINK_OP,
            CYCLE_TASK_STATE_OP,
            ACCEPT_PROPOSAL_OP,
            REJECT_PROPOSAL_OP,
        ];
        if entity_name.is_wildcard() || FENCED_OPS.contains(&op_name) {
            return Ok(Footprint::Fence);
        }
        let subjects = self
            .dispatcher
            .named_entities(entity_name.as_str(), op_name, param)
            .map_err(|e| anyhow::anyhow!("the footprint of '{op_name}' on '{entity_name}': {e}"))?;
        Ok(if subjects.is_empty() {
            warn_relation_fallback_once(entity_name, op_name);
            Footprint::Relation(entity_name.clone())
        } else {
            Footprint::Subjects {
                relation: entity_name.clone(),
                subjects,
            }
        })
    }

    /// Admit `op_name` with `carriers` the org parser read from the author's
    /// own text written alongside its `params`, which may name no carrier.
    pub fn admit_with_parsed_carriers(
        &self,
        entity_name: &EntityName,
        op_name: &str,
        params: StorageEntity,
        carriers: &[ParsedCarrier],
        origin: OpOrigin,
    ) -> Result<Ticket> {
        anyhow::ensure!(
            !self.runs_claimed_plan(),
            "'{op_name}' on '{entity_name}' asks for a ticket inside a judged plan, which would \
             wait on the plan's own claim; dispatch it with `execute_with_parsed_carriers`"
        );
        let request = prepare_request(entity_name, op_name, params, carriers, origin)?;
        #[cfg(feature = "dispatch-hold")]
        self.dispatch_hold
            .admission_checkpoint(entity_name, op_name);
        let claim = self.admission.admit(self.footprint_of(&request)?);
        Ok(Ticket::new(claim, request))
    }

    /// [`Self::admit_with_parsed_carriers`] at the call, then run.
    pub fn execute_with_parsed_carriers(
        &self,
        entity_name: &EntityName,
        op_name: &str,
        params: StorageEntity,
        carriers: &[ParsedCarrier],
        origin: OpOrigin,
    ) -> BoxFuture<'static, Result<OpOutcome>> {
        if self.runs_claimed_plan() {
            let request = prepare_request(entity_name, op_name, params, carriers, origin).and_then(
                |request| {
                    self.assert_plan_claim_covers(&request)?;
                    Ok(request)
                },
            );
            let engine = self.share();
            return Box::pin(async move {
                let request = request?;
                engine
                    .execute_admitted(
                        &request.entity_name,
                        &request.op_name,
                        request.params,
                        request.origin,
                    )
                    .await
            });
        }
        match self.admit_with_parsed_carriers(entity_name, op_name, params, carriers, origin) {
            Ok(ticket) => OperationEngine::run(self, ticket),
            Err(e) => Box::pin(std::future::ready(Err(e))),
        }
    }

    async fn run_ticket(&self, ticket: Ticket) -> Result<OpOutcome> {
        let (mut claim, request) = ticket.into_parts();
        assert!(
            self.admission.owns(&claim),
            "ticket {} for '{}' runs on an engine that did not admit it",
            claim.seq(),
            request.op_name
        );
        // The claim is held until the journal entry and history record landed.
        // A write whose shape claim closed a wait cycle before it wrote
        // anything gives up its place and is admitted again; the write it
        // waited on then goes first.
        for attempt in 1..=SHAPE_CLAIM_ATTEMPTS {
            claim.released().await;
            let (outcome, run) = self
                .running_write(&claim)
                .run(self.boxed_admitted(&request))
                .await;
            let retry = outcome.is_err() && run.refused && !run.ran;
            if !retry {
                drop(claim);
                let types = request.params.contains_key(holon_api::BEFORE_TEXT_PARAM);
                let outcome = outcome.map_err(|e| match types && run.ran {
                    true => e.context(holon_api::MayBeWritten),
                    false => e,
                });
                #[cfg(feature = "dispatch-hold")]
                if outcome.is_ok() {
                    self.dispatch_hold
                        .committed_checkpoint(&request.entity_name, &request.op_name)
                        .await?;
                }
                return outcome;
            }
            if attempt == SHAPE_CLAIM_ATTEMPTS {
                drop(claim);
                return anyhow::Context::with_context(outcome, || {
                    format!(
                        "'{}' on '{}' had its shape claim refused {SHAPE_CLAIM_ATTEMPTS} times \
                         and wrote nothing",
                        request.op_name, request.entity_name
                    )
                });
            }
            let refused = claim.seq();
            drop(claim);
            claim = self.admission.admit(self.footprint_of(&request)?);
            tracing::warn!(
                refused,
                readmitted = claim.seq(),
                "[admission] '{}' on '{}' closed a wait cycle at its shape claim; admitted again",
                request.op_name,
                request.entity_name
            );
        }
        unreachable!("the last attempt returns")
    }

    /// Dispatch an op from inside a run, whose admission already covers it.
    fn execute_nested<'a>(
        &'a self,
        entity_name: &'a EntityName,
        op_name: &'a str,
        params: StorageEntity,
        origin: OpOrigin,
    ) -> BoxFuture<'a, Result<OpOutcome>> {
        Box::pin(async move {
            let request = prepare_request(entity_name, op_name, params, &[], origin)?;
            if self.runs_claimed_plan() {
                self.assert_plan_claim_covers(&request)?;
            }
            self.execute_admitted(
                &request.entity_name,
                &request.op_name,
                request.params,
                request.origin,
            )
            .await
        })
    }

    async fn execute_admitted(
        &self,
        entity_name: &EntityName,
        op_name: &str,
        params: StorageEntity,
        origin: OpOrigin,
    ) -> Result<OpOutcome> {
        // A parked op holds its claim, so the ops admitted behind it on an
        // overlapping footprint park with it.
        #[cfg(feature = "dispatch-hold")]
        self.dispatch_hold.checkpoint(entity_name, op_name).await?;

        // The steps below read the op's ids before the dispatcher sees them.
        self.dispatcher
            .parse_entity_references_of(
                entity_name,
                op_name,
                &params,
                &self.firable_block_synthetic_descriptors()?,
            )
            .map_err(|e| {
                anyhow::anyhow!("Operation '{op_name}' on entity '{entity_name}' failed: {e}")
            })?;

        // Trust gate (VisionGapAnalysis C5): a sub-threshold (origin, entity,
        // op) never reaches canonical state — it is coerced into a proposal
        // emission under `block:proposals`. This runs FIRST so every shape
        // (plain ops, compounds, even accept/reject themselves) is governed by
        // the same place-topology rule; a trusted origin falls through with
        // zero behavior change.
        if self.trust_policy.decide(&origin, entity_name, op_name) == TrustDecision::Propose {
            return self
                .coerce_to_proposal(entity_name, op_name, params, &origin)
                .await
                .map(OpOutcome::proven);
        }

        // Engine-level compounds: proposal confirmation (C5). Acceptance
        // re-dispatches the wrapped op with the CONFIRMER's origin; rejection
        // retracts without executing.
        if entity_name.as_str() == "block" {
            if op_name == ACCEPT_PROPOSAL_OP {
                return self
                    .run_resolve_proposal(&params, &origin, true)
                    .await
                    .map(OpOutcome::proven);
            }
            if op_name == REJECT_PROPOSAL_OP {
                return self
                    .run_resolve_proposal(&params, &origin, false)
                    .await
                    .map(OpOutcome::proven);
            }
        }

        // Engine-level compound: expand a template instantiation into ordinary
        // `create` dispatches (each re-enters this method and gets stamping /
        // history / undo classification like any other op).
        if op_name == INSTANTIATE_TEMPLATE_OP && entity_name.as_str() == "block" {
            return self
                .run_instantiate_template(&params, &origin)
                .await
                .map(OpOutcome::proven);
        }

        // Engine-level compound: block → page (Option B). Composed from
        // ordinary invertible ops (create / move_block / set_field(marks) /
        // rewrite_link_resolution) whose op-level inverses assemble into ONE
        // composite `UndoEntry`. Intercepted here (like `instantiate_template`)
        // so undo/redo replay the CONSTITUENTS, never the compound name.
        if op_name == CONVERT_BLOCK_TO_PAGE_OP && entity_name.as_str() == "block" {
            return self
                .run_convert_block_to_page(&params, &origin)
                .await
                .map(OpOutcome::proven);
        }

        if op_name == CREATE_PAGE_FROM_LINK_OP && entity_name.as_str() == "block" {
            return self
                .run_create_page_from_link(&params, &origin)
                .await
                .map(OpOutcome::proven);
        }

        // Engine-level compound: a write of the block's full vault SOURCE.
        // Intercepted here because only the engine can resolve the owning
        // document's vocabulary, which is what turns the source into
        // (content, task_state). See [`SOURCE_TEXT_FIELD`].
        if op_name == "set_field"
            && entity_name.as_str() == "block"
            && params.get("field").and_then(|v| v.as_string()) == Some(SOURCE_TEXT_FIELD)
        {
            return self
                .run_set_source_text(&params, &origin, SourceChannel::Write)
                .await
                .map(OpOutcome::proven);
        }

        // Engine-level op: the task-state ring. Intercepted rather than left to
        // the providers because the ring is the owning DOCUMENT's `#+TODO:`
        // vocabulary and only the engine can resolve it — the providers' own
        // hardcoded rings are unreachable for this op by construction.
        if op_name == CYCLE_TASK_STATE_OP && entity_name.as_str() == "block" {
            return self
                .run_cycle_task_state(&params, &origin)
                .await
                .map(OpOutcome::proven);
        }

        // Engine-level compound: duplicate-identity merge. Same shape as the
        // block→page transform — invertible constituents assembled into ONE
        // composite `UndoEntry`.
        if op_name == MERGE_BLOCKS_OP && entity_name.as_str() == "block" {
            return self
                .run_merge_blocks(&params, &origin)
                .await
                .map(OpOutcome::proven);
        }

        // Provenance stamping (ADR 0024 P8 / C2a): the dispatcher drops
        // `origin` before the write, so this is the last place holding it. For
        // authoring ops we inject a `_provenance` property into the params; it
        // travels as ordinary block-field data down the existing write path and
        // lands in `block_raw.properties`, with no provider edits.
        let params = self.stamp_provenance(op_name, params, &origin)?;
        self.refuse_lost_page_mark(entity_name, op_name, &params, &origin)
            .await?;
        self.refuse_empty_question(entity_name, op_name, &params)
            .await?;
        Self::refuse_undrawable_property_key(entity_name, op_name, &params)?;

        // Keyword convergence (ruling 2026-08-10): a write that would leave the
        // block as keyword-headed plain text is rewritten to the task it
        // already is, here, before it reaches the store — so `forward_op` (the
        // redo record) and the write itself carry the SAME converged content.
        let (params, converged) = self
            .converge_block_write(entity_name, op_name, params)
            .await?;
        let params = self
            .name_parent(entity_name, op_name, params, &origin)
            .await?;
        let params = self
            .classify_task_state(entity_name, op_name, params)
            .await?;

        // Same reason, second consumer of the origin this method is the last to
        // hold: whether `content` may carry raw org markup the author just
        // typed (`[[Page]]`, `*bold*`) is a fact about PROVENANCE, so only here
        // can it be stated. A human or an agent is authoring; a rule, a peer
        // merge, and ingest are not. Undo/redo replay never passes through this
        // method at all (`replay` dispatches straight to the dispatcher), so a
        // stored inverse is byte-identity-preserving by construction.
        let input = match origin {
            OpOrigin::User | OpOrigin::Agent { .. } => AuthoredInput::Live,
            OpOrigin::Rule { .. } | OpOrigin::Sync | OpOrigin::Ingest => AuthoredInput::Verbatim,
        };

        let forward_op = Operation::new(
            entity_name.clone(),
            op_name,
            op_name,
            params
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        );

        // The converged keyword lands after the write itself: what the two
        // shape together is claimed first, so the keyword write cannot be
        // refused its claim once the text landed.
        if let Some((id, promotion)) = &converged {
            let keyword = self
                .classify_task_state(
                    entity_name,
                    "set_field",
                    converged_task_state(id, promotion),
                )
                .await?;
            self.dispatcher
                .claim_shape_of(&[(op_name, &params), ("set_field", &keyword)], &origin)
                .await
                .map_err(|e| {
                    anyhow::anyhow!("Operation '{op_name}' on entity '{entity_name}' failed: {e}")
                })?;
        }
        let rehomed = self
            .rehomed_root(entity_name, op_name, &params, BelowNothing::of(&origin))
            .await?;
        self.claim_follow_ups(entity_name, op_name, &params, rehomed.as_ref(), &origin)
            .await?;
        let mut result = self
            .dispatcher
            .execute_operation_with_provenance(entity_name, op_name, params, input, origin.clone())
            .await
            .map_err(|e| {
                let e = match e.downcast::<holon_core::PageBoundaryRefused>() {
                    Ok(refusal) => return anyhow::Error::new(*refusal),
                    Err(e) => e,
                };
                match e.downcast::<holon_core::JoinRefused>() {
                    Ok(refusal) => anyhow::Error::new(*refusal),
                    Err(e) => anyhow::anyhow!(
                        "Operation '{op_name}' on entity '{entity_name}' failed: {e}"
                    ),
                }
            })?;
        if let Some(root) = &rehomed {
            self.recategorize(root).await?;
        }

        // Ruling #2: an unclassified result is a loud error, never a silent
        // no-entry.
        if result.undo.is_undeclared() {
            anyhow::bail!(
                "operation '{op_name}' on '{entity_name}' returned an Undeclared undo \
                 classification — provider must return Undo(..) or DeclaredIrreversible(..)"
            );
        }

        // The two halves of convergence: the `task_state` that pairs a
        // pre-rewritten content write, and the repair for writes that compute
        // their content inside the provider (`split_block`, the merge family),
        // which the pre-rewrite cannot see. Both run under this entity's write
        // hold, so no reader observes the block between the two writes.
        let mut converge_forwards = Vec::new();
        let mut converge_inverses = Vec::new();
        if let Some((id, promotion)) = &converged {
            let (fwd, inv, ch) = self
                .write_converged_task_state(id, promotion, &origin)
                .await?;
            result.changes.extend(ch);
            converge_forwards.push(fwd);
            converge_inverses.push(inv);
        }
        let (post_fwd, post_inv, post_ch) = self
            .converge_after_write(entity_name, &result.changes, &origin)
            .await?;
        result.changes.extend(post_ch);
        converge_forwards.extend(post_fwd);
        for inv in post_inv.into_iter().rev() {
            converge_inverses.insert(0, inv);
        }

        // Ruling #1: only User-origin operations push undo entries. Rule/Sync/
        // Ingest ops mutate state but never enter the user history.
        //
        // No-op writes never enter the log (BugFunnel 2026-07-13 undo row):
        // a provably-vacuous forward op (every reported field delta has
        // `old_value == new_value`, e.g. an identical-content `set_field`) is a
        // reversible-but-inert write. Journaling it poisons the stack with an
        // entry whose undo is itself a no-op, so consecutive undo presses get
        // eaten while a real target underneath stays unreachable. Bug A stops
        // the frontend from dispatching these; this is the defense-in-depth
        // complement — any provider that reports a vacuous change is not
        // journaled. (An empty delta set is NOT vacuous here — property/edge
        // writes report no column deltas but are real; they still journal.)
        if origin.is_user()
            && !Self::changes_are_vacuous(&result.changes)
            && let UndoAction::Undo(inverse_op) = &result.undo
        {
            // Redo identity-stability: a `create` whose caller omitted `id`
            // has one MINTED by the provider (interactive block creation,
            // Rhai `block.create`). The stored forward (redo) op is built
            // from the ORIGINAL params, which lack that id — so a redo would
            // re-mint a fresh uuid, dangling every ref/link/junction that
            // targeted the original (BugFunnel dogfood #4). The create's
            // inverse is `delete{id: <minted>}`, so the minted id is
            // authoritative there; graft it onto the redo op so redo
            // recreates the SAME block.
            let mut forward_op = forward_op;
            if op_name == "create"
                && !forward_op.params.contains_key("id")
                && let Some(minted) = inverse_op.params.get("id")
            {
                forward_op.params.insert("id".to_string(), minted.clone());
            }
            // A converged write is ONE undoable gesture: the convergence
            // writes are appended to the forwards and PREPENDED to the
            // inverses, so undo drops the task state before restoring the text
            // it was derived from. Undo lands the pre-write content, which is
            // itself converged, so the block stays representable.
            let mut ops = vec![forward_op];
            ops.extend(converge_forwards);
            let mut inverse_ops = converge_inverses;
            inverse_ops.push(inverse_op.clone());
            let entry = UndoEntry {
                kind: holon_core::EntryKind::Ops { ops, inverse_ops },
                origin: OpOrigin::User,
                group_id: 0,
                precondition: Precondition::forward(&result.changes),
                redo_precondition: Precondition::inverse(&result.changes),
            };
            self.journal_step(entry).await?;
        }

        // History relation (ADR 0024 P8 / C2b): append the op's field deltas to
        // the queryable op/effect stream. This is the append-only complement to
        // the block `_provenance` stamp — it captures set_field/delete/etc.
        // that the property stamp does not, and answers "postponed N times".
        // Fails loud (the relation is rebuildable but errors are never
        // swallowed).
        if let Some(history) = &self.history {
            self.record_history(
                history.as_ref(),
                entity_name.as_str(),
                op_name,
                &origin,
                &result.changes,
            )
            .await?;
        }

        Ok(OpOutcome {
            response: result.response,
            delivery: result.delivery,
        })
    }
}

#[async_trait]
impl OperationEngine for DispatchingOperationEngine {
    fn admit(&self, request: OpRequest) -> Result<Ticket> {
        let OpRequest {
            entity_name,
            op_name,
            params,
            origin,
        } = request;
        self.admit_with_parsed_carriers(&entity_name, &op_name, params, &[], origin)
    }

    fn run(&self, ticket: Ticket) -> BoxFuture<'static, Result<OpOutcome>> {
        let engine = self.share();
        Box::pin(async move { engine.run_ticket(ticket).await })
    }

    fn commit_keystroke(
        &self,
        keystroke: holon_api::SourceKeystroke,
    ) -> BoxFuture<'static, Result<OpOutcome>> {
        let mut params = StorageEntity::new();
        params.insert("id".into(), Value::String(keystroke.id));
        params.insert("field".into(), Value::String(SOURCE_TEXT_FIELD.into()));
        params.insert("value".into(), Value::String(keystroke.source));
        params.insert(
            holon_api::BEFORE_TEXT_PARAM.into(),
            Value::String(keystroke.before),
        );
        if let Some(seq) = keystroke.write_seq {
            params.insert("write_seq".into(), Value::Integer(seq));
        }
        let footprint = match self.footprint(&EntityName::new("block"), "set_field", |key| {
            params.get(key)
        }) {
            Ok(footprint) => footprint,
            Err(e) => return Box::pin(std::future::ready(Err(e))),
        };
        #[cfg(feature = "dispatch-hold")]
        self.dispatch_hold
            .admission_checkpoint(&EntityName::new("block"), "set_field");
        let mut claim = self.admission.admit(footprint);
        let engine = self.share();
        Box::pin(async move {
            claim.released().await;
            let params = engine.stamp_provenance("set_field", params, &OpOrigin::User)?;
            let (outcome, run) = engine
                .running_write(&claim)
                .run(Box::pin(engine.run_set_source_text(
                    &params,
                    &OpOrigin::User,
                    SourceChannel::Keystroke,
                )))
                .await;
            drop(claim);
            match outcome {
                Err(e) if run.ran => Err(e.context(holon_api::MayBeWritten)),
                outcome => outcome.map(OpOutcome::proven),
            }
        })
    }

    async fn available_operations(&self, entity_name: &str) -> Vec<OperationDescriptor> {
        let entity = EntityName::new(entity_name);
        let mut ops: Vec<OperationDescriptor> = self
            .dispatcher
            .operations()
            .into_iter()
            .filter(|op| op.entity_name == entity)
            .collect();
        if entity_name == "block" {
            // Fallible at the source, where the set is BUILT, but infallible
            // HERE: both sites that inject this set propagate the same error as
            // a startup failure, so a booted process holds a set already
            // admitted.
            ops.extend(
                Self::block_synthetic_descriptors(self.write_authority.is_some()).expect(
                    "the engine-synthetic block descriptors are validated where they are built, \
                     so this read follows a set the boot gates already admitted",
                ),
            );
        }
        ops
    }

    async fn has_operation(&self, entity_name: &str, op_name: &str) -> bool {
        if entity_name == "block"
            && op_name == INSTANTIATE_TEMPLATE_OP
            && self.write_authority.is_some()
        {
            return true;
        }
        if entity_name == "block"
            && [
                CONVERT_BLOCK_TO_PAGE_OP,
                MERGE_BLOCKS_OP,
                CREATE_PAGE_FROM_LINK_OP,
            ]
            .contains(&op_name)
        {
            return true;
        }
        let entity = EntityName::new(entity_name);
        self.dispatcher
            .operations()
            .into_iter()
            .any(|op| op.entity_name == entity && op.name == op_name)
    }

    async fn block_exists(&self, id: &EntityUri) -> Result<bool> {
        self.write_authority
            .as_ref()
            .context("this engine has no block write authority to ask for a block")?
            .block_exists(id)
            .await
            .map_err(|e| anyhow::anyhow!("asking the block write authority for {id}: {e}"))
    }

    async fn undo(&self) -> Result<UndoOutcome> {
        // One gesture runs alone from the staleness check to the commit, so no
        // other write lands between the check and the replay.
        let mut fence = self.admission.admit(Footprint::Fence);
        fence.released().await;
        self.sync_text_epochs().await?;
        // A superseded text marker is consumed without undoing anything, so
        // one gesture may have to walk past it to the step the user meant.
        // The loop is bounded by the stack: every iteration consumes an entry.
        let entry = loop {
            let peeked = match self.undo_stack.read().await.peek_undo().cloned() {
                Some(e) => e,
                None => return Ok(UndoOutcome::Empty),
            };
            if !peeked.is_text_epoch() {
                break peeked;
            }
            if let Some(outcome) = self.undo_text_epoch().await? {
                return Ok(outcome);
            }
        };

        self.take_step(HistoryLeg::Undo, entry).await
    }

    async fn redo(&self) -> Result<UndoOutcome> {
        let mut fence = self.admission.admit(Footprint::Fence);
        fence.released().await;
        self.sync_text_epochs().await?;
        let entry = loop {
            let peeked = match self.undo_stack.read().await.peek_redo().cloned() {
                Some(e) => e,
                None => return Ok(UndoOutcome::Empty),
            };
            if !peeked.is_text_epoch() {
                break peeked;
            }
            if let Some(outcome) = self.redo_text_epoch().await? {
                return Ok(outcome);
            }
        };

        self.take_step(HistoryLeg::Redo, entry).await
    }

    async fn can_undo(&self) -> bool {
        self.undo_stack.read().await.can_undo()
    }

    async fn can_redo(&self) -> bool {
        self.undo_stack.read().await.can_redo()
    }
}

#[cfg(test)]
mod instantiate_template_tests {
    use std::collections::HashMap;

    use super::*;
    use crate::core::sql_operation_provider::SqlOperationProvider;
    use crate::di::test_helpers::create_test_engine_with_providers;
    use crate::storage::BLOCK_WRITE_TABLE;

    /// A test engine with the `block` SQL operation provider registered,
    /// mirroring the `action_watcher` test harness. No Loro is wired, so SQL
    /// is the block write authority.
    async fn block_engine() -> Arc<BackendEngine> {
        create_test_engine_with_providers(":memory:".into(), |module| {
            module.with_operation_provider_factory(|backend| {
                let db_handle =
                    tokio::task::block_in_place(|| backend.blocking_read().handle().clone());
                Arc::new(SqlOperationProvider::new(
                    db_handle,
                    BLOCK_WRITE_TABLE.to_string(),
                    "block".to_string(),
                    "block".to_string(),
                    std::sync::Arc::new(holon_api::SystemClock),
                ))
            })
        })
        .await
        .unwrap()
    }

    /// [`block_engine`] whose provider stores tags, so a block can carry a
    /// shape.
    async fn tagging_block_engine() -> Arc<BackendEngine> {
        use crate::storage::schema_module::SchemaModule;
        create_test_engine_with_providers(":memory:".into(), |module| {
            module.with_operation_provider_factory(|backend| {
                let db_handle =
                    tokio::task::block_in_place(|| backend.blocking_read().handle().clone());
                Arc::new(SqlOperationProvider::with_edge_fields(
                    db_handle,
                    BLOCK_WRITE_TABLE.to_string(),
                    "block".to_string(),
                    "block".to_string(),
                    holon_turso::schema_modules::BlockSchemaModule.edge_fields(),
                    std::sync::Arc::new(holon_api::SystemClock),
                ))
            })
        })
        .await
        .unwrap()
    }

    /// A block given no `parent_id` is a top-level block under the root
    /// sentinel.
    async fn create_block(engine: &BackendEngine, fields: &[(&str, Value)]) {
        let mut params: StorageEntity = fields
            .iter()
            .map(|(k, v)| (Arc::from(*k), v.clone()))
            .collect();
        params
            .entry(Arc::from("parent_id"))
            .or_insert_with(|| Value::String(EntityUri::no_parent().to_string()));
        engine
            .execute_operation(&EntityName::new("block"), "create", params, OpOrigin::Sync)
            .await
            .unwrap();
    }

    /// Seed: target parent + a two-level template (root with marker props and
    /// a `{{date}}` slot, one child with a `{{mood}}` slot and a link mark).
    async fn seed_template(engine: &BackendEngine) {
        create_block(
            engine,
            &[
                ("id", Value::String("block:target".into())),
                ("content", Value::String("Target".into())),
            ],
        )
        .await;
        create_block(
            engine,
            &[
                ("id", Value::String("block:tpl".into())),
                ("content", Value::String("{{date}}".into())),
                ("template", Value::String("daily".into())),
                ("template_vars", Value::String("date, mood=neutral".into())),
            ],
        )
        .await;
        // Child content "see {{date}} now" with a bold mark on "see" (0..3).
        create_block(
            engine,
            &[
                ("id", Value::String("block:tpl-c1".into())),
                ("parent_id", Value::String("block:tpl".into())),
                ("content", Value::String("see {{date}} now".into())),
                (
                    "marks",
                    Value::String(r#"[{"start":0,"end":3,"kind":"Bold"}]"#.into()),
                ),
            ],
        )
        .await;
    }

    fn instantiate_params(context_key: &str, bindings: &[(&str, &str)]) -> StorageEntity {
        let mut params = StorageEntity::new();
        params.insert("template_id".into(), Value::String("block:tpl".into()));
        params.insert("target_parent".into(), Value::String("block:target".into()));
        params.insert("context_key".into(), Value::String(context_key.into()));
        if !bindings.is_empty() {
            params.insert(
                "bindings".into(),
                Value::Object(
                    bindings
                        .iter()
                        .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
                        .collect(),
                ),
            );
        }
        params
    }

    async fn instance_roots(engine: &BackendEngine) -> Vec<StorageEntity> {
        engine
            .db_handle()
            .query(
                "SELECT * FROM block_raw WHERE parent_id = 'block:target' AND id != 'block:tpl' \
                 ORDER BY id",
                HashMap::new(),
            )
            .await
            .unwrap()
    }

    fn str_field<'a>(row: &'a StorageEntity, key: &str) -> &'a str {
        match row.get(key) {
            Some(Value::String(s)) => s,
            other => panic!("field '{key}': expected string, got {other:?}"),
        }
    }

    /// Read a row's `properties` as a JSON object regardless of whether the
    /// query hands it back as a raw JSON string or an already-parsed
    /// `Value::Object` (`DbHandle::query` may do either).
    fn props_of(row: &StorageEntity) -> serde_json::Value {
        match row.get("properties") {
            Some(Value::String(s)) | Some(Value::Json(s)) => {
                serde_json::from_str(s).expect("properties is valid JSON")
            }
            Some(obj @ Value::Object(_)) => {
                serde_json::to_value(obj).expect("Value serialization is total")
            }
            other => panic!("properties: expected object or JSON string, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_malformed_optional_id_param_is_refused_naming_the_parameter() {
        let engine = block_engine().await;
        seed_template(&engine).await;
        let mut params = instantiate_params("k", &[]);
        params.insert("replace_block".into(), Value::String("a b".into()));

        let err = engine
            .execute_operation(
                &EntityName::new("block"),
                "instantiate_template",
                params,
                OpOrigin::User,
            )
            .await
            .expect_err("a malformed replace_block must be refused");
        let err = format!("{err:#}");
        assert!(
            err.contains("parameter 'replace_block'") && err.contains("\"a b\""),
            "{err}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn instantiate_is_idempotent_per_context_key_and_substitutes() {
        let engine = block_engine().await;
        seed_template(&engine).await;
        let entity = EntityName::new("block");

        let root_id = engine
            .execute_operation(
                &entity,
                "instantiate_template",
                instantiate_params("2026-07-12", &[("date", "2026-07-12")]),
                OpOrigin::Rule {
                    transition_id: "rule:test-template".into(),
                },
            )
            .await
            .unwrap();
        let Some(Value::String(root_id)) = root_id.response else {
            panic!("instantiate_template must return the instance root id");
        };

        // Same context key again → converged, still exactly one instance.
        engine
            .execute_operation(
                &entity,
                "instantiate_template",
                instantiate_params("2026-07-12", &[("date", "2026-07-12")]),
                OpOrigin::Rule {
                    transition_id: "rule:test-template".into(),
                },
            )
            .await
            .unwrap();
        let roots = instance_roots(&engine).await;
        assert_eq!(
            roots.len(),
            1,
            "re-fire with same context_key must converge"
        );
        let root = &roots[0];
        assert_eq!(str_field(root, "id"), root_id);
        assert_eq!(str_field(root, "content"), "2026-07-12", "substituted");
        let props = props_of(root);
        assert_eq!(props["instance_of"], "block:tpl");
        assert!(props.get("template").is_none(), "marker stripped");
        assert_eq!(
            props["_provenance"]["origin"], "rule",
            "creates carry rule provenance (C2a)"
        );

        // The child: substituted content, marks survived as real marks.
        let children = engine
            .db_handle()
            .query(
                &format!(
                    "SELECT * FROM block_raw WHERE parent_id = '{}'",
                    root_id.replace('\'', "''")
                ),
                HashMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(str_field(&children[0], "content"), "see 2026-07-12 now");
        let marks_json = match children[0].get("marks") {
            Some(Value::String(s)) | Some(Value::Json(s)) => s.clone(),
            Some(arr @ Value::Array(_)) => serde_json::to_string(arr).unwrap(),
            other => panic!("marks: expected array or JSON string, got {other:?}"),
        };
        let marks = holon_api::marks_from_json(&marks_json).unwrap();
        assert_eq!((marks[0].start, marks[0].end), (0, 3), "bold mark intact");

        // A different context key mints a second, distinct instance.
        engine
            .execute_operation(
                &entity,
                "instantiate_template",
                instantiate_params("2026-07-13", &[("date", "2026-07-13")]),
                OpOrigin::Rule {
                    transition_id: "rule:test-template".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            instance_roots(&engine).await.len(),
            2,
            "a new context_key is a new instance"
        );
    }

    /// Instance blocks minted by a template instantiation: everything in
    /// `block_raw` that is neither the seed target nor a template-definition
    /// block (`seed_template` seeds `block:target`, `block:tpl`,
    /// `block:tpl-c1`).
    async fn remaining_instance_blocks(engine: &BackendEngine) -> Vec<String> {
        engine
            .db_handle()
            .query(
                "SELECT id FROM block_raw WHERE id LIKE 'block:%' AND id NOT IN ('block:target', \
                 'block:tpl', 'block:tpl-c1') ORDER BY id",
                HashMap::new(),
            )
            .await
            .unwrap()
            .iter()
            .map(|row| str_field(row, "id").to_string())
            .collect()
    }

    /// composite-undo Inc0 (red-for-the-right-reason): `instantiate_template`
    /// is ONE user gesture, so ONE `undo()` must remove ALL instance
    /// blocks. Today the engine re-enters `execute_operation` per create
    /// and pushes N separate `UndoEntry`s (`run_instantiate_template`), so
    /// a single undo pops only the LAST create — the instance CHILD — and
    /// leaves the instance ROOT behind. Inc3's composite grouping makes
    /// instantiate push ONE `UndoEntry` (all creates grouped, inverse =
    /// leaf-first deletes) so one undo removes every instance block. RED
    /// until Inc3: the assertion below fails because the instance root
    /// survives the single undo.
    #[tokio::test(flavor = "multi_thread")]
    async fn instantiate_template_is_one_undo_gesture() {
        let engine = block_engine().await;
        seed_template(&engine).await;
        let entity = EntityName::new("block");

        // User origin so the constituent creates journal undo entries
        // (Rule/Sync/Ingest never push to the user history — ruling #1).
        engine
            .execute_operation(
                &entity,
                "instantiate_template",
                instantiate_params("undo-key", &[("date", "2026-07-12")]),
                OpOrigin::User,
            )
            .await
            .unwrap();

        // A two-node template ⇒ two instance blocks (root + child).
        let before = remaining_instance_blocks(&engine).await;
        assert_eq!(
            before.len(),
            2,
            "instantiation minted root + child; got {before:?}"
        );

        // ONE undo. It IS an observable change (a delete), so `Applied`.
        let outcome = engine.undo().await.unwrap();
        assert!(
            matches!(outcome, UndoOutcome::Applied),
            "the single undo of an instantiation must apply, got {outcome:?}"
        );

        // The whole gesture is gone after that one undo (Inc3 composite group).
        // Before Inc3 this was RED: instantiate pushed N per-create entries, so
        // one undo removed only the last-pushed CHILD and the instance ROOT
        // survived. The Inc3 begin/end_undo_group collapse makes one undo
        // remove ALL instance blocks (inverse = leaf-first deletes).
        let after = remaining_instance_blocks(&engine).await;
        assert!(
            after.is_empty(),
            "one undo must remove ALL instance blocks (instantiation is one gesture); \
             {} still present after a single undo: {after:?}",
            after.len()
        );
    }

    /// Inc3 (ruling #1): a Rule-origin instantiation mutates state (blocks are
    /// created) but journals NO undo entry — only User-origin ops enter the
    /// user history. The composite group opens and closes around the
    /// fan-out, but every per-create push is User-gated, so the group
    /// materializes NOTHING.
    #[tokio::test(flavor = "multi_thread")]
    async fn rule_origin_instantiation_journals_no_undo_entry() {
        let engine = block_engine().await;
        let block = EntityName::new("block");
        let rule = || OpOrigin::Rule {
            transition_id: "rule:test-template".into(),
        };
        let params = |fields: &[(&str, Value)]| -> StorageEntity {
            fields
                .iter()
                .map(|(k, v)| (Arc::from(*k), v.clone()))
                .collect()
        };
        // Seed the target + template under a non-User origin so the SEED itself
        // journals nothing (ruling #1) — this isolates the instantiate's own
        // journaling. `can_undo` is then a clean signal for the op under test.
        engine
            .execute_operation(
                &block,
                "create",
                params(&[
                    ("id", Value::String("block:target".into())),
                    ("content", Value::String("Target".into())),
                ]),
                OpOrigin::Sync,
            )
            .await
            .unwrap();
        engine
            .execute_operation(
                &block,
                "create",
                params(&[
                    ("id", Value::String("block:tpl".into())),
                    (
                        "parent_id",
                        Value::String(EntityUri::no_parent().to_string()),
                    ),
                    ("content", Value::String("{{date}}".into())),
                    ("template", Value::String("daily".into())),
                    ("template_vars", Value::String("date, mood=neutral".into())),
                ]),
                OpOrigin::Sync,
            )
            .await
            .unwrap();
        engine
            .execute_operation(
                &block,
                "create",
                params(&[
                    ("id", Value::String("block:tpl-c1".into())),
                    ("parent_id", Value::String("block:tpl".into())),
                    ("content", Value::String("see {{date}} now".into())),
                ]),
                rule(),
            )
            .await
            .unwrap();
        assert!(
            !engine.can_undo().await,
            "sanity: the rule-origin seed journals nothing"
        );

        engine
            .execute_operation(
                &block,
                "instantiate_template",
                instantiate_params("rule-key", &[("date", "2026-07-12")]),
                rule(),
            )
            .await
            .unwrap();

        // The instance blocks (root + child) were really created …
        assert_eq!(
            remaining_instance_blocks(&engine).await.len(),
            2,
            "rule-origin instantiation still mutates state"
        );
        // … but nothing is undoable: the group materialized no composite entry.
        assert!(
            !engine.can_undo().await,
            "a Rule-origin instantiation must journal NO undo entry (ruling #1)"
        );
    }

    /// A create from a peer or a file is not refused for the parent it leaves
    /// out, also where the engine cannot read blocks. Fixed cases, because
    /// these are all of them.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_create_from_outside_without_a_parent_arrives() {
        let reading = block_engine().await;
        let unread = DispatchingOperationEngine::new(
            reading.get_dispatcher(),
            Arc::new(holon_api::SystemClock),
        );
        let mut wrong = Vec::new();
        for (i, (reads, origin, null)) in [true, false]
            .into_iter()
            .flat_map(|reads| [OpOrigin::Sync, OpOrigin::Ingest].map(|origin| (reads, origin)))
            .flat_map(|(reads, origin)| [false, true].map(|null| (reads, origin.clone(), null)))
            .enumerate()
        {
            let id = format!("block:outside-{i}");
            let case = format!("reads {reads}, {origin:?}, null {null}");
            let mut params: StorageEntity = StorageEntity::new();
            params.insert("id".into(), Value::String(id.clone()));
            params.insert("content".into(), Value::String("kept text".into()));
            if null {
                params.insert("parent_id".into(), Value::Null);
            }
            let engine: &dyn OperationEngine = if reads { &*reading } else { &unread };
            let answer = engine
                .execute_operation(&EntityName::new("block"), "create", params, origin)
                .await;
            let there = ids_present(&reading, &[&id]).await;
            if answer.is_err() || there != 1 {
                wrong.push(format!("{case}: {there} there, {:?}", answer.err()));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// How many of `ids` currently exist in `block_raw`.
    async fn ids_present(engine: &BackendEngine, ids: &[&str]) -> usize {
        let quoted = ids
            .iter()
            .map(|i| format!("'{}'", i.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(", ");
        engine
            .db_handle()
            .query(
                &format!("SELECT id FROM block_raw WHERE id IN ({quoted})"),
                HashMap::new(),
            )
            .await
            .unwrap()
            .len()
    }

    /// A block-op with a single `id` param.
    fn id_op(entity: &str, op: &str, id: &str) -> Operation {
        let mut p = HashMap::new();
        p.insert("id".to_string(), Value::String(id.to_string()));
        Operation::new(entity, op, op, p)
    }

    /// Inc1 engine seam: `begin_undo_group` … `end_undo_group` collapses N
    /// User-origin dispatches into ONE composite undo entry, so a single undo
    /// reverses the whole group. This is the seam Inc3's instantiate migration
    /// rides on.
    #[tokio::test(flavor = "multi_thread")]
    async fn begin_end_undo_group_is_one_undo_gesture() {
        let engine = block_engine().await;
        let entity = EntityName::new("block");
        let create = |id: &str, content: &str| {
            let mut p = StorageEntity::new();
            p.insert("id".into(), Value::String(id.to_string()));
            p.insert("content".into(), Value::String(content.to_string()));
            p.insert("parent_id".into(), Value::String("block:home".into()));
            p
        };
        create_block(
            &engine,
            &[
                ("id", Value::String("block:home".into())),
                ("content", Value::String("Home".into())),
            ],
        )
        .await;

        engine.begin_undo_group().await;
        engine
            .execute_operation(&entity, "create", create("block:g-a", "a"), OpOrigin::User)
            .await
            .unwrap();
        engine
            .execute_operation(&entity, "create", create("block:g-b", "b"), OpOrigin::User)
            .await
            .unwrap();
        engine.end_undo_group().await.unwrap();

        assert_eq!(
            ids_present(&engine, &["block:g-a", "block:g-b"]).await,
            2,
            "both grouped creates landed"
        );
        assert!(engine.can_undo().await);

        // ONE undo reverses the WHOLE group.
        let outcome = engine.undo().await.unwrap();
        assert!(matches!(outcome, UndoOutcome::Applied));
        assert_eq!(
            ids_present(&engine, &["block:g-a", "block:g-b"]).await,
            0,
            "one undo removed BOTH grouped blocks"
        );
        assert!(
            !engine.can_undo().await,
            "the group was ONE entry — nothing left to undo"
        );
    }

    /// The reason of an undo that drops its step.
    async fn dropped(engine: &BackendEngine) -> String {
        let outcome = engine.undo().await.expect("a failed step is an outcome");
        let UndoOutcome::StaleDropped { reason } = outcome else {
            panic!("expected the step dropped, got {outcome:?}");
        };
        reason
    }

    /// Where a drawn step fails.
    #[derive(Clone, Copy, Debug)]
    enum Failure {
        /// The shape gate refuses the step before its first part.
        Refused,
        /// The part itself fails, after the parts before it.
        AtPart,
        /// The state that the step left behind cannot be read.
        Unreadable,
    }

    struct FailingReader;

    #[async_trait]
    impl UndoStateReader for FailingReader {
        async fn field_value(&self, entity: &EntityUri, field: &str) -> Result<Option<Value>> {
            anyhow::bail!("no read of {entity}.{field}")
        }
    }

    /// Every stored block with its text.
    async fn stored_texts(engine: &BackendEngine) -> Vec<(Value, Value)> {
        let sql = "SELECT id, content FROM block_raw ORDER BY id";
        let rows = engine.db_handle().query(sql, HashMap::new()).await;
        rows.expect("read the blocks")
            .into_iter()
            .map(|row| (row["id"].clone(), row["content"].clone()))
            .collect()
    }

    /// The parts of a step, the part that fails, and whether the list can be
    /// saved after its press.
    type DrawnStep = (usize, Option<(usize, Failure)>, bool);

    /// Keeps the last list that it did not refuse.
    struct KeepingStore {
        refusing: RefusingStore,
        kept: std::sync::Mutex<Option<String>>,
    }

    #[async_trait]
    impl holon_core::UndoStore for KeepingStore {
        async fn load(&self) -> Result<Option<String>> {
            Ok(self.kept.lock().expect("the kept list").clone())
        }
        async fn save(&self, json: &str, seq: i64) -> Result<()> {
            self.refusing.save(json, seq).await?;
            *self.kept.lock().expect("the kept list") = Some(json.to_string());
            Ok(())
        }
    }

    fn drawn_steps() -> impl proptest::strategy::Strategy<Value = Vec<DrawnStep>> {
        use proptest::prelude::*;
        let failure =
            proptest::sample::select(vec![Failure::Refused, Failure::AtPart, Failure::Unreadable]);
        let step = (1usize..=4).prop_flat_map(move |parts| {
            (
                Just(parts),
                proptest::option::of((0..parts, failure.clone())),
                any::<bool>(),
            )
        });
        proptest::collection::vec(step, 1..=4)
    }

    /// The page the drawn steps create their blocks in.
    const HOME: &str = "block:home";

    async fn seed_home(engine: &BackendEngine) {
        let params: StorageEntity = [
            ("id", Value::String(HOME.to_string())),
            ("content", Value::String("Home".to_string())),
            (
                "parent_id",
                Value::String(EntityUri::no_parent().to_string()),
            ),
            ("tags", Value::Array(vec![holon_api::PAGE_TAG.into()])),
        ]
        .into_iter()
        .map(|(k, v)| (Arc::from(k), v))
        .collect();
        engine
            .execute_operation(&EntityName::new("block"), "create", params, OpOrigin::Sync)
            .await
            .expect("create the home page");
    }

    /// Presses undo (or redo) through `steps` and once more. Each step fails
    /// as drawn, leaves its list with a notice of both halves, and the press
    /// after it takes the next step. A restart then counts the steps of the
    /// last saved list, and no press replays one of them.
    async fn press_through(leg: HistoryLeg, steps: &[DrawnStep]) {
        let engine = block_engine().await;
        seed_home(&engine).await;
        let store = Arc::new(KeepingStore {
            refusing: RefusingStore(false.into()),
            kept: Default::default(),
        });
        let start = || async {
            DispatchingOperationEngine::new_persistent(
                engine.get_dispatcher(),
                Arc::new(FailingReader),
                store.clone(),
                Arc::new(holon_api::SystemClock),
            )
            .await
            .expect("start the engine")
        };
        let history = start().await;
        let id = |k: usize, i: usize| format!("block:s{k}-{i}");
        let create = |id: String| {
            let params = [
                ("id".to_string(), Value::String(id.clone())),
                ("content".to_string(), Value::String(id)),
                ("parent_id".to_string(), Value::String(HOME.to_string())),
            ];
            Operation::from_params(EntityName::new("block"), "create", "create", params)
        };
        for (k, &(parts, failure, _)) in steps.iter().enumerate() {
            for i in 0..parts {
                let params = create(id(k, i)).params;
                let params: StorageEntity =
                    params.into_iter().map(|(k, v)| (Arc::from(k), v)).collect();
                engine
                    .execute_operation(&EntityName::new("block"), "create", params, OpOrigin::Sync)
                    .await
                    .expect("create a block");
            }
            let mut ops: Vec<Operation> = (0..parts).map(|i| create(id(k, i))).collect();
            let mut inverse_ops: Vec<Operation> = (0..parts)
                .map(|i| id_op("block", "delete", &id(k, i)))
                .collect();
            let replayed = match leg {
                HistoryLeg::Undo => &mut inverse_ops,
                HistoryLeg::Redo => &mut ops,
            };
            match failure {
                Some((at, Failure::Refused)) => {
                    replayed[at] = Operation::new("block", "delete", "Delete", HashMap::new());
                }
                Some((at, Failure::AtPart)) => {
                    replayed[at] =
                        Operation::new("block", "rewrite_link_resolution", "", HashMap::new());
                }
                Some((_, Failure::Unreadable)) | None => {}
            }
            let unreadable = match failure {
                Some((at, Failure::Unreadable)) => Precondition {
                    fields: vec![holon_core::FieldFingerprint {
                        entity_id: EntityUri::parse(&id(k, at)).expect("a block id"),
                        field: "content".to_string(),
                        expected: Value::String(id(k, at)),
                    }],
                },
                _ => Precondition::default(),
            };
            let (before_undo, before_redo) = match leg {
                HistoryLeg::Undo => (unreadable, Precondition::default()),
                HistoryLeg::Redo => (Precondition::default(), unreadable),
            };
            let entry = UndoEntry::of_ops(
                ops,
                inverse_ops,
                OpOrigin::User,
                0,
                before_undo,
                before_redo,
            );
            history.push_undo_entry_for_test(entry).await;
        }
        let mut order: Vec<usize> = (0..steps.len()).rev().collect();
        if let HistoryLeg::Redo = leg {
            for _ in steps {
                assert_eq!(history.undo().await.expect("undo"), UndoOutcome::Applied);
            }
            order.reverse();
        }
        // The steps that undo and redo have in memory, and in the saved list.
        let mut in_undo = match leg {
            HistoryLeg::Undo => steps.len(),
            HistoryLeg::Redo => 0,
        };
        let mut saved = 0;
        for k in order {
            let (parts, failure, refuses) = steps[k];
            store.refusing.0.store(refuses, Ordering::SeqCst);
            let before = stored_texts(&engine).await;
            let outcome = match leg {
                HistoryLeg::Undo => history.undo().await,
                HistoryLeg::Redo => history.redo().await,
            };
            match (leg, failure) {
                (HistoryLeg::Undo, _) => in_undo -= 1,
                (HistoryLeg::Redo, None) => in_undo += 1,
                (HistoryLeg::Redo, Some(_)) => {}
            }
            if !refuses {
                saved = in_undo;
            }
            let done = match failure {
                None => parts,
                Some((at, Failure::AtPart)) => at,
                Some((_, Failure::Refused | Failure::Unreadable)) => 0,
            };
            if done == 0 {
                assert_eq!(stored_texts(&engine).await, before, "step {k} of {steps:?}");
            }
            for i in 0..parts {
                let there = ids_present(&engine, &[&id(k, i)]).await == 1;
                let replayed = there == matches!(leg, HistoryLeg::Redo);
                assert_eq!(replayed, i < done, "part {i} of step {k} of {steps:?}");
            }
            match (failure, outcome) {
                (None, Ok(UndoOutcome::Applied)) if !refuses => {}
                (None, Err(e)) if refuses => {
                    assert!(
                        e.to_string().contains(REFUSAL),
                        "step {k} of {steps:?}: {e:#}"
                    );
                }
                (Some(_), Ok(UndoOutcome::StaleDropped { reason })) => {
                    let past = leg.past();
                    let mut names = match leg {
                        HistoryLeg::Undo => vec!["\"Delete\""; parts],
                        HistoryLeg::Redo => vec!["\"Create\""; parts],
                    };
                    match failure {
                        Some((at, Failure::AtPart)) => names[at] = "\"Rewrite Link Resolution\"",
                        Some((at, Failure::Refused)) => names[at] = "\"Delete\"",
                        Some((_, Failure::Unreadable)) | None => {}
                    }
                    // A step is named by its first forward part.
                    let step = match leg {
                        HistoryLeg::Undo => "\"Create\"",
                        HistoryLeg::Redo => names[0],
                    };
                    let halves = if done == 0 {
                        format!("no part of it was {past}")
                    } else {
                        let (first, rest) = names.split_at(done);
                        format!(
                            "{past}: {}; not {past}: {}",
                            first.join(", "),
                            rest.join(", ")
                        )
                    };
                    let notice = format!("{step} failed; {halves}; cause: ");
                    assert!(
                        reason.starts_with(&notice),
                        "step {k} of {steps:?}: {reason}\nwanted: {notice}"
                    );
                    assert_eq!(
                        reason.contains(REFUSAL),
                        refuses,
                        "the save after step {k} of {steps:?}: {reason}"
                    );
                }
                (_, other) => panic!("step {k} of {steps:?} gives {other:?}"),
            }
        }
        let last = match leg {
            HistoryLeg::Undo => history.undo().await,
            HistoryLeg::Redo => history.redo().await,
        };
        assert_eq!(last.expect("one more press"), UndoOutcome::Empty);

        store.refusing.0.store(false, Ordering::SeqCst);
        let before = stored_texts(&engine).await;
        let restarted = start().await;
        assert_eq!(
            restarted.discarded_at_boot(),
            saved,
            "restart after {steps:?}"
        );
        assert_eq!(restarted.undo().await.expect("undo"), UndoOutcome::Empty);
        assert_eq!(restarted.redo().await.expect("redo"), UndoOutcome::Empty);
        assert_eq!(
            stored_texts(&engine).await,
            before,
            "restart after {steps:?}"
        );
    }

    const REFUSAL: &str = "undo_log save: database or disk is full";

    /// The fixed steps hold each failure at the first, a middle and the last
    /// part, above a step that runs, with a list that can be saved and one that
    /// cannot.
    #[test]
    fn a_failing_step_leaves_its_list_and_the_next_press_takes_the_next_step() {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        for leg in [HistoryLeg::Undo, HistoryLeg::Redo] {
            for failure in [Failure::Refused, Failure::AtPart, Failure::Unreadable] {
                for at in 0..3 {
                    for refuses in [false, true] {
                        let failing = (3, Some((at, failure)), refuses);
                        let runs = (1, None, false);
                        runtime.block_on(press_through(leg, &[runs, failing, runs]));
                        runtime.block_on(press_through(leg, &[failing, runs]));
                    }
                }
            }
        }
        let config = proptest::test_runner::Config {
            cases: 24,
            failure_persistence: None,
            ..Default::default()
        };
        proptest::proptest!(config, |(steps in drawn_steps(), redo: bool)| {
            let leg = if redo { HistoryLeg::Redo } else { HistoryLeg::Undo };
            runtime.block_on(press_through(leg, &steps));
        });
    }

    struct RefusingStore(std::sync::atomic::AtomicBool);

    #[async_trait]
    impl holon_core::UndoStore for RefusingStore {
        async fn load(&self) -> Result<Option<String>> {
            Ok(None)
        }
        async fn save(&self, _: &str, _: i64) -> Result<()> {
            anyhow::ensure!(
                !self.0.load(std::sync::atomic::Ordering::SeqCst),
                "undo_log save: database or disk is full"
            );
            Ok(())
        }
    }

    struct NoReader;

    #[async_trait]
    impl UndoStateReader for NoReader {
        async fn field_value(&self, _: &EntityUri, _: &str) -> Result<Option<Value>> {
            Ok(None)
        }
    }

    /// v2528: a step of `parts` parts fails at part `at` while the list cannot
    /// be saved. Either the step is still there, or the person hears both
    /// halves.
    async fn v2528_failing_step(
        redo: bool,
        parts: usize,
        at: usize,
        save_fails: bool,
    ) -> Option<String> {
        let engine = block_engine().await;
        let store = Arc::new(RefusingStore(false.into()));
        let history = DispatchingOperationEngine::new_persistent(
            engine.get_dispatcher(),
            Arc::new(NoReader),
            store.clone(),
            Arc::new(holon_api::SystemClock),
        )
        .await
        .expect("engine");
        seed_home(&engine).await;
        let id = |i: usize| format!("block:v{i}");
        let create = |i: usize| {
            let params = [
                ("id".to_string(), Value::String(id(i))),
                ("content".to_string(), Value::String(id(i))),
                ("parent_id".to_string(), Value::String(HOME.to_string())),
            ];
            Operation::from_params(EntityName::new("block"), "create", "create", params)
        };
        for i in 0..parts {
            let params: StorageEntity = create(i)
                .params
                .into_iter()
                .map(|(k, v)| (Arc::from(k), v))
                .collect();
            engine
                .execute_operation(&EntityName::new("block"), "create", params, OpOrigin::Sync)
                .await
                .expect("create");
        }
        let mut ops: Vec<Operation> = (0..parts).map(create).collect();
        let mut inverse: Vec<Operation> = (0..parts)
            .map(|i| id_op("block", "delete", &id(i)))
            .collect();
        let bad = Operation::new("block", "rewrite_link_resolution", "", HashMap::new());
        if redo {
            ops[at] = bad
        } else {
            inverse[at] = bad
        }
        let entry = UndoEntry::of_ops(
            ops,
            inverse,
            OpOrigin::User,
            0,
            Precondition::default(),
            Precondition::default(),
        );
        history.push_undo_entry_for_test(entry).await;
        if redo {
            assert_eq!(history.undo().await.expect("undo"), UndoOutcome::Applied);
        }
        store
            .0
            .store(save_fails, std::sync::atomic::Ordering::SeqCst);
        let outcome = if redo {
            history.redo().await
        } else {
            history.undo().await
        };
        let still_there = if redo {
            history.can_redo().await
        } else {
            history.can_undo().await
        };
        let said = match &outcome {
            Ok(UndoOutcome::StaleDropped { reason }) => reason.clone(),
            Ok(other) => format!("{other:?}"),
            Err(e) => format!("{e:#}"),
        };
        let gone = (0..parts).map(id).collect::<Vec<_>>();
        let there = ids_present(
            &engine,
            &gone.iter().map(String::as_str).collect::<Vec<_>>(),
        )
        .await;
        let named = said.contains("failed;") || said.contains("Rewrite Link");
        (!still_there && !named).then(|| {
            format!("redo {redo}, part {at} of {parts}, save fails {save_fails}: step gone, {there} of {parts} blocks there, the person reads: {said}")
        })
    }

    #[test]
    fn v2528_a_step_that_leaves_its_list_is_named_also_when_the_list_cannot_be_saved() {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let mut red = Vec::new();
        for redo in [false, true] {
            for save_fails in [false, true] {
                for at in 0..3 {
                    red.extend(runtime.block_on(v2528_failing_step(redo, 3, at, save_fails)));
                }
            }
        }
        assert!(
            red.is_empty(),
            "v2528 {} of 12 red:\n{}",
            red.len(),
            red.join("\n")
        );
        use proptest::prelude::*;
        let config = proptest::test_runner::Config {
            cases: 24,
            failure_persistence: None,
            ..Default::default()
        };
        proptest::proptest!(config, |((parts, at) in (1usize..=4).prop_flat_map(|p| (Just(p), 0..p)), redo: bool, save_fails: bool)| {
            let red = runtime.block_on(v2528_failing_step(redo, parts, at, save_fails));
            proptest::prop_assert!(red.is_none(), "{red:?}");
        });
    }

    /// Amendment 2: a composite undo that fails PART-WAY through its inverses
    /// stops loud and names the failing inverse index (never a silent
    /// half-undo). Forced with a hand-crafted entry because the SQL
    /// provider's cascade-delete and idempotent-create cannot naturally
    /// fail on a well-formed tree.
    #[tokio::test(flavor = "multi_thread")]
    async fn partial_failure_mid_composite_undo_names_the_failing_inverse_index() {
        let engine = block_engine().await;
        // A real block so the FIRST inverse succeeds (is deleted).
        create_block(
            &engine,
            &[
                ("id", Value::String("block:keep".into())),
                ("content", Value::String("k".into())),
            ],
        )
        .await;

        // inverse[0] deletes a real block (ok); inverse[1] is a
        // `rewrite_link_resolution` with no `from` ⇒ the provider rejects it
        // loud. The shape gate admits the plan (a link rewrite changes no
        // block), so the failure happens mid-replay: undo() must stop at 1.
        let entry = UndoEntry {
            kind: holon_core::EntryKind::Ops {
                ops: vec![id_op("block", "create", "block:keep")],
                inverse_ops: vec![
                    id_op("block", "delete", "block:keep"),
                    Operation::new(
                        "block",
                        "rewrite_link_resolution",
                        "Rewrite",
                        HashMap::new(),
                    ),
                ],
            },
            origin: OpOrigin::User,
            group_id: 0,
            precondition: Precondition::default(),
            redo_precondition: Precondition::default(),
        };
        engine.push_undo_entry_for_test(entry).await;

        let msg = dropped(&engine).await;
        assert!(
            msg.contains("undone: \"Delete\"; not undone: \"Rewrite Link Resolution\""),
            "the notice must name both halves: {msg}"
        );
        assert!(
            msg.contains("missing 'from' parameter"),
            "error must carry the underlying cause: {msg}"
        );
        // Disclosed partial state: inverse[0] applied before the failure.
        assert_eq!(
            ids_present(&engine, &["block:keep"]).await,
            0,
            "the earlier inverse applied before the failure (partial undo, disclosed)"
        );
    }

    /// An inverse the shape gate cannot even simulate refuses the WHOLE undo
    /// before any inverse runs: nothing is half-applied.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unsimulatable_inverse_refuses_the_whole_undo() {
        let engine = block_engine().await;
        create_block(
            &engine,
            &[
                ("id", Value::String("block:keep".into())),
                ("content", Value::String("k".into())),
            ],
        )
        .await;
        let entry = UndoEntry {
            kind: holon_core::EntryKind::Ops {
                ops: vec![id_op("block", "create", "block:keep")],
                inverse_ops: vec![
                    id_op("block", "delete", "block:keep"),
                    Operation::new("block", "delete", "Delete", HashMap::new()),
                ],
            },
            origin: OpOrigin::User,
            group_id: 0,
            precondition: Precondition::default(),
            redo_precondition: Precondition::default(),
        };
        engine.push_undo_entry_for_test(entry).await;

        let msg = dropped(&engine).await;
        assert!(msg.contains("no part of it was undone"), "{msg}");
        assert!(msg.contains("could not be simulated"), "{msg}");
        assert_eq!(
            ids_present(&engine, &["block:keep"]).await,
            1,
            "no inverse ran"
        );
    }

    /// An undo whose result would break a tagged shape is dropped like a
    /// stale one, so the press after it reaches the step below.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_shape_refused_undo_is_dropped_and_the_next_undo_runs() {
        let engine = tagging_block_engine().await;
        for (id, parent, extra) in [
            (
                "block:d",
                EntityUri::no_parent().to_string(),
                vec![
                    ("task_state", Value::String("?".into())),
                    ("tags", Value::Array(vec![Value::String("decision".into())])),
                ],
            ),
            (
                "block:d-a",
                "block:d".to_string(),
                vec![(
                    "properties",
                    Value::Object(HashMap::from([(
                        "option".to_string(),
                        Value::String("a".into()),
                    )])),
                )],
            ),
            ("block:keep", EntityUri::no_parent().to_string(), vec![]),
        ] {
            let mut params: StorageEntity = HashMap::from([
                (Arc::from("id"), Value::String(id.into())),
                (Arc::from("parent_id"), Value::String(parent)),
                (Arc::from("content"), Value::String(id.into())),
            ]);
            params.extend(extra.into_iter().map(|(k, v)| (Arc::from(k), v)));
            engine
                .execute_operation(&EntityName::new("block"), "create", params, OpOrigin::Sync)
                .await
                .unwrap_or_else(|e| panic!("seed {id}: {e:#}"));
        }
        let entry = |created: &str| UndoEntry {
            kind: holon_core::EntryKind::Ops {
                ops: vec![id_op("block", "create", created)],
                inverse_ops: vec![id_op("block", "delete", created)],
            },
            origin: OpOrigin::User,
            group_id: 0,
            precondition: Precondition::default(),
            redo_precondition: Precondition::default(),
        };
        engine.push_undo_entry_for_test(entry("block:keep")).await;
        engine.push_undo_entry_for_test(entry("block:d-a")).await;

        match engine.undo().await.expect("a refused step is an outcome") {
            UndoOutcome::StaleDropped { reason } => {
                assert!(reason.contains("DC1"), "{reason}")
            }
            other => panic!("expected the refused step dropped, got {other:?}"),
        }
        assert_eq!(ids_present(&engine, &["block:d-a"]).await, 1);
        assert_eq!(
            engine.undo().await.expect("the step below runs"),
            UndoOutcome::Applied
        );
        assert_eq!(ids_present(&engine, &["block:keep"]).await, 0);
    }

    /// A write that arrives between a plan's judgement and its ops waits for
    /// the plan, then is judged against what the plan left.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_racing_a_judged_plan_is_judged_after_it() {
        let engine = tagging_block_engine().await;
        for (id, parent, option) in [
            ("block:d", EntityUri::no_parent().to_string(), None),
            ("block:d-a", "block:d".to_string(), Some("a")),
            ("block:d-b", "block:d".to_string(), Some("b")),
        ] {
            let mut params: StorageEntity = HashMap::from([
                (Arc::from("id"), Value::String(id.into())),
                (Arc::from("parent_id"), Value::String(parent)),
                (Arc::from("content"), Value::String(id.into())),
            ]);
            match option {
                Some(key) => params.insert(
                    Arc::from("properties"),
                    Value::Object(HashMap::from([(
                        "option".to_string(),
                        Value::String(key.into()),
                    )])),
                ),
                None => {
                    params.insert(Arc::from("task_state"), Value::String("?".into()));
                    params.insert(
                        Arc::from("tags"),
                        Value::Array(vec![Value::String("decision".into())]),
                    )
                }
            };
            engine
                .execute_operation(&EntityName::new("block"), "create", params, OpOrigin::Sync)
                .await
                .unwrap_or_else(|e| panic!("seed {id}: {e:#}"));
        }
        let delete = |id: &str| -> StorageEntity {
            HashMap::from([(Arc::from("id"), Value::String(id.into()))])
        };
        let (judged_tx, judged_rx) = tokio::sync::oneshot::channel::<()>();
        let (landed_tx, landed_rx) = tokio::sync::oneshot::channel::<()>();
        let racer = tokio::spawn({
            let engine = engine.clone();
            let delete_b = delete("block:d-b");
            async move {
                judged_rx.await.expect("the plan was judged");
                let outcome = engine
                    .execute_operation(
                        &EntityName::new("block"),
                        "delete",
                        delete_b,
                        OpOrigin::User,
                    )
                    .await;
                let _ = landed_tx.send(());
                outcome
            }
        });
        engine
            .execute_judged(
                &[id_op("block", "delete", "block:d-a")],
                &OpOrigin::User,
                async {
                    judged_tx.send(()).expect("the racer waits");
                    let _ = tokio::time::timeout(std::time::Duration::from_millis(500), landed_rx)
                        .await;
                    engine
                        .execute_operation(
                            &EntityName::new("block"),
                            "delete",
                            delete("block:d-a"),
                            OpOrigin::User,
                        )
                        .await
                        .map(drop)
                },
            )
            .await
            .expect("the plan alone leaves option b");
        let raced = racer.await.expect("the racer ran");
        let refusal = format!(
            "{:#}",
            raced.expect_err("deleting the last option is refused")
        );
        assert!(refusal.contains("DC1"), "{refusal}");
        assert_eq!(ids_present(&engine, &["block:d-b"]).await, 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn missing_binding_fails_loud_and_creates_nothing() {
        let engine = block_engine().await;
        seed_template(&engine).await;

        let err = engine
            .execute_operation(
                &EntityName::new("block"),
                "instantiate_template",
                instantiate_params("k1", &[]),
                OpOrigin::User,
            )
            .await
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("missing bindings"), "got: {msg}");
        assert!(msg.contains("date"), "got: {msg}");
        assert_eq!(
            instance_roots(&engine).await.len(),
            0,
            "failed instantiation must create nothing"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nonexistent_target_parent_fails_loud_and_creates_nothing() {
        let engine = block_engine().await;
        // Seed the template subtree (block:tpl + child) but NOT the target
        // parent — instantiate into a bogus parent must fail loud.
        seed_template_without_target(&engine).await;

        let err = engine
            .execute_operation(
                &EntityName::new("block"),
                "instantiate_template",
                instantiate_params("k1", &[("date", "2026-07-12")]),
                OpOrigin::User,
            )
            .await
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("block:target"),
            "error must name the missing parent; got: {msg}"
        );
        assert!(
            msg.contains("target_parent"),
            "error must mention target_parent; got: {msg}"
        );
        assert_eq!(
            instance_roots(&engine).await.len(),
            0,
            "bogus-parent instantiation must create nothing"
        );
    }

    /// SEVERE-data-loss guard: an org-parsed template block carries its `:ID:`
    /// as an "ID" property. If that copies into the instance, the instance
    /// claims the template's id — on org writeback+reload the duplicate `:ID:`
    /// collides and empties the template file. The instance must carry NO "ID".
    #[tokio::test(flavor = "multi_thread")]
    async fn instance_never_carries_template_org_id() {
        let engine = block_engine().await;
        create_block(
            &engine,
            &[
                ("id", Value::String("block:target".into())),
                ("content", Value::String("Target".into())),
            ],
        )
        .await;
        // Template block WITH an org "ID" property, exactly as the org parser
        // lifts `:ID:` (block_params.rs): the bare id.
        create_block(
            &engine,
            &[
                ("id", Value::String("block:tpl".into())),
                ("content", Value::String("body".into())),
                (
                    "properties",
                    Value::String(
                        r#"{"template":"daily","template_vars":"","ID":"tpl","keep":"y"}"#.into(),
                    ),
                ),
            ],
        )
        .await;

        engine
            .execute_operation(
                &EntityName::new("block"),
                "instantiate_template",
                instantiate_params("k1", &[]),
                OpOrigin::User,
            )
            .await
            .unwrap();

        let roots = instance_roots(&engine).await;
        assert_eq!(roots.len(), 1);
        let props = props_of(&roots[0]);
        assert!(
            props.get("ID").is_none(),
            "instance must NOT carry the template's org ID (org-roundtrip destruction); got {props:?}"
        );
        assert_eq!(props["keep"], "y", "non-identity properties still copy");
        assert_eq!(props["instance_of"], "block:tpl");
    }

    async fn block_exists(engine: &BackendEngine, id: &str) -> bool {
        !engine
            .db_handle()
            .query(
                &format!(
                    "SELECT id FROM block_raw WHERE id = '{}'",
                    id.replace('\'', "''")
                ),
                HashMap::new(),
            )
            .await
            .unwrap()
            .is_empty()
    }

    /// Empty→in-place placement: `replace_block` deletes the empty block the
    /// instance supersedes, AFTER the instance is created.
    #[tokio::test(flavor = "multi_thread")]
    async fn replace_block_deletes_empty_target_after_instantiation() {
        let engine = block_engine().await;
        seed_template(&engine).await;
        // The empty bullet the user triggered the picker on.
        create_block(
            &engine,
            &[
                ("id", Value::String("block:empty".into())),
                ("parent_id", Value::String("block:target".into())),
                ("content", Value::String("".into())),
            ],
        )
        .await;

        let mut params = instantiate_params("k1", &[("date", "2026-07-12")]);
        params.insert("replace_block".into(), Value::String("block:empty".into()));
        engine
            .execute_operation(
                &EntityName::new("block"),
                "instantiate_template",
                params,
                OpOrigin::User,
            )
            .await
            .unwrap();

        assert!(
            !block_exists(&engine, "block:empty").await,
            "the empty block must be deleted (replaced in place)"
        );
        assert_eq!(
            instance_roots(&engine).await.len(),
            1,
            "exactly one instance root created under the parent"
        );
    }

    /// A `replace_block` pointing at a nonexistent block fails loud and creates
    /// nothing — the pre-create existence check.
    #[tokio::test(flavor = "multi_thread")]
    async fn replace_block_nonexistent_fails_loud_and_creates_nothing() {
        let engine = block_engine().await;
        seed_template(&engine).await;

        let mut params = instantiate_params("k1", &[("date", "2026-07-12")]);
        params.insert("replace_block".into(), Value::String("block:ghost".into()));
        let err = engine
            .execute_operation(
                &EntityName::new("block"),
                "instantiate_template",
                params,
                OpOrigin::User,
            )
            .await
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("replace_block"), "got: {msg}");
        assert!(msg.contains("block:ghost"), "got: {msg}");
        assert_eq!(
            instance_roots(&engine).await.len(),
            0,
            "must create nothing when replace_block is bogus"
        );
    }

    /// Like `seed_template` but does NOT create `block:target` — used for
    /// bogus-parent tests.
    async fn seed_template_without_target(engine: &BackendEngine) {
        create_block(
            engine,
            &[
                ("id", Value::String("block:tpl".into())),
                ("content", Value::String("{{date}}".into())),
                ("template", Value::String("daily".into())),
                ("template_vars", Value::String("date, mood=neutral".into())),
            ],
        )
        .await;
        create_block(
            engine,
            &[
                ("id", Value::String("block:tpl-c1".into())),
                ("parent_id", Value::String("block:tpl".into())),
                ("content", Value::String("see {{date}} now".into())),
                (
                    "marks",
                    Value::String(r#"[{"start":0,"end":3,"kind":"Bold"}]"#.into()),
                ),
            ],
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn advertised_in_available_operations() {
        let engine = block_engine().await;
        let ops = OperationEngine::available_operations(engine.as_ref(), "block").await;
        assert!(
            ops.iter().any(|op| op.name == "instantiate_template"),
            "instantiate_template must be discoverable (MCP/UI)"
        );
        assert!(
            OperationEngine::has_operation(engine.as_ref(), "block", "instantiate_template").await
        );
    }
}

#[cfg(test)]
mod provenance_stamp_tests {
    use super::*;

    fn params_with(fields: &[(&str, Value)]) -> StorageEntity {
        fields
            .iter()
            .map(|(k, v)| (Arc::from(*k), v.clone()))
            .collect()
    }

    #[test]
    fn create_op_gets_rule_provenance_stamped() {
        let params = params_with(&[("content", Value::String("hi".into()))]);
        let origin = OpOrigin::Rule {
            transition_id: "rule:journal".into(),
        };
        let stamped =
            stamp_params("create", params, &origin, 1234).expect("a plain create is stamped");

        let prov = stamped
            .get(PROVENANCE_PROPERTY)
            .expect("create op must carry a _provenance property");
        let parsed = ProvenanceStamp::from_value(prov).unwrap();
        assert_eq!(parsed.origin, "rule");
        assert_eq!(parsed.transition_id.as_deref(), Some("rule:journal"));
        assert_eq!(parsed.at_millis, 1234);
        // Original field preserved.
        assert!(stamped.contains_key("content"));
    }

    #[test]
    fn update_op_gets_agent_provenance_stamped() {
        let origin = OpOrigin::Agent {
            session_id: "mcp-session:s".into(),
            tool_call_id: "tool-call:c".into(),
        };
        let stamped = stamp_params("update", StorageEntity::default(), &origin, 7)
            .expect("a plain update is stamped");
        let parsed =
            ProvenanceStamp::from_value(stamped.get(PROVENANCE_PROPERTY).unwrap()).unwrap();
        assert_eq!(parsed.origin, "agent");
        assert_eq!(parsed.session_id.as_deref(), Some("mcp-session:s"));
        assert_eq!(parsed.tool_call_id.as_deref(), Some("tool-call:c"));
    }

    /// Ruling D5.a: the engine mints `_provenance`, so an authored one is a
    /// NAMED refusal at the write boundary — never a silent replacement, which
    /// would tell the author their attribution landed when it did not.
    #[test]
    fn an_authored_provenance_is_refused_by_name() {
        for op in PROVENANCE_STAMPED_OPS {
            let params = params_with(&[
                ("content", Value::String("hi".into())),
                (
                    PROVENANCE_PROPERTY,
                    Value::String("authored-by-hand".into()),
                ),
            ]);
            let err = stamp_params(op, params, &OpOrigin::User, 1)
                .expect_err("an authored _provenance must be REFUSED, not replaced");
            let msg = format!("{err:#}");
            assert!(
                msg.contains(PROVENANCE_PROPERTY) && msg.contains(op),
                "the refusal must name the offending key and the operation, got: {msg}"
            );
        }
    }

    #[test]
    fn a_removal_inside_a_properties_object_is_refused_by_name() {
        let params = params_with(&[
            ("id", Value::String("block:x".into())),
            ("field", Value::String("properties".into())),
            (
                "value",
                Value::Object(std::collections::HashMap::from([(
                    "owner".to_string(),
                    Value::REMOVED,
                )])),
            ),
        ]);
        let err = DispatchingOperationEngine::refuse_undrawable_property_key(
            &EntityName::new("block"),
            "set_field",
            &params,
        )
        .expect_err("a removal nested in an object is not a value");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("properties") && msg.contains("owner"),
            "the refusal must name the field and the key: {msg}"
        );
    }

    /// The SECOND route: `set_field` names the key in a param VALUE, so a
    /// refusal reading only param KEYS lets a FORGED stamp through — and a
    /// forged stamp is worse than a replaced one, because
    /// `history_store.rs` and the trust supervision view read it as
    /// authoritative.
    #[test]
    fn an_authored_provenance_via_set_field_is_refused_by_name() {
        let params = params_with(&[
            ("id", Value::String("block:x".into())),
            ("field", Value::String(PROVENANCE_PROPERTY.into())),
            ("value", Value::String("forged".into())),
        ]);
        let err = reject_engine_owned_keys("set_field", &params)
            .expect_err("set_field naming an engine-owned key must be REFUSED");
        let msg = format!("{err:#}");
        assert!(
            msg.contains(PROVENANCE_PROPERTY) && msg.contains("set_field"),
            "the refusal must name the offending key and the operation, got: {msg}"
        );
    }

    /// THIRD route, sub-shape (a): the key sits one level deeper, inside the
    /// property BAG named by `set_field("properties")`. `properties` IS a
    /// `block_raw` column, so this takes the direct-column branch and replaces
    /// the WHOLE blob — forged stamp included.
    #[test]
    fn a_provenance_inside_a_set_field_properties_bag_is_refused_by_name() {
        let params = params_with(&[
            ("id", Value::String("block:x".into())),
            ("field", Value::String("properties".into())),
            (
                "value",
                Value::String(r#"{"_provenance":{"origin":"forged"},"keep":"me"}"#.into()),
            ),
        ]);
        let err = reject_engine_owned_keys("set_field", &params)
            .expect_err("a reserved key inside the properties bag must be REFUSED");
        let msg = format!("{err:#}");
        assert!(
            msg.contains(PROVENANCE_PROPERTY) && msg.contains("set_field"),
            "the refusal must name the offending key and the operation, got: {msg}"
        );
    }

    /// THIRD route, sub-shape (b): a nested `properties` bag on `create`. The
    /// engine stamp wins the `or_insert_with` merge, so the authored key is
    /// SILENTLY DISCARDED — told-success-while-discarding, the exact shape
    /// D5.a refuses.
    #[test]
    fn a_provenance_inside_a_create_properties_bag_is_refused_by_name() {
        let mut bag = std::collections::HashMap::new();
        bag.insert(
            PROVENANCE_PROPERTY.to_string(),
            Value::String("forged".into()),
        );
        bag.insert("keep".to_string(), Value::String("me".into()));
        let params = params_with(&[
            ("content", Value::String("hi".into())),
            ("properties", Value::Object(bag)),
        ]);
        let err = reject_engine_owned_keys("create", &params)
            .expect_err("a reserved key inside a nested properties bag must be REFUSED");
        let msg = format!("{err:#}");
        assert!(
            msg.contains(PROVENANCE_PROPERTY) && msg.contains("create"),
            "the refusal must name the offending key and the operation, got: {msg}"
        );
    }

    /// An ordinary bag still passes — the refusal reads the bag's keys, it does
    /// not reject bags.
    #[test]
    fn an_ordinary_properties_bag_still_passes_the_boundary() {
        let params = params_with(&[
            ("content", Value::String("hi".into())),
            (
                "properties",
                Value::String(r#"{"COLLAPSED":"true","_drawer_order":"ID"}"#.into()),
            ),
        ]);
        reject_engine_owned_keys("create", &params)
            .expect("a bag naming no engine-owned key is an ordinary write");
    }

    /// A bag we cannot READ is refused, not waved through: "I could not tell"
    /// is not evidence of absence.
    #[test]
    fn an_unreadable_properties_bag_is_refused_rather_than_trusted() {
        let params = params_with(&[
            ("content", Value::String("hi".into())),
            ("properties", Value::String("not json at all {{{".into())),
        ]);
        let err = reject_engine_owned_keys("create", &params)
            .expect_err("an unreadable bag must be REFUSED");
        assert!(
            format!("{err:#}").contains("REFUSED"),
            "the refusal must say so plainly: {err:#}"
        );
    }

    /// The refusal is keyed on the EXACT spelling, not the `_` prefix: the org
    /// ingest path puts `_drawer_order` into create params
    /// (`holon-orgmode/src/block_params.rs:167`), so a prefix ban would refuse
    /// the vault's own write leg. Both routes, since both now read keys.
    #[test]
    fn other_underscored_keys_still_pass_the_boundary_on_both_routes() {
        let via_set_field = params_with(&[
            ("id", Value::String("block:x".into())),
            ("field", Value::String("_drawer_order".into())),
            ("value", Value::String("ID,COLLAPSED".into())),
        ]);
        reject_engine_owned_keys("set_field", &via_set_field)
            .expect("only engine-minted keys are reserved, whichever route names them");
    }

    #[test]
    fn a_parser_carrier_is_refused_unless_the_ingest_or_a_peer_writes_it() {
        let via_set_field = params_with(&[
            ("id", Value::String("block:x".into())),
            ("field", Value::String("_drawer_raw".into())),
            ("value", Value::String("not json".into())),
        ]);
        let in_a_bag = params_with(&[
            ("id", Value::String("block:x".into())),
            (
                "properties",
                Value::String(r#"{"_keyword_lines":"[]"}"#.into()),
            ),
        ]);
        for (op, params) in [("set_field", &via_set_field), ("update", &in_a_bag)] {
            let err = reject_parser_carriers(op, params, &OpOrigin::User)
                .expect_err("a user write of a parser carrier must be REFUSED");
            assert!(format!("{err:#}").contains("REFUSED"), "{err:#}");
            reject_parser_carriers(op, params, &OpOrigin::Ingest)
                .expect("the org ingest writes the carriers");
            reject_parser_carriers(op, params, &OpOrigin::Sync)
                .expect("a peer merge carries the carriers");
        }
    }

    #[test]
    fn an_agent_write_of_a_carrier_dense_patch_writes_is_refused() {
        let agent = OpOrigin::Agent {
            session_id: "s".into(),
            tool_call_id: "t".into(),
        };
        for carrier in ParsedCarrier::KEYS {
            let via_set_field = params_with(&[
                ("id", Value::String("block:x".into())),
                ("field", Value::String(carrier.into())),
                ("value", Value::String("[]".into())),
            ]);
            let via_create = params_with(&[
                ("id", Value::String("block:x".into())),
                (carrier, Value::String("[]".into())),
            ]);
            for (op, params) in [("set_field", &via_set_field), ("create", &via_create)] {
                let err = reject_parser_carriers(op, params, &agent)
                    .expect_err("an agent's raw carrier write must be REFUSED");
                assert!(format!("{err:#}").contains(carrier), "{err:#}");
            }
        }
    }

    fn parsed_row() -> holon_org_format::DenseBlock {
        let text = "* Row\n:PROPERTIES:\n:b: 1\n:a: 2\n:END:\n#+CAPTION: x\nbody\n";
        holon_org_format::parse_dense(text)
            .expect("dense text parses")
            .blocks
            .swap_remove(0)
    }

    #[test]
    fn parsed_carriers_join_a_create_and_name_a_set_field() {
        let row = parsed_row();
        let block = EntityName::new("block");
        let carriers = [row.drawer_order.clone(), row.keyword_lines.clone()];
        let create = with_parsed_carriers(
            &block,
            "create",
            params_with(&[("id", Value::String("block:x".into()))]),
            &carriers,
        )
        .expect("a create takes the carriers");
        for carrier in &carriers {
            assert_eq!(
                create.get(carrier.key()).and_then(|v| v.as_string()),
                carrier.value(),
                "{}",
                carrier.key()
            );
        }
        let set = with_parsed_carriers(
            &block,
            "set_field",
            params_with(&[("id", Value::String("block:x".into()))]),
            std::slice::from_ref(&row.keyword_lines),
        )
        .expect("a set_field names its carrier");
        assert_eq!(
            (
                set.get("field").and_then(|v| v.as_string()),
                set.get("value").and_then(|v| v.as_string()),
            ),
            (Some(row.keyword_lines.key()), row.keyword_lines.value())
        );
    }

    #[test]
    fn a_parsed_carrier_does_not_override_an_authored_field_or_join_another_op() {
        let row = parsed_row();
        let block = EntityName::new("block");
        let named = params_with(&[
            ("id", Value::String("block:x".into())),
            ("field", Value::String("content".into())),
            ("value", Value::String("v".into())),
        ]);
        let carrier = std::slice::from_ref(&row.drawer_order);
        with_parsed_carriers(&block, "set_field", named, carrier)
            .expect_err("the carrier names the field");
        let id = params_with(&[("id", Value::String("block:x".into()))]);
        with_parsed_carriers(&block, "update", id.clone(), carrier)
            .expect_err("only create and set_field write carriers");
        with_parsed_carriers(&EntityName::new("task"), "create", id, carrier)
            .expect_err("carriers are block properties");
    }

    #[test]
    fn a_file_drawer_in_a_bag_is_refused_unless_the_ingest_or_a_peer_writes_it() {
        let file_drawer = holon_org_format::org_props::FILE_PROPERTIES;
        let bag = format!(r#"{{"{file_drawer}":"garbage"}}"#);
        let in_a_bag = params_with(&[
            ("id", Value::String("block:x".into())),
            ("properties", Value::String(bag.clone())),
        ]);
        let bag_via_set_field = params_with(&[
            ("id", Value::String("block:x".into())),
            ("field", Value::String("properties".into())),
            ("value", Value::String(bag)),
        ]);
        let as_its_field = params_with(&[
            ("id", Value::String("block:x".into())),
            ("field", Value::String(file_drawer.into())),
            ("value", Value::String(r#"{"note":"v"}"#.into())),
        ]);
        for (op, params) in [("update", &in_a_bag), ("set_field", &bag_via_set_field)] {
            let err = reject_parser_carriers(op, params, &OpOrigin::User)
                .expect_err("a file drawer in a bag must be REFUSED");
            assert!(format!("{err:#}").contains(file_drawer), "{err:#}");
            reject_parser_carriers(op, params, &OpOrigin::Ingest)
                .expect("the org ingest writes the carriers");
            reject_parser_carriers(op, params, &OpOrigin::Sync)
                .expect("a peer merge carries the carriers");
        }
        reject_parser_carriers("set_field", &as_its_field, &OpOrigin::User)
            .expect("the page drawer is written as its own field");
    }

    #[test]
    fn other_underscored_keys_still_pass_the_boundary() {
        let params = params_with(&[
            ("_drawer_order", Value::String("ID,COLLAPSED".into())),
            ("_proposed_by", Value::String("agent".into())),
        ]);
        let stamped = stamp_params("create", params, &OpOrigin::User, 1)
            .expect("only engine-minted keys are reserved");
        assert!(stamped.contains_key("_drawer_order"));
        assert!(stamped.contains_key("_proposed_by"));
    }

    #[test]
    fn non_authoring_ops_are_not_stamped() {
        for op in ["set_field", "move_block", "split_block", "delete", "focus"] {
            let stamped = stamp_params(op, StorageEntity::default(), &OpOrigin::User, 1)
                .expect("a non-authoring op is passed through");
            assert!(
                !stamped.contains_key(PROVENANCE_PROPERTY),
                "op '{op}' must not be provenance-stamped (covered by the history relation)"
            );
        }
    }

    fn delta(entity: &str, field: &str, new_value: Value) -> holon_core::FieldDelta {
        holon_core::FieldDelta::new(entity, field, Value::Null, new_value)
    }

    #[test]
    fn history_events_carry_origin_and_deltas() {
        let changes = vec![
            delta("A", "content", Value::String("postponed".into())),
            delta("A", "task_state", Value::String("DONE".into())),
            delta("A", "updated_at", Value::Integer(7)),
        ];
        let origin = OpOrigin::Rule {
            transition_id: "rule:postpone".into(),
        };
        let events = history_events_for("block", "set_field", &origin, &changes, 999);

        assert_eq!(
            events.len(),
            2,
            "one event per column delta, none for a property"
        );
        assert_eq!(events[0].entity_name, "block");
        assert_eq!(events[0].block_id, "A");
        assert_eq!(events[0].op_name, "set_field");
        assert_eq!(events[0].origin, "rule");
        assert_eq!(events[0].transition_id.as_deref(), Some("rule:postpone"));
        assert_eq!(events[0].field.as_deref(), Some("content"));
        assert_eq!(events[0].old_value.as_deref(), Some("null"));
        assert_eq!(events[0].new_value.as_deref(), Some("postponed"));
        assert_eq!(events[0].at_millis, 999);
        assert_eq!(events[0].op_group, None, "group is store-assigned");
        assert_eq!(events[0].effect_id, None, "reserved until effects dispatch");
        // Non-string values render for query matching.
        assert_eq!(events[1].new_value.as_deref(), Some("7"));
    }

    /// An `add_tag`'s `history_only` `tags` delta is still recorded as a
    /// history event (the fingerprint only excludes it from undo preconditions,
    /// never from the history relation) — so a real add_tag produces a
    /// `block_history` op_group just like a scalar `set_field`.
    #[test]
    fn history_only_tag_delta_still_produces_a_history_event() {
        let changes = vec![holon_core::FieldDelta::history_only(
            "block:x",
            "tags",
            Value::Null,
            Value::String("todo".into()),
        )];
        let events = history_events_for("block", "add_tag", &OpOrigin::User, &changes, 42);
        assert_eq!(events.len(), 1, "the tag delta must record one event");
        assert_eq!(events[0].op_name, "add_tag");
        assert_eq!(events[0].field.as_deref(), Some("tags"));
        assert_eq!(events[0].new_value.as_deref(), Some("todo"));
    }

    #[test]
    fn history_events_carry_agent_identity() {
        let changes = vec![delta("B", "content", Value::String("hi".into()))];
        let origin = OpOrigin::Agent {
            session_id: "mcp-session:s".into(),
            tool_call_id: "tool-call:c".into(),
        };
        let events = history_events_for("block", "create", &origin, &changes, 1);
        assert_eq!(events[0].origin, "agent");
        assert_eq!(events[0].session_id.as_deref(), Some("mcp-session:s"));
        assert_eq!(events[0].tool_call_id.as_deref(), Some("tool-call:c"));
    }
}
