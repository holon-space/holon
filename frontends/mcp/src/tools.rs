use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use holon::api::holon_service::HolonService;
use holon::api::repository::CoreOperations;
use holon::api::types::Traversal;
use holon::storage::BLOCK_READ_TABLE;
use holon_api::Block;
use holon_api::Change;
use holon_api::ContentType;
use holon_api::EdgeField;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::NotJson;
use holon_api::POSITION_AFTER_BLOCK_ID_PARAM;
use holon_api::QueryLanguage;
use holon_api::Value;
use holon_api::clock::ClockExt as _;
use holon_api::requires_sql::REQUIRES_DONE_JOINS_SQL;
use holon_api::requires_sql::requires_done_having_sql;
use holon_core::storage::types::StorageEntity;
use holon_loro::DocScope;
use holon_loro::LoroBackend;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::*;
use rmcp::tool;
use rmcp::tool_router;
use tokio::sync::Mutex;
use tokio_stream::StreamExt;
use uuid::Uuid;

use crate::dense_patch::RowContent;
use crate::server::HolonMcpServer;
use crate::server::PendingChange;
use crate::types::*;

/// `answer_settled` input.
#[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct AnswerSettledParams {
    /// The id `execute_operation(ask, answer, ...)` returned.
    pub answer_id: String,
    /// How long to wait for the answer to settle before reporting it pending.
    pub timeout_ms: u64,
}

/// One `asks_list` row: the ask plus the exact `execute_operation` call that
/// answers it (add `value` when `input` is set).
fn ask_json(ask: &holon_transition_contract::AskRow) -> serde_json::Value {
    use holon_frontend::answer as a;
    serde_json::json!({
        "transition": ask.transition.0,
        "subject": ask.subject.0,
        "seen_hash": a::hash_hex(&ask.hash),
        "input": ask.input,
        "irreversible": ask.irreversible,
        "has_preview": ask.has_preview,
        "answer": {
            "entity_name": a::ASK_ENTITY,
            "operation": a::ANSWER_OP,
            "params": {
                a::PARAM_TRANSITION: ask.transition.0,
                a::PARAM_SUBJECT: ask.subject.0,
                a::PARAM_SEEN_HASH: a::hash_hex(&ask.hash),
            },
        },
    })
}

/// Maps an agent's refused answer to an MCP error. `NeedsApproval` has its own
/// typed code, so an agent can tell "ask a person" from "fix the call".
fn agent_answer_error(e: holon_frontend::answer::AgentAnswerError) -> rmcp::ErrorData {
    use holon_frontend::answer::AgentAnswerError;
    use holon_transition_contract::UftError;
    match e {
        AgentAnswerError::Ask(UftError::NeedsApproval {
            transition,
            subject,
        }) => rmcp::ErrorData::invalid_request(
            format!(
                "needs_approval: '{}' on '{}' is irreversible; a person must answer it in the UI",
                transition.0, subject.0
            ),
            Some(serde_json::json!({
                "code": "needs_approval",
                "transition": transition.0,
                "subject": subject.0,
            })),
        ),
        AgentAnswerError::Param(_) | AgentAnswerError::Input(_) => {
            rmcp::ErrorData::invalid_params(e.to_string(), None)
        }
        AgentAnswerError::Ask(_) => rmcp::ErrorData::invalid_request(e.to_string(), None),
    }
}

/// `asks_list`'s result text: a JSON array of [`ask_json`] rows.
pub fn asks_list_text(
    answering: &holon_frontend::answer::Answering,
) -> Result<String, rmcp::ErrorData> {
    let asks = answering
        .transitions
        .asks()
        .map_err(|e| rmcp::ErrorData::internal_error(format!("asks_list: {e}"), None))?;
    Ok(serde_json::Value::Array(asks.iter().map(ask_json).collect()).to_string())
}

/// `execute_operation(ask, answer, params)`: `{"answer_id"}` once accepted.
pub fn answer_ask(
    answering: &holon_frontend::answer::Answering,
    params: StorageEntity,
) -> Result<String, rmcp::ErrorData> {
    let params: HashMap<String, Value> = params
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    let id =
        holon_frontend::answer::agent_answer(answering, &params).map_err(agent_answer_error)?;
    Ok(serde_json::json!({ "answer_id": id.0 }).to_string())
}

/// `answer_settled`'s result text: `pending` past the timeout, else the
/// settled outcome.
pub async fn answer_settled_text(
    answering: &holon_frontend::answer::Answering,
    params: AnswerSettledParams,
) -> String {
    use holon_frontend::answer::AnswerOutcome;
    use holon_frontend::answer::Progress;
    let id = holon_transition_contract::AnswerId(params.answer_id);
    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_millis(params.timeout_ms);
    let outcome = loop {
        match holon_frontend::answer::poll(&*answering.transitions, &id) {
            Progress::Settled(outcome) => break outcome,
            Progress::Pending(_) if tokio::time::Instant::now() >= deadline => {
                return serde_json::json!({ "state": "pending" }).to_string();
            }
            Progress::Pending(_) => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
        }
    };
    let kind = match &outcome {
        AnswerOutcome::Done => "done",
        AnswerOutcome::Failed { .. } => "failed",
        AnswerOutcome::Expired(_) => "expired",
        AnswerOutcome::Undone => "undone",
        AnswerOutcome::Refused(_) => "refused",
    };
    serde_json::json!({ "state": "settled", "outcome": kind, "text": outcome.text() }).to_string()
}

/// Extract context_id/context_parent_id from a generic params map and build
/// QueryContext.
async fn extract_context_from_params(
    service: &HolonService,
    params: &HashMap<String, serde_json::Value>,
) -> anyhow::Result<Option<holon_api::QueryContext>> {
    let context_id = params.get("context_id").and_then(|v| v.as_str());
    let context_parent_id = params.get("context_parent_id").and_then(|v| v.as_str());
    service.build_context(context_id, context_parent_id).await
}

// Helper function to convert serde_json::Value to holon_api::Value
fn json_to_holon_value(v: serde_json::Value) -> Value {
    Value::from_json_value(v)
}

/// Whether a `doc_id` tool argument names a vault FILE rather than a document.
///
/// A path and a document id are both plain strings at the boundary, and the
/// two resolution halves below must agree on which one they were handed: a
/// path containing a space or a `/` is not a URI, and minting one from it
/// (`block:<path>`) keys a document that exists nowhere.
fn doc_arg_is_path(doc_id: &str) -> bool {
    doc_id.contains('/') || doc_id.ends_with(".org")
}

/// Parse a `doc_id` tool argument into the block URI the stores key on.
///
/// Agents get ids from both directions — `list_loro_documents` publishes them
/// SCHEMED (`block:<uuid>`), org files and the UI hand out BARE uuids — so the
/// boundary must accept either. `from_raw` is idempotent, which
/// `EntityUri::block` is not: it re-schemes an already-schemed id into
/// `block:block:<uuid>`, matching no row in either store.
///
/// Fallible, not `from_raw`: an id that forms no URI is a content error in one
/// argument, and `from_raw` asserts against it by panicking — which kills the
/// request and reaches the caller as a bare transport failure.
fn doc_uri_from_arg(doc_id: &str) -> Result<holon_api::EntityUri, rmcp::ErrorData> {
    holon_api::EntityUri::try_from_raw(doc_id).map_err(|e| {
        rmcp::ErrorData::invalid_params(
            format!(
                "doc_id {doc_id:?} names no document: pass the document's UUID (a `block:<uuid>` \
                 URI and a bare uuid are both accepted), not a file path. ({e})"
            ),
            Some(serde_json::json!({ "doc_id": doc_id })),
        )
    })
}

/// The two facts the Loro↔SQL diff needs about a block to decide whether it
/// belongs to a document. Both stores are reduced to this shape so a membership
/// difference can only come from the data, never from two walks disagreeing
/// about what "in the document" means.
#[derive(Debug)]
struct DiffNode {
    parent_id: String,
    is_page: bool,
}

/// The ids of `doc_uri`'s document subtree, keyed out of `nodes` (block id →
/// node).
///
/// Descends from the doc and stops at any Page-tagged block without emitting
/// it: a Page is a sub-document root, so its blocks belong to that page's
/// document. This mirrors `LoroBlockReader::collect_subtree` and the Turso
/// recursive CTE that excludes `block_tags.tag = 'Page'`.
///
/// The seed uses `starts_with` rather than equality to keep covering legacy
/// hierarchical ids, whose parent is a `<doc_uri>/...` path rather than the doc
/// itself.
fn doc_subtree_ids(
    doc_uri: &str,
    nodes: &HashMap<String, DiffNode>,
) -> Result<HashSet<String>, String> {
    let mut children_of: HashMap<&str, Vec<&str>> = HashMap::new();
    for (id, node) in nodes {
        children_of
            .entry(node.parent_id.as_str())
            .or_default()
            .push(id.as_str());
    }

    let mut frontier: Vec<&str> = nodes
        .iter()
        .filter(|(_, node)| node.parent_id.starts_with(doc_uri))
        .map(|(id, _)| id.as_str())
        .collect();

    let mut members = HashSet::new();
    while let Some(id) = frontier.pop() {
        if nodes[id].is_page {
            continue;
        }
        // A legacy hierarchical id can be seeded AND reached as a child of
        // another seed; only the descent below must not repeat.
        if !members.insert(id.to_string()) {
            continue;
        }
        if let Some(kids) = children_of.get(id) {
            frontier.extend(kids);
        }
    }
    Ok(members)
}

/// `doc_subtree_ids` plus the acyclicity check, tagged with which store the
/// failure came from.
fn subtree_or_error(
    doc_uri: &str,
    nodes: &HashMap<String, DiffNode>,
    store: &str,
) -> Result<HashSet<String>, rmcp::ErrorData> {
    let fail = |e: String| {
        rmcp::ErrorData::internal_error(
            format!("{store} block graph for '{doc_uri}': {e}"),
            Some(serde_json::json!({"store": store, "doc_uri": doc_uri})),
        )
    };
    reject_parent_cycles(nodes).map_err(fail)?;
    doc_subtree_ids(doc_uri, nodes).map_err(fail)
}

/// Reduce a `block` row to the diff's node shape.
///
/// `tags` is a JSON string array column, so anything else is a schema break
/// rather than a tagless block — and reading it as tagless would silently pull
/// whole Page subtrees into the wrong document's diff.
fn sql_row_node(row: &StorageEntity, id: &str) -> Result<DiffNode, String> {
    let parent_id = match row.get("parent_id") {
        Some(Value::String(p)) => p.clone(),
        None | Some(Value::Null) => EntityUri::no_parent().to_string(),
        Some(other) => return Err(format!("block {id}: parent_id is not text: {other:?}")),
    };
    let tags: Vec<String> = match row.get("tags") {
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| match v {
                Value::String(s) => Ok(s.clone()),
                other => Err(format!("block {id}: non-string tag {other:?}")),
            })
            .collect::<Result<_, _>>()?,
        Some(Value::String(s) | Value::Json(s)) => serde_json::from_str(s)
            .map_err(|e| format!("block {id}: tags is not a JSON string array ({s:?}): {e}"))?,
        other => {
            return Err(format!(
                "block {id}: column 'tags' must be a JSON string array, got {other:?}"
            ));
        }
    };
    Ok(DiffNode {
        parent_id,
        is_page: tags.iter().any(|t| t == holon_api::block::PAGE_TAG),
    })
}

/// Reject a `parent_id` graph that is not a forest. A cycle is invisible to the
/// downward subtree walk — nothing in it is reachable from the doc — so the
/// diff would quietly report every cyclic block as missing from this store
/// instead of naming the corruption.
fn reject_parent_cycles(nodes: &HashMap<String, DiffNode>) -> Result<(), String> {
    for id in nodes.keys() {
        let mut seen: HashSet<&str> = HashSet::from([id.as_str()]);
        let mut current = id.as_str();
        while let Some(node) = nodes.get(current) {
            if !seen.insert(node.parent_id.as_str()) {
                return Err(format!(
                    "parent_id cycle detected at block '{}' (reached from '{id}')",
                    node.parent_id
                ));
            }
            current = node.parent_id.as_str();
        }
    }
    Ok(())
}

/// A SUT retired by `reset_vault` (Phase 1 Option A, plan F). Holds its Arcs +
/// temp dirs so nothing Drops: the retired engine's watchers/consolidator idle
/// against still-existing but abandoned fresh paths. `_`-prefixed because the
/// point is to KEEP them alive, not read them.
#[cfg(debug_assertions)]
struct RetiredSut {
    _session: Arc<holon_frontend::FrontendSession>,
    _engine: Arc<holon_frontend::reactive::ReactiveEngine>,
    _backend: Arc<holon::api::backend_engine::BackendEngine>,
    _tempdirs: Box<dyn std::any::Any + Send>,
}

/// Process-wide retirement list. Grows by exactly one per `reset_vault`; a hard
/// cap (checked in the tool) refuses further resets rather than leaking
/// unboundedly.
#[cfg(debug_assertions)]
static RETIRED: std::sync::Mutex<Vec<RetiredSut>> = std::sync::Mutex::new(Vec::new());

#[cfg(debug_assertions)]
fn retired_len() -> usize {
    RETIRED.lock().expect("RETIRED poisoned").len()
}

#[cfg(debug_assertions)]
fn push_retired(sut: RetiredSut) {
    let mut r = RETIRED.lock().expect("RETIRED poisoned");
    r.push(sut);
    tracing::warn!(
        "reset_vault: {} retired engine(s) held (leaked-but-inert on abandoned temp paths)",
        r.len()
    );
}

// Helper function to convert holon_api::Value to serde_json::Value
fn holon_to_json_value(v: &Value) -> Result<serde_json::Value, NotJson> {
    Ok(match v {
        Value::String(s) => serde_json::Value::String(s.clone()),
        Value::Integer(i) => serde_json::Value::Number((*i).into()),
        Value::Float(f) => serde_json::Value::Number(
            serde_json::Number::from_f64(NotJson::finite(*f)?)
                .expect("a finite f64 is a JSON number"),
        ),
        Value::Boolean(b) => serde_json::Value::Bool(*b),
        Value::DateTime(s) => serde_json::Value::String(s.clone()),
        // The stored text: an agent writes it back as text, never as the
        // engine-only quantity envelope.
        Value::Quantity(cell) => serde_json::Value::String(cell.original().to_string()),
        Value::Json(s) => serde_json::from_str(s).unwrap_or(serde_json::Value::String(s.clone())),
        Value::Array(arr) => serde_json::Value::Array(
            arr.iter()
                .enumerate()
                .map(|(i, v)| holon_to_json_value(v).map_err(|e| e.under(&format!("[{i}]"))))
                .collect::<Result<_, _>>()?,
        ),
        Value::Object(obj) => serde_json::Value::Object(
            obj.iter()
                .map(|(k, v)| Ok((k.clone(), holon_to_json_value(v).map_err(|e| e.under(k))?)))
                .collect::<Result<_, NotJson>>()?,
        ),
        Value::Null => serde_json::Value::Null,
        // Never JSON `null`: an MCP client reading that back and submitting it
        // would be asking to STORE a null, not to remove the key.
        Value::Removed(_) => panic!(
            "holon_to_json_value: Value::REMOVED is a write-leg sentinel and has no MCP JSON form"
        ),
    })
}

fn row_to_json(
    row: &holon_api::StorageEntity,
) -> Result<HashMap<String, serde_json::Value>, NotJson> {
    row.iter()
        .map(|(k, v)| {
            Ok((
                k.to_string(),
                holon_to_json_value(v).map_err(|e| e.under(k))?,
            ))
        })
        .collect()
}

fn pending_change(change: &Change<StorageEntity>) -> PendingChange {
    let (change_type, entity_id) = match change {
        Change::Created { data, .. } => {
            ("Created", data.get("id").and_then(Value::as_string_owned))
        }
        Change::Updated { id, .. } => ("Updated", Some(id.clone())),
        Change::Deleted { id, .. } => ("Deleted", Some(id.clone())),
        Change::FieldsChanged { entity_id, .. } => ("Updated", Some(entity_id.clone())),
    };
    let data = match change {
        Change::Created { data, .. } | Change::Updated { data, .. } => row_to_json(data).map(Some),
        Change::Deleted { .. } => Ok(None),
        Change::FieldsChanged { fields, .. } => fields
            .iter()
            .map(|(field_name, _old_val, new_val)| {
                Ok((
                    field_name.clone(),
                    holon_to_json_value(new_val).map_err(|e| e.under(field_name))?,
                ))
            })
            .collect::<Result<HashMap<_, _>, NotJson>>()
            .map(Some),
    };
    match data {
        Ok(data) => PendingChange::Row(RowChangeJson {
            change_type: change_type.to_string(),
            entity_id,
            data,
        }),
        Err(e) => PendingChange::Omitted(format!(
            "{change_type} of entity {}: {e}",
            entity_id.as_deref().unwrap_or("<no id>")
        )),
    }
}

fn buffer_batch<'a>(
    pending: &mut Vec<PendingChange>,
    degraded: Option<String>,
    changes: impl Iterator<Item = &'a Change<StorageEntity>>,
) {
    pending.extend(degraded.map(PendingChange::Degraded));
    pending.extend(changes.map(pending_change));
}

fn take_poll(pending: &mut Vec<PendingChange>) -> PollResult {
    let mut poll = PollResult {
        changes: Vec::new(),
        omitted: Vec::new(),
        degraded: Vec::new(),
    };
    for p in pending.drain(..) {
        match p {
            PendingChange::Row(row) => poll.changes.push(row),
            PendingChange::Omitted(why) => poll.omitted.push(why),
            PendingChange::Degraded(note) => poll.degraded.push(note),
        }
    }
    poll
}

fn row_json_error(e: NotJson) -> rmcp::ErrorData {
    rmcp::ErrorData::internal_error(format!("a result row has no JSON form: {e}"), None)
}

/// Output encoding for query-result tools. TOON — a dense tabular encoding
/// (see `holon_toon::table`) that drops the repeated per-row key names — is
/// the default; JSON is the explicit opt-out for callers that need it (e.g.
/// nested-blob-heavy rows, where TOON's advantage disappears).
#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputFormat {
    Json,
    Toon,
}

/// Parse the optional `format` tool param. TOON is the default; `"json"` is
/// the explicit opt-out. Fails loud on an unknown value rather than silently
/// defaulting (parse-don't-validate at the boundary).
fn parse_output_format(param: Option<&str>) -> Result<OutputFormat, rmcp::ErrorData> {
    match param {
        None | Some("toon") => Ok(OutputFormat::Toon),
        Some("json") => Ok(OutputFormat::Json),
        Some(other) => Err(rmcp::ErrorData::invalid_params(
            format!("unknown format {other:?}: expected \"json\" or \"toon\""),
            None,
        )),
    }
}

/// Encode already-JSON-ified rows as a TOON tabular document. Column set is the
/// sorted union of keys across rows; a missing key is an absent cell (distinct
/// from JSON `null`). Nested JSON objects/arrays become JSON-string cells.
fn rows_to_toon(rows: &[HashMap<String, serde_json::Value>]) -> Result<String, rmcp::ErrorData> {
    let mut toon_rows: Vec<holon_toon::Row> = Vec::with_capacity(rows.len());
    for row in rows {
        let mut r = holon_toon::Row::new();
        for (k, v) in row {
            let tv = holon_toon::ToonValue::from_json(v).map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("TOON encode failed for key {k:?}: {e}"),
                    None,
                )
            })?;
            r.insert(k.clone(), tv);
        }
        toon_rows.push(r);
    }
    let table = holon_toon::Table::from_rows("rows", toon_rows).map_err(|e| {
        rmcp::ErrorData::internal_error(format!("TOON table build failed: {e}"), None)
    })?;
    table
        .render()
        .map_err(|e| rmcp::ErrorData::internal_error(format!("TOON render failed: {e}"), None))
}

// Helper function to convert HashMap<String, serde_json::Value> to
// StorageEntity
/// Resolve the calling agent's id from a tool param or `HOLON_AGENT_ID`.
fn resolve_agent_id(param: Option<String>) -> Result<String, rmcp::ErrorData> {
    let id = param
        .or_else(|| std::env::var("HOLON_AGENT_ID").ok())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            rmcp::ErrorData::invalid_params(
                "agent_id required: pass `agent_id` param or set HOLON_AGENT_ID env",
                None,
            )
        })?;
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err(rmcp::ErrorData::invalid_params(
            format!("invalid agent_id {id:?} — must match [A-Za-z0-9._-]+"),
            None,
        ));
    }
    Ok(id)
}

/// Accept bare slugs (`now-query`) as well as fully-qualified ids
/// (`block:now-query`) — the org file stores the bare form.
///
/// The operation dispatcher refuses an unschemed entity reference, so this is
/// where a task tool's agent-supplied id is parsed. It shares
/// [`EntityUri::schemed`] with that refusal, so the two agree on which strings
/// already name their entity.
/// The `block:<id>` URI for an agent-supplied id, rejected loudly when the id
/// forms none.
///
/// `from_raw` asserts by PANICKING, and the stdio serve loop drives the
/// handler inline: a panic here takes the whole server down, so every later
/// call in the session fails as a bare transport error.
fn ensure_block_prefix(s: &str) -> Result<String, rmcp::ErrorData> {
    EntityUri::try_from_raw(s).map(|uri| uri.as_str().to_string()).map_err(|e| {
        rmcp::ErrorData::invalid_params(
            format!(
                "{s:?} is not a block id: pass a bare uuid (or slug), or a `block:`-prefixed id.                  ({e})"
            ),
            Some(serde_json::json!({ "id": s })),
        )
    })
}

/// Build a filesystem-safe slug from a task id (lowercase alphanumeric +
/// hyphen).
fn slugify_for_devlog(s: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out.chars().take(40).collect()
}

/// Run a single `set_field` op through the standard pipeline so the
/// org renderer + Loro sync see the write.
/// A present `marks` param tells the dispatcher the content is already parsed.
fn create_marks_value(content: &RowContent) -> Value {
    if content.marks.is_empty() {
        Value::Null
    } else {
        Value::String(holon_api::marks_to_json(&content.marks))
    }
}

/// The `{text, marks}` Object both content providers write as given; a String
/// value would be parsed as org source again.
fn rich_content_value(content: &RowContent) -> Value {
    Value::Object(HashMap::from([
        ("text".to_string(), Value::String(content.text.clone())),
        (
            "marks".to_string(),
            Value::String(holon_api::marks_to_json(&content.marks)),
        ),
    ]))
}

fn describe_marks(content: &RowContent) -> Option<serde_json::Value> {
    (!content.marks.is_empty()).then(|| {
        serde_json::from_str(&holon_api::marks_to_json(&content.marks))
            .expect("marks_to_json emits JSON")
    })
}

async fn set_field(
    service: &HolonService,
    id: &str,
    field: &str,
    value: Value,
) -> Result<(), rmcp::ErrorData> {
    let mut storage: StorageEntity = HashMap::new();
    storage.insert("id".into(), Value::String(id.to_string()));
    storage.insert("field".into(), Value::String(field.to_string()));
    storage.insert("value".into(), value);
    service
        .execute_operation(&EntityName::new("block"), "set_field", storage)
        .await
        .map_err(|e| {
            rmcp::ErrorData::internal_error(
                format!("set_field({field}) on {id} failed: {e:#}"),
                None,
            )
        })?;
    Ok(())
}

/// What one `dense_patch` batch did, counted per op kind.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct AppliedCounts {
    created: usize,
    updated: usize,
    moved: usize,
    deleted: usize,
}

/// The identity minted for a block a plan creates.
struct MintedBlock {
    /// The bare uuid the `ID` property carries — org files store bare ids.
    bare: String,
    /// The `block:<uuid>` URI every reference resolves to.
    uri: String,
}

/// Every id a plan's references resolve to, computed BEFORE anything is
/// dispatched.
///
/// The new blocks' ids are minted here rather than as each create runs, so a
/// reference can be checked against the WHOLE plan: an op positioned against a
/// block the plan never creates is a broken plan, not a create against an
/// empty predecessor.
fn plan_block_ids(
    plan: &crate::dense_patch::PatchPlan,
) -> Result<HashMap<usize, MintedBlock>, rmcp::ErrorData> {
    use crate::dense_patch::PatchOp;
    use crate::dense_patch::Ref as PRef;

    let mut ids: HashMap<usize, MintedBlock> = HashMap::new();
    for op in &plan.ops {
        if let PatchOp::Create { temp, .. } = op {
            let bare = Uuid::new_v4().to_string();
            assert!(
                ids.insert(
                    *temp,
                    MintedBlock {
                        uri: ensure_block_prefix(&bare)?,
                        bare,
                    }
                )
                .is_none(),
                "plan_patch emits one create per temp id; #{temp} appeared twice"
            );
        }
    }

    for op in &plan.ops {
        let refs: [Option<&PRef>; 2] = match op {
            PatchOp::Create { parent, after, .. } => [Some(parent), after.as_ref()],
            PatchOp::Move { parent, after, .. } => [Some(parent), after.as_ref()],
            _ => [None, None],
        };
        for r in refs.into_iter().flatten() {
            if let PRef::New(t) = r {
                if !ids.contains_key(t) {
                    return Err(rmcp::ErrorData::invalid_params(
                        format!(
                            "the patch plan positions a block against new block #{t}, which the \
                             plan never creates — the whole patch is refused, so nothing was \
                             applied"
                        ),
                        Some(serde_json::json!({ "unresolved_new_block": t })),
                    ));
                }
            }
        }
    }
    Ok(ids)
}

/// Which counter one applied op advances.
#[derive(Debug, Clone, Copy)]
enum AppliedKind {
    Created,
    Updated,
    Moved,
    Deleted,
}

/// Apply a plan's ops in order — `dense_patch`'s engine half.
///
/// Resolution runs to completion first (`plan_block_ids`), so a plan that
/// cannot apply in full is refused before the first dispatch. A failure the
/// ENGINE raises once dispatching has begun, and a store that does not read
/// back as `plan.expected` once every op landed, are taken back at the write
/// authority when it offers a guarded rollback, and disclosed row by row when
/// it does not (see [`partial_apply_error`], [`readback_error`]).
async fn apply_plan(
    service: &HolonService,
    files: Option<&OrgFiles>,
    plan: &crate::dense_patch::PatchPlan,
    file_id: &EntityUri,
) -> Result<AppliedCounts, rmcp::ErrorData> {
    let new_ids = plan_block_ids(plan)?;
    let calls = plan
        .ops
        .iter()
        .map(|op| patch_op_calls(op, &new_ids, file_id))
        .collect::<Result<Vec<_>, _>>()?;
    let judged: Vec<holon_api::Operation> = calls
        .iter()
        .flat_map(|(calls, _)| calls)
        .map(PatchCall::judged)
        .collect::<anyhow::Result<_>>()
        .map_err(|e| rmcp::ErrorData::invalid_params(format!("dense_patch: {e:#}"), None))?;
    // The shape gate judges the plan's end state, not each op's: a batch that
    // passes through an illegal shape on its way to a legal one lands.
    service
        .execute_judged(&judged, async {
            Ok(dispatch_calls(service, files, plan, &new_ids, file_id, &calls).await)
        })
        .await
        .map_err(|e| rmcp::ErrorData::invalid_params(format!("dense_patch: {e:#}"), None))?
}

/// Dispatch a plan's engine calls in order as one batch, taking the batch
/// back at the write authority when an op fails or the store does not read
/// back as planned.
async fn dispatch_calls(
    service: &HolonService,
    files: Option<&OrgFiles>,
    plan: &crate::dense_patch::PatchPlan,
    new_ids: &HashMap<usize, MintedBlock>,
    file_id: &EntityUri,
    calls: &[(Vec<PatchCall>, AppliedKind)],
) -> Result<AppliedCounts, rmcp::ErrorData> {
    let batch = match service.batch_rollback() {
        Some(authority) => Some(authority.open().await.map_err(|e| {
            rmcp::ErrorData::internal_error(
                format!("dense_patch could not open a rollback at the write authority: {e}"),
                None,
            )
        })?),
        None => None,
    };
    let dispatch_all = async {
        let mut counts = AppliedCounts::default();
        for (index, (op, (op_calls, kind))) in plan.ops.iter().zip(calls).enumerate() {
            match dispatch_patch_op(service, op_calls, *kind).await {
                Ok(AppliedKind::Created) => counts.created += 1,
                Ok(AppliedKind::Updated) => counts.updated += 1,
                Ok(AppliedKind::Moved) => counts.moved += 1,
                Ok(AppliedKind::Deleted) => counts.deleted += 1,
                Err(mut cause) => {
                    cause.message = format!("{}: {}", plan.label_of(op), cause.message).into();
                    return Err((index, cause));
                }
            }
        }
        Ok(counts)
    };
    let dispatched = match &batch {
        Some(batch) => batch.id().scope(dispatch_all).await,
        None => dispatch_all.await,
    };
    let counts = match dispatched {
        Ok(counts) => counts,
        Err((index, cause)) => {
            let outcome = roll_back(batch, index).await;
            return Err(partial_apply_error(plan, new_ids, index, cause, outcome));
        }
    };

    // A check that cannot finish leaves the writes unverified: they are taken
    // back like a mismatch.
    let mismatched = match read_back(service, files, plan, new_ids, file_id).await {
        Ok(mismatched) => mismatched,
        Err(e) => vec![format!(
            "the check after the writes failed, so no row is verified: {}",
            e.message
        )],
    };
    if !mismatched.is_empty() {
        let outcome = roll_back(batch, plan.ops.len()).await;
        return Err(readback_error(plan, new_ids, mismatched, outcome));
    }

    Ok(counts)
}

/// Take back a batch that dispatched `dispatched` ops before it stopped.
async fn roll_back(
    batch: Option<Box<dyn holon_core::OpenBatch>>,
    dispatched: usize,
) -> RollbackOutcome {
    let Some(batch) = batch else {
        return RollbackOutcome::Unavailable;
    };
    match batch.roll_back().await {
        // The failing op may itself have written nothing, so an empty undo is
        // a refusal only when an op before it ran.
        Ok(rolled) if rolled.undone_steps == 0 && dispatched > 0 => {
            RollbackOutcome::Refused(holon_core::RollbackRefused::NothingRecorded {
                ops: dispatched,
            })
        }
        Ok(rolled) => RollbackOutcome::RolledBack(rolled),
        Err(refusal) => RollbackOutcome::Refused(refusal),
    }
}

/// Settle a plan's deletes against the store, before any write: refuse one
/// whose subtree holds a row the text keeps in place (the delete would take
/// it), and drop a delete of a block inside another planned deleted subtree.
async fn settle_deleted_subtrees(
    service: &HolonService,
    plan: &mut crate::dense_patch::PatchPlan,
    projection: &crate::dense_projection::Projection,
) -> Result<(), rmcp::ErrorData> {
    use crate::dense_patch::PatchOp;

    let label = |id: &EntityUri| match projection.alias_table.alias_of(id) {
        Some(alias) => format!("row {{#{alias}}}"),
        None => id.as_str().to_string(),
    };
    let stays: HashMap<&str, &str> = plan
        .stays
        .iter()
        .map(|(id, label)| (id.as_str(), label.as_str()))
        .collect();
    let mut inside_deleted: HashSet<String> = HashSet::new();
    for op in &plan.ops {
        let PatchOp::Delete { block_id } = op else {
            continue;
        };
        let mut frontier = vec![block_id.as_str().to_string()];
        while !frontier.is_empty() {
            let children = service
                .execute_raw_sql(
                    &format!(
                        "SELECT id FROM {BLOCK_READ_TABLE} WHERE parent_id IN ({})",
                        frontier
                            .iter()
                            .map(|id| format!("'{}'", id.replace('\'', "''")))
                            .collect::<Vec<_>>()
                            .join(",")
                    ),
                    HashMap::new(),
                )
                .await
                .map_err(|e| {
                    rmcp::ErrorData::internal_error(
                        format!("dense_patch could not read the subtree of {block_id}: {e:#}"),
                        None,
                    )
                })?;
            frontier = children
                .rows
                .iter()
                .map(|row| {
                    row.get("id")
                        .and_then(|v| v.as_string())
                        .expect("every block row carries an id")
                        .to_string()
                })
                .collect();
            inside_deleted.extend(frontier.iter().cloned());
            if let Some(kept) = frontier.iter().find_map(|id| stays.get(id.as_str())) {
                return Err(rmcp::ErrorData::invalid_params(
                    format!(
                        "{kept} stays in the text, but its block is inside the subtree of deleted \
                         {}, and a delete takes the whole subtree — nothing was written. Move \
                         the row under another row in the text, or remove it from the text too",
                        label(block_id)
                    ),
                    None,
                ));
            }
        }
    }
    // A delete inside another planned deleted subtree goes with it.
    plan.ops.retain(|op| match op {
        PatchOp::Delete { block_id } => !inside_deleted.contains(block_id.as_str()),
        _ => true,
    });
    plan.written.retain(|row| match row {
        crate::dense_patch::Ref::Existing(id) => !inside_deleted.contains(id.as_str()),
        _ => true,
    });
    Ok(())
}

fn parent_ids<'a>(blocks: impl Iterator<Item = &'a Block>) -> Vec<String> {
    blocks.map(|b| b.parent_id.as_str().to_string()).collect()
}

/// The `#+TODO:` vocabulary of the document each child of `parents` lives in,
/// read by the same walk the engine's keyword convergence uses.
async fn document_vocabularies(
    service: &HolonService,
    mut parents: Vec<String>,
) -> Result<crate::dense_projection::DocVocabularies, rmcp::ErrorData> {
    let source = holon::api::task_vocabulary_source::SqlTaskVocabularySource::new(
        service.engine().db_handle().clone(),
        holon::storage::BLOCK_WRITE_TABLE,
    );
    parents.sort();
    parents.dedup();
    let by_parent = source
        .vocabularies_for_blocks(&parents)
        .await
        .map_err(|e| {
            rmcp::ErrorData::internal_error(
                format!("reading the task keywords of the documents under the rows: {e:#}"),
                None,
            )
        })?;
    Ok(crate::dense_projection::DocVocabularies::ByParent(
        by_parent,
    ))
}

/// How long `dense_patch` waits after its last write for the read model to
/// show its writes: of the 5 s an answer may take, the other 3 s are for the
/// bounded work before the writes, the writes, the rollback and the reply.
const READBACK_WINDOW: std::time::Duration = std::time::Duration::from_secs(2);

/// The rows of `plan.expected` the store does not show as the edited text
/// does, each named, once the read model had [`READBACK_WINDOW`] to catch up
/// with the writes.
async fn read_back(
    service: &HolonService,
    files: Option<&OrgFiles>,
    plan: &crate::dense_patch::PatchPlan,
    new_ids: &HashMap<usize, MintedBlock>,
    file_id: &EntityUri,
) -> Result<Vec<String>, rmcp::ErrorData> {
    use crate::dense_patch::Ref as PRef;

    if plan.expected.is_empty() {
        return Ok(Vec::new());
    }
    let resolve = |r: &PRef| -> String {
        match r {
            PRef::Root => file_id.as_str().to_string(),
            PRef::Existing(id) => id.as_str().to_string(),
            PRef::New(t) => new_ids
                .get(t)
                .unwrap_or_else(|| panic!("plan_block_ids mints every create; #{t} is missing"))
                .uri
                .clone(),
        }
    };
    let ids: Vec<String> = plan.expected.iter().map(|e| resolve(&e.block)).collect();
    let clock = service.engine().clock().clone();
    let deadline = clock.now() + READBACK_WINDOW;
    let mut progress = {
        use holon_api::QueryEngine as _;
        service.engine().progress().subscribe()
    };
    let sql = format!(
        "SELECT * FROM {BLOCK_READ_TABLE} WHERE id IN ({})",
        ids.iter()
            .map(|id| format!("'{}'", id.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(",")
    );
    loop {
        progress.mark_unchanged();
        let result = service
            .execute_query(&sql, QueryLanguage::HolonSql, HashMap::new(), None)
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("dense_patch could not read its rows back: {e:#}"),
                    None,
                )
            })?;
        let mut stored: HashMap<String, Block> = HashMap::new();
        for row in &result.rows {
            let block = Block::try_from(row.clone()).map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("dense_patch read back a row that is not a block: {e}"),
                    None,
                )
            })?;
            stored.insert(block.id.as_str().to_string(), block);
        }
        let vocabularies = document_vocabularies(service, parent_ids(stored.values())).await?;
        let mut siblings: HashMap<String, Vec<String>> = HashMap::new();
        for (parent, _) in plan.expected.iter().filter_map(|e| e.place.as_ref()) {
            let parent = resolve(parent);
            if siblings.contains_key(&parent) {
                continue;
            }
            let children = service
                .execute_raw_sql(
                    &format!(
                        "SELECT id FROM {BLOCK_READ_TABLE} WHERE parent_id = '{}' \
                         AND content_type = 'text' ORDER BY sort_key",
                        parent.replace('\'', "''")
                    ),
                    HashMap::new(),
                )
                .await
                .map_err(|e| {
                    rmcp::ErrorData::internal_error(
                        format!("dense_patch could not read the siblings under {parent}: {e:#}"),
                        None,
                    )
                })?;
            let ids = children
                .rows
                .iter()
                .map(|row| {
                    row.get("id")
                        .and_then(|v| v.as_string())
                        .expect("every block row carries an id")
                        .to_string()
                })
                .collect();
            siblings.insert(parent, ids);
        }
        let mismatched = mismatched_rows(plan, &ids, &stored, &siblings, &vocabularies, &resolve)
            .map_err(|e| {
            rmcp::ErrorData::internal_error(
                format!("dense_patch could not project its rows back: {e:#}"),
                None,
            )
        })?;
        let now = clock.now();
        if !mismatched.is_empty() && now >= deadline {
            return Ok(mismatched);
        }
        if mismatched.is_empty() {
            return match files {
                Some(files) => file_mismatches(service, files, plan, &ids, &stored, &resolve).await,
                None => Ok(mismatched),
            };
        }
        // A window that ends reads once more and reports what still differs.
        if let Ok(changed) = clock.timeout(deadline - now, progress.changed()).await {
            changed.expect("the engine outlives a read-back");
        }
    }
}

/// Where write-back puts a session's rows: its org renderer and the file each
/// document was ingested from.
struct OrgFiles {
    renderer: Arc<holon_filesystem::WritebackRenderer>,
    documents: Option<Arc<tokio::sync::RwLock<holon_loro::LoroDocumentStore>>>,
    root: Option<std::path::PathBuf>,
}

impl OrgFiles {
    /// The document whose file holds `block`, and that file: the nearest
    /// ancestor-or-self write-back routes to a file, by the file it was
    /// ingested from, else by its name chain — the order write-back takes.
    async fn file_of(
        &self,
        service: &HolonService,
        block: &str,
    ) -> Result<(EntityUri, std::path::PathBuf), rmcp::ErrorData> {
        let mut cursor = block.to_string();
        for _ in 0..1024 {
            if let Some(file) = self.own_file(&cursor).await? {
                return Ok(file);
            }
            let parent = service
                .execute_raw_sql(
                    &format!(
                        "SELECT parent_id FROM {BLOCK_READ_TABLE} WHERE id = '{}'",
                        cursor.replace('\'', "''")
                    ),
                    HashMap::new(),
                )
                .await
                .map_err(|e| {
                    rmcp::ErrorData::internal_error(
                        format!("reading the parent of {cursor} failed: {e:#}"),
                        None,
                    )
                })?
                .rows
                .first()
                .and_then(|row| row.get("parent_id").and_then(|v| v.as_string()))
                .map(str::to_string);
            match parent {
                Some(parent) if parent != EntityUri::no_parent().as_str() && parent != cursor => {
                    cursor = parent
                }
                _ => {
                    return Err(rmcp::ErrorData::internal_error(
                        format!("no ancestor of {block} has a file in this session"),
                        None,
                    ));
                }
            }
        }
        Err(rmcp::ErrorData::internal_error(
            format!("the parent chain of {block} exceeds 1024 hops"),
            None,
        ))
    }

    /// The file write-back routes `block` itself to, by the file it was
    /// ingested from, else by its name chain; `None` when it is no document.
    async fn own_file(
        &self,
        block: &str,
    ) -> Result<Option<(EntityUri, std::path::PathBuf)>, rmcp::ErrorData> {
        let root = self.root.as_ref().ok_or_else(|| {
            rmcp::ErrorData::internal_error(
                "this session names no vault root, so no row can be checked against the file \
                 that holds it",
                None,
            )
        })?;
        let doc = EntityUri::parse(block).map_err(|e| {
            rmcp::ErrorData::internal_error(format!("{block:?} is not a uri: {e}"), None)
        })?;
        let alias = match &self.documents {
            Some(documents) => documents.read().await.resolve_alias_to_path(block).await,
            None => None,
        };
        let file = match alias {
            Some(path) => Some(path),
            None => self.renderer.page_file(&doc, root).await.map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("routing {block} to its page file failed: {e:#}"),
                    None,
                )
            })?,
        };
        Ok(file.map(|path| (doc, path)))
    }
}

/// Each expected row its org file does not hold as edited, once write-back
/// renders the store's current state: the render of the row's real document,
/// parsed back.
async fn file_mismatches(
    service: &HolonService,
    files: &OrgFiles,
    plan: &crate::dense_patch::PatchPlan,
    ids: &[String],
    stored: &HashMap<String, Block>,
    resolve: &(dyn Fn(&crate::dense_patch::Ref) -> String + Sync),
) -> Result<Vec<String>, rmcp::ErrorData> {
    let mut by_file: std::collections::BTreeMap<std::path::PathBuf, (EntityUri, Vec<usize>)> =
        std::collections::BTreeMap::new();
    for (row, id) in ids.iter().enumerate() {
        let (doc, path) = files.file_of(service, id).await?;
        by_file.entry(path).or_insert((doc, Vec::new())).1.push(row);
    }
    let mut out = Vec::new();
    for (path, (doc, rows)) in by_file {
        let (held, losses) = files
            .renderer
            .as_the_file_holds(&doc, &path)
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!(
                        "rendering {} as write-back would failed: {e:#}",
                        path.display()
                    ),
                    None,
                )
            })?;
        out.extend(
            held_mismatches(plan, ids, &rows, &held, &losses, stored, resolve).map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("projecting the rows {} holds failed: {e:#}", path.display()),
                    None,
                )
            })?,
        );
    }
    Ok(out)
}

/// Each written row its org file would not hold as edited once the plan
/// lands: the predicted rows put in their documents' stored blocks, rendered
/// as write-back renders them and parsed back. A moved row takes its subtree
/// along, so both the file it leaves and the file it joins are rendered. The
/// render orders siblings by their order in the block list, so a placed row
/// is put among its siblings.
async fn file_refusals(
    service: &HolonService,
    files: &OrgFiles,
    plan: &crate::dense_patch::PatchPlan,
    root: &EntityUri,
) -> Result<Vec<String>, rmcp::ErrorData> {
    use crate::dense_patch::PatchOp;
    use crate::dense_patch::Ref;

    let resolve = |r: &Ref| match r {
        Ref::Root => root.as_str().to_string(),
        Ref::Existing(id) => id.as_str().to_string(),
        Ref::New(_) => plan.predicted[r].id.as_str().to_string(),
    };
    let rows_by_id: HashMap<&str, (&Ref, &Block)> = plan
        .predicted
        .iter()
        .map(|(r, block)| (block.id.as_str(), (r, block)))
        .collect();
    let ids: Vec<String> = plan.expected.iter().map(|e| resolve(&e.block)).collect();
    let stored: HashMap<String, Block> = plan
        .predicted
        .values()
        .map(|block| (block.id.as_str().to_string(), block.clone()))
        .collect();

    // The document each row lands in: that of its predicted parent, up the
    // predicted parents until a row that is itself a document or a block the
    // text does not show.
    let mut landing: HashMap<String, (EntityUri, std::path::PathBuf)> = HashMap::new();
    let mut docs: std::collections::BTreeMap<String, (std::path::PathBuf, Vec<Block>)> =
        std::collections::BTreeMap::new();
    let mut row_doc: Vec<String> = Vec::with_capacity(plan.expected.len());
    let mut docs_of_row: HashMap<&Ref, Vec<String>> = HashMap::new();
    for expected in &plan.expected {
        let mut walked = Vec::new();
        let mut cursor = plan.predicted[&expected.block]
            .parent_id
            .as_str()
            .to_string();
        let file = loop {
            if let Some(file) = landing.get(&cursor) {
                break file.clone();
            }
            match rows_by_id.get(cursor.as_str()) {
                Some((r, block)) => {
                    if !matches!(r, Ref::New(_)) {
                        if let Some(file) = files.own_file(&cursor).await? {
                            break file;
                        }
                    }
                    let parent = block.parent_id.as_str().to_string();
                    walked.push(std::mem::replace(&mut cursor, parent));
                }
                None => break files.file_of(service, &cursor).await?,
            }
        };
        walked.push(cursor);
        for id in walked {
            landing.insert(id, file.clone());
        }
        row_doc.push(file.0.as_str().to_string());
        docs_of_row
            .entry(&expected.block)
            .or_default()
            .push(file.0.as_str().to_string());
        docs.entry(file.0.as_str().to_string())
            .or_insert((file.1, Vec::new()));
    }
    for (expected, id) in plan.expected.iter().zip(&ids) {
        if expected.place.is_some() && matches!(expected.block, Ref::Existing(_)) {
            let (doc, path) = files.file_of(service, id).await?;
            docs_of_row
                .entry(&expected.block)
                .or_default()
                .push(doc.as_str().to_string());
            docs.entry(doc.as_str().to_string())
                .or_insert((path, Vec::new()));
        }
    }
    let deleted: Vec<Ref> = plan
        .ops
        .iter()
        .filter_map(|op| match op {
            PatchOp::Delete { block_id } => Some(Ref::Existing(block_id.clone())),
            _ => None,
        })
        .collect();
    for row in &deleted {
        if let Ref::Existing(block_id) = row {
            let (doc, path) = files.file_of(service, block_id.as_str()).await?;
            docs_of_row
                .entry(row)
                .or_default()
                .push(doc.as_str().to_string());
            docs.entry(doc.as_str().to_string())
                .or_insert((path, Vec::new()));
        }
    }
    for (doc, (_, blocks)) in docs.iter_mut() {
        *blocks = files
            .renderer
            .read_blocks(&EntityUri::parse(doc).expect("a document id is a uri"))
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("reading the blocks of {doc} failed: {e:#}"),
                    None,
                )
            })?;
        for op in &plan.ops {
            if let PatchOp::Delete { block_id } = op {
                take_subtree(blocks, block_id.as_str());
            }
        }
    }

    if let Some(refusal) = lay_rows_into_documents(plan, &row_doc, &mut docs, &resolve) {
        return Ok(vec![refusal]);
    }
    if let Some(refusal) = over_document_work(plan, &docs, &docs_of_row) {
        return Ok(vec![refusal]);
    }

    let mut out = Vec::new();
    for (doc, (path, blocks)) in &docs {
        let rows: Vec<usize> = (0..plan.expected.len())
            .filter(|&row| row_doc[row] == *doc)
            .collect();
        let doc = EntityUri::parse(doc).expect("a document id is a uri");
        let (held, losses) = files
            .renderer
            .as_a_render_holds(&doc, path, blocks)
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!(
                        "rendering {} as the plan would leave it failed: {e:#}",
                        path.display()
                    ),
                    None,
                )
            })?;
        out.extend(
            held_mismatches(plan, &ids, &rows, &held, &losses, &stored, &resolve).map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!(
                        "projecting the rows {} would hold failed: {e:#}",
                        path.display()
                    ),
                    None,
                )
            })?,
        );
    }
    Ok(out)
}

/// Put each row of `plan.expected` into `docs[row_doc[row]]` as the plan
/// writes it: a placed row with the subtree it carries, after its anchor or
/// first under its parent. The refusal of the first row that has no place
/// there.
fn lay_rows_into_documents(
    plan: &crate::dense_patch::PatchPlan,
    row_doc: &[String],
    docs: &mut std::collections::BTreeMap<String, (std::path::PathBuf, Vec<Block>)>,
    resolve: &dyn Fn(&crate::dense_patch::Ref) -> String,
) -> Option<String> {
    for (expected, doc) in plan.expected.iter().zip(row_doc) {
        let block = plan.predicted[&expected.block].clone();
        let label = &expected.label;
        let Some((parent, after)) = &expected.place else {
            let blocks = &mut docs.get_mut(doc).expect("a landing document is loaded").1;
            let Some(at) = blocks.iter().position(|b| b.id == block.id) else {
                return Some(format!(
                    "{label}: it stays where it is, yet the file {doc} its parent lands in does \
                     not hold it"
                ));
            };
            blocks[at] = block;
            continue;
        };
        let carried = docs
            .values_mut()
            .find_map(|(_, blocks)| take_subtree(blocks, block.id.as_str()))
            .unwrap_or_default();
        let blocks = &mut docs.get_mut(doc).expect("a landing document is loaded").1;
        let at = match after {
            Some(after) => {
                let after = resolve(after);
                let Some(at) = blocks.iter().position(|b| b.id.as_str() == after) else {
                    return Some(format!(
                        "{label}: the text puts it after {after}, which the file {doc} it lands \
                         in does not hold"
                    ));
                };
                1 + at
            }
            None => {
                let parent = resolve(parent);
                blocks
                    .iter()
                    .position(|b| b.parent_id.as_str() == parent)
                    .unwrap_or(blocks.len())
            }
        };
        blocks.splice(
            at..at,
            std::iter::once(block).chain(carried.into_iter().skip(1)),
        );
    }
    None
}

#[cfg(test)]
mod lay_rows_into_documents_tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use holon_api::EntityUri;
    use holon_api::block::Block;

    use super::lay_rows_into_documents;
    use crate::dense_patch::ExpectedRow;
    use crate::dense_patch::PatchPlan;
    use crate::dense_patch::Ref;

    fn row(label: &str, block: Ref, place: Option<(Ref, Option<Ref>)>) -> ExpectedRow {
        ExpectedRow {
            label: label.to_string(),
            block,
            place,
            view: Default::default(),
        }
    }

    /// A plan whose rows have no place in their document is refused by the
    /// row's name, whatever text it came from.
    #[test]
    fn a_row_without_a_place_in_its_document_is_refused_by_name() {
        let doc = EntityUri::block("d");
        let parent = EntityUri::block("parent");
        let new = Ref::New(0);
        let new_block = Block::new_text(EntityUri::block("new"), parent.clone(), "new");
        let stay = EntityUri::block("stay");
        let stay_block = Block::new_text(stay.clone(), parent.clone(), "stay");
        let resolve = |r: &Ref| match r {
            Ref::Root => doc.as_str().to_string(),
            Ref::Existing(id) => id.as_str().to_string(),
            Ref::New(_) => new_block.id.as_str().to_string(),
        };
        let parent_block = Block::new_text(parent.clone(), doc.clone(), "parent");
        for (what, expected, predicted) in [
            (
                "an anchor the document does not hold",
                row(
                    "row {#7}",
                    new.clone(),
                    Some((
                        Ref::Existing(parent.clone()),
                        Some(Ref::Existing(EntityUri::block("elsewhere"))),
                    )),
                ),
                (new.clone(), new_block.clone()),
            ),
            (
                "a row that stays, missing from its document",
                row("row {#7}", Ref::Existing(stay.clone()), None),
                (Ref::Existing(stay.clone()), stay_block.clone()),
            ),
        ] {
            let plan = PatchPlan {
                expected: vec![expected],
                predicted: [predicted].into_iter().collect(),
                ..Default::default()
            };
            let mut docs = BTreeMap::from([(
                doc.as_str().to_string(),
                (PathBuf::from("/vault/d.org"), vec![parent_block.clone()]),
            )]);
            let refusal =
                lay_rows_into_documents(&plan, &[doc.as_str().to_string()], &mut docs, &resolve)
                    .unwrap_or_else(|| panic!("{what}: the row is laid in without a place"));
            assert!(refusal.starts_with("row {#7}:"), "{what}: {refusal}");
        }
    }
}

/// The refusal of the row at which the documents the plan writes into, as
/// they would hold its rows, pass
/// [`MAX_DOCUMENT_BLOCKS_PER_PATCH`](crate::dense_patch::MAX_DOCUMENT_BLOCKS_PER_PATCH)
/// blocks together; `docs_of_row` gives each written row its documents.
fn over_document_work(
    plan: &crate::dense_patch::PatchPlan,
    docs: &std::collections::BTreeMap<String, (std::path::PathBuf, Vec<Block>)>,
    docs_of_row: &HashMap<&crate::dense_patch::Ref, Vec<String>>,
) -> Option<String> {
    use crate::dense_patch::MAX_DOCUMENT_BLOCKS_PER_PATCH;

    let mut counted: Vec<&str> = Vec::new();
    let mut blocks = 0;
    for row in &plan.written {
        let row_docs = docs_of_row
            .get(row)
            .unwrap_or_else(|| panic!("every written row has a document: {row:?}"));
        for doc in row_docs {
            if counted.contains(&doc.as_str()) {
                continue;
            }
            counted.push(doc);
            blocks += docs[doc].1.len();
        }
        if blocks > MAX_DOCUMENT_BLOCKS_PER_PATCH {
            let held: Vec<String> = counted
                .iter()
                .map(|doc| format!("{} ({} blocks)", docs[*doc].0.display(), docs[*doc].1.len()))
                .collect();
            return Some(format!(
                "{}: with this row the patch writes into {}, which hold {blocks} blocks together; \
                 one dense_patch writes into documents of at most {MAX_DOCUMENT_BLOCKS_PER_PATCH} \
                 blocks, since each write renders its documents whole — send this row in a patch \
                 of its own, or split the document",
                plan.labels[row],
                held.join(", ")
            ));
        }
    }
    None
}

/// The refusal of the row whose create or move takes the patch past
/// [`MAX_SIBLING_WORK_PER_PATCH`](crate::dense_patch::MAX_SIBLING_WORK_PER_PATCH):
/// each such row counts the rows the store holds under its new parent.
async fn over_sibling_work(
    service: &HolonService,
    plan: &crate::dense_patch::PatchPlan,
    file_id: &EntityUri,
) -> Result<Option<String>, rmcp::ErrorData> {
    use crate::dense_patch::MAX_SIBLING_WORK_PER_PATCH;
    use crate::dense_patch::PatchOp;
    use crate::dense_patch::Ref as PRef;

    let placed: Vec<(PRef, Option<String>)> = plan
        .ops
        .iter()
        .filter_map(|op| match op {
            PatchOp::Create { temp, parent, .. } => Some((PRef::New(*temp), parent)),
            PatchOp::Move {
                block_id, parent, ..
            } => Some((PRef::Existing(block_id.clone()), parent)),
            _ => None,
        })
        .map(|(row, parent)| {
            let parent = match parent {
                PRef::Root => Some(file_id.as_str().to_string()),
                PRef::Existing(id) => Some(id.as_str().to_string()),
                PRef::New(_) => None,
            };
            (row, parent)
        })
        .collect();
    let parents: HashSet<&String> = placed.iter().filter_map(|(_, p)| p.as_ref()).collect();
    if parents.is_empty() {
        return Ok(None);
    }
    let sql = format!(
        "SELECT parent_id, COUNT(*) AS siblings FROM {BLOCK_READ_TABLE} WHERE parent_id IN ({}) \
         GROUP BY parent_id",
        parents
            .iter()
            .map(|id| format!("'{}'", id.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(",")
    );
    let result = service
        .execute_query(&sql, QueryLanguage::HolonSql, HashMap::new(), None)
        .await
        .map_err(|e| {
            rmcp::ErrorData::internal_error(
                format!("dense_patch could not count the rows under its parents: {e:#}"),
                None,
            )
        })?;
    let mut siblings: HashMap<String, usize> = HashMap::new();
    for row in &result.rows {
        let counted = row
            .get("parent_id")
            .and_then(|v| v.as_string())
            .zip(row.get("siblings").and_then(|v| v.as_i64()))
            // ALLOW(ok): a row that does not convert is refused by the `ok_or_else` below
            .and_then(|(parent, count)| Some((parent.to_string(), usize::try_from(count).ok()?)));
        let (parent, count) = counted.ok_or_else(|| {
            rmcp::ErrorData::internal_error(
                format!("counting the rows under a parent gave the row {row:?}"),
                None,
            )
        })?;
        siblings.insert(parent, count);
    }
    let mut work = 0;
    for (row, parent) in &placed {
        work += parent
            .as_ref()
            .map_or(0, |p| siblings.get(p).copied().unwrap_or(0));
        if work > MAX_SIBLING_WORK_PER_PATCH {
            return Ok(Some(format!(
                "{}: with this row the rows the patch creates or moves land among {work} sibling \
                 rows in all; one dense_patch places rows among at most \
                 {MAX_SIBLING_WORK_PER_PATCH}, since placing a row costs time in its siblings — \
                 send the rows from this one on in another patch",
                plan.labels[row]
            )));
        }
    }
    Ok(None)
}

/// Removes block `id` and its descendants from `blocks` and returns them,
/// `id` first, in list order; `None` when `blocks` does not hold `id`.
fn take_subtree(blocks: &mut Vec<Block>, id: &str) -> Option<Vec<Block>> {
    let at = blocks.iter().position(|b| b.id.as_str() == id)?;
    let head = blocks.remove(at);
    let mut inside: HashSet<String> = HashSet::from([id.to_string()]);
    loop {
        let before = inside.len();
        for block in blocks.iter() {
            if inside.contains(block.parent_id.as_str()) {
                inside.insert(block.id.as_str().to_string());
            }
        }
        if inside.len() == before {
            break;
        }
    }
    let (taken, kept): (Vec<Block>, Vec<Block>) = std::mem::take(blocks)
        .into_iter()
        .partition(|b| inside.contains(b.id.as_str()));
    *blocks = kept;
    Some(std::iter::once(head).chain(taken).collect())
}

/// Each of `rows` (indexes into `plan.expected` and `ids`) that `held`, a
/// file as write-back leaves it, does not hold as edited: left out by the
/// render, absent, placed elsewhere, or reading as another row.
fn held_mismatches(
    plan: &crate::dense_patch::PatchPlan,
    ids: &[String],
    rows: &[usize],
    held: &holon_core::FileFormatParseResult,
    losses: &[holon_api::RenderLoss],
    stored: &HashMap<String, Block>,
    resolve: &dyn Fn(&crate::dense_patch::Ref) -> String,
) -> anyhow::Result<Vec<String>> {
    use holon_org_format::OrgBlockExt;
    use holon_org_format::OrgDocumentExt;

    let wanted: HashSet<&str> = rows.iter().map(|&row| ids[row].as_str()).collect();
    let vocabulary =
        holon_org_format::TaskKeywordVocabulary::from_declared(held.document.todo_keywords());
    let built = crate::dense_projection::build_projection(
        held.blocks
            .iter()
            .filter(|b| wanted.contains(b.id.as_str()))
            .cloned()
            .collect(),
        &crate::dense_projection::DocVocabularies::Uniform(vocabulary),
    )?;
    let mut out = Vec::new();
    for &row in rows {
        let (expected, id) = (&plan.expected[row], ids[row].as_str());
        // An edit passes a loss that a write is silent about: holon-work#2226.
        if let Some(loss) =
            (losses.iter()).find(|l| l.block.as_str() == id && l.kind.told_by_a_write())
        {
            out.push(format!(
                "{}: its org file leaves out a value: {loss}",
                expected.label
            ));
            continue;
        }
        let Some(block) = held.blocks.iter().find(|b| b.id.as_str() == id) else {
            out.push(format!("{}: its org file does not hold it", expected.label));
            continue;
        };
        if let Some((parent, after)) = &expected.place {
            let want = resolve(parent);
            if block.parent_id.as_str() != want {
                out.push(format!(
                    "{}: its org file holds it under {}, not {want}",
                    expected.label,
                    block.parent_id.as_str()
                ));
                continue;
            }
            // A dense text holds one row per TEXT block, so `after` names a
            // text sibling; the body/source children an org file renders before
            // the child headings are not rows and never precede one.
            let siblings: Vec<&str> = held
                .blocks
                .iter()
                .filter(|b| b.parent_id.as_str() == want && b.content_type == ContentType::Text)
                .map(|b| b.id.as_str())
                .collect();
            let at = siblings
                .iter()
                .position(|s| *s == id)
                .expect("the block is among its parent's children");
            let follows = at.checked_sub(1).map(|i| siblings[i].to_string());
            let want_after = after.as_ref().map(resolve);
            if follows != want_after {
                out.push(format!(
                    "{}: its org file places it after {follows:?}, not {want_after:?}",
                    expected.label
                ));
                continue;
            }
        }
        let shown = built.records[id]
            .shown
            .as_ref()
            .expect("every projected text block is shown with a token");
        if *shown != expected.view {
            out.push(format!(
                "{}: its org file holds it as {shown:?}, not as the edited {:?}",
                expected.label, expected.view
            ));
            continue;
        }
        let in_store = stored[id]
            .get_property("task_state_category")
            .and_then(|v| v.as_string().map(str::to_string));
        let in_file = block.task_state().map(|s| s.category.as_str().to_string());
        if in_store != in_file {
            out.push(format!(
                "{}: its org file reads its task state as {in_file:?}, the store holds \
                 {in_store:?}",
                expected.label
            ));
        }
    }
    Ok(out)
}

/// Each expected row that `stored` does not show as expected: absent, under
/// another parent, or projecting to another row.
fn mismatched_rows(
    plan: &crate::dense_patch::PatchPlan,
    ids: &[String],
    stored: &HashMap<String, Block>,
    siblings: &HashMap<String, Vec<String>>,
    vocabularies: &crate::dense_projection::DocVocabularies,
    resolve: &dyn Fn(&crate::dense_patch::Ref) -> String,
) -> anyhow::Result<Vec<String>> {
    let blocks: Vec<Block> = ids
        .iter()
        .filter_map(|id| stored.get(id).cloned())
        .collect();
    let built = crate::dense_projection::build_projection(blocks, vocabularies)?;
    let mut out = Vec::new();
    for (expected, id) in plan.expected.iter().zip(ids) {
        let Some(block) = stored.get(id) else {
            out.push(format!("{}: {id} is not in the store", expected.label));
            continue;
        };
        if let Some((parent, after)) = &expected.place {
            let want = resolve(parent);
            if block.parent_id.as_str() != want {
                out.push(format!(
                    "{}: it hangs under {}, not {want}",
                    expected.label,
                    block.parent_id.as_str()
                ));
                continue;
            }
            let order = &siblings[&want];
            let Some(at) = order.iter().position(|s| s == id) else {
                out.push(format!(
                    "{}: it is not among the children of {want}",
                    expected.label
                ));
                continue;
            };
            let follows = at.checked_sub(1).map(|i| order[i].clone());
            let want_after = after.as_ref().map(resolve);
            if follows != want_after {
                out.push(format!(
                    "{}: it follows {follows:?} among its siblings, not {want_after:?}",
                    expected.label
                ));
                continue;
            }
        }
        let shown = built.records[id.as_str()]
            .shown
            .as_ref()
            .expect("every projected text block is shown with a token");
        if *shown != expected.view {
            out.push(format!(
                "{}: it reads back as {shown:?}, not as the edited {:?}",
                expected.label, expected.view
            ));
            continue;
        }
        if let Some(why) = stored_category_mismatch(block, vocabularies) {
            out.push(format!("{}: {why}", expected.label));
        }
    }
    Ok(out)
}

/// Why `block`'s stored `task_state_category` is not the category its
/// document's ring gives its keyword, when it is not. The dense text shows the
/// keyword only, so this pair is checked on the stored row.
fn stored_category_mismatch(
    block: &Block,
    vocabularies: &crate::dense_projection::DocVocabularies,
) -> Option<String> {
    let stored = block
        .get_property("task_state_category")
        .and_then(|v| v.as_string().map(str::to_string));
    let keyword = block
        .get_property("task_state")
        .and_then(|v| v.as_string().map(str::to_string));
    let want = keyword.as_ref().map(|keyword| {
        crate::dense_projection::state_in(vocabularies.under(&block.parent_id), keyword)
            .category
            .as_str()
            .to_string()
    });
    (stored != want).then(|| {
        format!(
            "the store holds its task state {keyword:?} with the category {stored:?}, where its \
             document's ring gives {want:?}"
        )
    })
}

/// The report for a patch whose every op landed but whose rows the store does
/// not show as the edited text does.
fn readback_error(
    plan: &crate::dense_patch::PatchPlan,
    new_ids: &HashMap<usize, MintedBlock>,
    mismatched: Vec<String>,
    rollback: RollbackOutcome,
) -> rmcp::ErrorData {
    let dispatched: Vec<_> = plan
        .ops
        .iter()
        .map(|op| patch_op_row(op, new_ids, Dispatched::Yes))
        .collect();
    let refusal = match &rollback {
        RollbackOutcome::RolledBack(rolled) => {
            return rmcp::ErrorData::internal_error(
                format!(
                    "ROLLED BACK: all {} op(s) landed, but the store or the org file does not \
                     read back as the edited text, so they were undone at the write authority.{} \
                     Rows: {}",
                    dispatched.len(),
                    lost_disclosure(&rolled.lost),
                    mismatched.join("; ")
                ),
                Some(serde_json::json!({
                    "partial_apply": false,
                    "rollback": "rolled_back",
                    "applied": [],
                    "reverted": dispatched,
                    "lost_concurrent_writes": rolled.lost,
                    "mismatched_rows": mismatched,
                })),
            );
        }
        RollbackOutcome::Refused(reason) => reason.to_string(),
        RollbackOutcome::Unavailable => {
            "this session's SQL write authority offers no batch rollback".to_string()
        }
    };
    rmcp::ErrorData::internal_error(
        format!(
            "APPLIED INEXACTLY: all {} op(s) ARE in the store, but the store or the org file \
             does not read back as the edited text. Rollback refused: {refusal}. Reconcile these rows with dense_query \
             before any retry: {}",
            dispatched.len(),
            mismatched.join("; ")
        ),
        Some(serde_json::json!({
            "partial_apply": true,
            "rollback": "refused",
            "rollback_refused": refusal,
            "applied": dispatched,
            "mismatched_rows": mismatched,
        })),
    )
}

/// The sentence a rollback report owes for writes the undo took with it.
fn lost_disclosure(lost: &[holon_core::LostWrite]) -> String {
    if lost.is_empty() {
        return String::new();
    }
    format!(
        " The undo also lost {} write(s) that were not this patch's, made inside its window into \
         a block that only the patch's writes kept alive: {}. Re-check those blocks.",
        lost.len(),
        lost.iter()
            .map(|w| format!("{} ({})", w.block, w.doc))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// What became of the ops a failed patch had already dispatched.
enum RollbackOutcome {
    /// The patch's own writes were undone at the write authority. Writes that
    /// were not the patch's stay, except those named in `lost`.
    RolledBack(holon_core::RolledBack),
    /// The authority has a rollback and would not perform this one. Every
    /// variant leaves the dispatched ops in the store.
    Refused(holon_core::RollbackRefused),
    /// This session's write authority offers no rollback at all.
    Unavailable,
}

/// A plan row as a partial-apply report names it.
///
/// A create's minted id is disclosed ONLY for a row that actually ran: an id
/// minted for an op that never dispatched addresses no row in the store, and
/// under the same `block` key the applied rows use it would send a reconciling
/// caller hunting a phantom.
fn patch_op_row(
    op: &crate::dense_patch::PatchOp,
    new_ids: &HashMap<usize, MintedBlock>,
    dispatched: Dispatched,
) -> serde_json::Value {
    use crate::dense_patch::PatchOp;

    let mut row = describe_patch_op(op);
    if let PatchOp::Create { temp, .. } = op {
        let minted = new_ids
            .get(temp)
            .unwrap_or_else(|| panic!("plan_block_ids mints every create; #{temp} is missing"));
        let obj = row
            .as_object_mut()
            .expect("describe_patch_op emits a JSON object");
        match dispatched {
            Dispatched::Yes => obj.insert("block".into(), serde_json::json!(minted.uri)),
            Dispatched::No => obj.insert("block".into(), serde_json::json!(null)),
        };
    }
    row
}

/// Whether a reported plan row reached the engine — which decides whether its
/// minted id addresses anything.
#[derive(Debug, Clone, Copy)]
enum Dispatched {
    Yes,
    No,
}

/// The report a mid-plan engine failure owes its caller.
///
/// `dense_patch` holds no transaction over its ops: op `index` failing leaves
/// ops `0..index` dispatched. Where the write authority offers a guarded
/// rollback those ops are taken back and the caller may re-apply the whole
/// corrected patch; otherwise they are in the store, and naming them is what
/// keeps a retry from duplicating them.
fn partial_apply_error(
    plan: &crate::dense_patch::PatchPlan,
    new_ids: &HashMap<usize, MintedBlock>,
    index: usize,
    cause: rmcp::ErrorData,
    rollback: RollbackOutcome,
) -> rmcp::ErrorData {
    let dispatched: Vec<_> = plan.ops[..index]
        .iter()
        .map(|op| patch_op_row(op, new_ids, Dispatched::Yes))
        .collect();
    let not_applied: Vec<_> = plan.ops[index + 1..]
        .iter()
        .map(|op| patch_op_row(op, new_ids, Dispatched::No))
        .collect();
    // The failing op reached the engine, so its minted id may address a row.
    let failed = patch_op_row(&plan.ops[index], new_ids, Dispatched::Yes);

    let (op, total) = (index + 1, plan.ops.len());
    let refusal = match &rollback {
        RollbackOutcome::RolledBack(rolled) => {
            return rmcp::ErrorData::internal_error(
                format!(
                    "ROLLED BACK: op {op} of {total} failed, and this patch's writes from the {} \
                     op(s) dispatched before it, and from op {op} itself, were undone at the write \
                     authority. Writes that were not this patch's stay.{} Fix the plan and \
                     re-apply the whole patch. Cause: {}",
                    dispatched.len(),
                    lost_disclosure(&rolled.lost),
                    cause.message
                ),
                Some(serde_json::json!({
                    "partial_apply": false,
                    "rollback": "rolled_back",
                    "applied": [],
                    "reverted": dispatched,
                    "lost_concurrent_writes": rolled.lost,
                    "failed": failed,
                    "not_applied": not_applied,
                })),
            );
        }
        RollbackOutcome::Refused(reason) => reason.to_string(),
        RollbackOutcome::Unavailable => "this session's SQL write authority offers no batch \
                                         rollback"
            .to_string(),
    };
    let message = if dispatched.is_empty() {
        format!(
            "the patch applied NOTHING before its first op failed — no later op ran, and only op \
             1 itself may have partly landed. Rollback refused: {refusal}. Cause: {}",
            cause.message
        )
    } else {
        format!(
            "PARTIAL APPLY: op {op} of {total} failed, and the {} op(s) before it ARE in the \
             store. Rollback refused: {refusal}. Do NOT re-apply this patch as-is: reconcile the \
             rows under `applied` first (op {op} may itself have partly landed). Cause: {}",
            dispatched.len(),
            cause.message
        )
    };

    rmcp::ErrorData::internal_error(
        message,
        Some(serde_json::json!({
            "partial_apply": !dispatched.is_empty(),
            "rollback": "refused",
            "rollback_refused": refusal,
            "applied": dispatched,
            "failed": failed,
            "not_applied": not_applied,
        })),
    )
}

/// One engine call a plan op stands for.
struct PatchCall {
    op_name: &'static str,
    params: StorageEntity,
    /// The org parser's carriers the author's text gives this call.
    carriers: Vec<holon_org_format::ParsedCarrier>,
    /// What a failure names, e.g. `move_block on block:x`.
    what: String,
}

impl PatchCall {
    fn new(op_name: &'static str, what: String, params: Vec<(&str, Value)>) -> Self {
        Self {
            op_name,
            params: params.into_iter().map(|(k, v)| (k.into(), v)).collect(),
            carriers: Vec::new(),
            what,
        }
    }

    fn carrying(self, carriers: &[holon_org_format::ParsedCarrier]) -> Self {
        Self {
            carriers: carriers.to_vec(),
            ..self
        }
    }

    /// The op the engine dispatches for this call: its params with the
    /// carriers written in, as the shape gate must judge it.
    fn judged(&self) -> anyhow::Result<holon_api::Operation> {
        let entity = EntityName::new("block");
        let params = holon::api::operation_engine::with_parsed_carriers(
            &entity,
            self.op_name,
            self.params.clone(),
            &self.carriers,
        )?;
        Ok(holon_api::Operation::from_params(
            "block",
            self.op_name,
            self.op_name,
            params.into_iter().map(|(k, v)| (k.to_string(), v)),
        ))
    }

    fn set_field(id: &str, field: &str, value: Value) -> Self {
        Self::new(
            "set_field",
            format!("set_field({field}) on {id}"),
            vec![
                ("id", Value::String(id.to_string())),
                ("field", Value::String(field.to_string())),
                ("value", value),
            ],
        )
    }
}

/// The engine calls of ONE plan op, its references resolved against the
/// plan's minted ids.
fn patch_op_calls(
    op: &crate::dense_patch::PatchOp,
    new_ids: &HashMap<usize, MintedBlock>,
    file_id: &EntityUri,
) -> Result<(Vec<PatchCall>, AppliedKind), rmcp::ErrorData> {
    use crate::dense_patch::PatchOp;
    use crate::dense_patch::Ref as PRef;

    let minted = |t: usize| -> Result<&MintedBlock, rmcp::ErrorData> {
        new_ids.get(&t).ok_or_else(|| {
            rmcp::ErrorData::internal_error(
                format!("plan referenced new block #{t} past resolution"),
                None,
            )
        })
    };
    let resolve = |r: &PRef| -> Result<String, rmcp::ErrorData> {
        Ok(match r {
            PRef::Root => file_id.as_str().to_string(),
            PRef::Existing(id) => id.as_str().to_string(),
            PRef::New(t) => minted(*t)?.uri.clone(),
        })
    };

    Ok(match op {
        PatchOp::Create {
            temp,
            parent,
            after,
            content,
            task_state,
            attributes,
            carriers,
        } => {
            let minted = minted(*temp)?;
            let mut params = vec![
                ("id", Value::String(minted.uri.clone())),
                ("parent_id", Value::String(resolve(parent)?)),
                ("content", Value::String(content.text.clone())),
                ("marks", create_marks_value(content)),
                ("content_type", Value::String("text".to_string())),
                ("ID", Value::String(minted.bare.clone())),
            ];
            if let Some(st) = task_state {
                params.push(("task_state", Value::String(st.keyword.clone())));
            }
            // An empty Array would issue a junction-clearing DELETE for a row
            // that cannot have tags yet.
            if !attributes.tags.is_empty() {
                params.push((EdgeField::Tags.column(), tags_value(&attributes.tags)));
            }
            let keys: Vec<String> = attributes
                .properties
                .keys()
                .map(|key| holon_org_format::AuthoredKey::new(key).property())
                .collect();
            for ((key, value), column) in attributes.properties.iter().zip(&keys) {
                assert!(
                    params.iter().all(|(k, _)| k != column),
                    "plan_patch refuses property keys that name a create param; `{key}` got through"
                );
                params.push((column.as_str(), Value::String(value.clone())));
            }
            // `Null` is "the first child": an absent key would append.
            let anchor = match after {
                Some(a) => Value::String(resolve(a)?),
                None => Value::Null,
            };
            params.push((POSITION_AFTER_BLOCK_ID_PARAM, anchor));
            (
                vec![PatchCall::new("create", "create".to_string(), params).carrying(carriers)],
                AppliedKind::Created,
            )
        }
        PatchOp::SetContent { block_id, content } => (
            vec![PatchCall::set_field(
                block_id.as_str(),
                "content",
                rich_content_value(content),
            )],
            AppliedKind::Updated,
        ),
        // The authority writes the category with the keyword and clears both
        // on REMOVED.
        PatchOp::SetState {
            block_id,
            task_state,
        } => (
            vec![PatchCall::set_field(
                block_id.as_str(),
                "task_state",
                match task_state {
                    Some(st) => Value::String(st.keyword.clone()),
                    None => Value::REMOVED,
                },
            )],
            AppliedKind::Updated,
        ),
        PatchOp::SetTags { block_id, tags } => (
            vec![PatchCall::set_field(
                block_id.as_str(),
                EdgeField::Tags.column(),
                tags_value(tags),
            )],
            AppliedKind::Updated,
        ),
        PatchOp::SetProperty {
            block_id,
            key,
            value,
        } => (
            vec![PatchCall::set_field(
                block_id.as_str(),
                &key.property(),
                match value {
                    Some(v) => Value::String(v.clone()),
                    None => Value::REMOVED,
                },
            )],
            AppliedKind::Updated,
        ),
        PatchOp::SetCarrier { block_id, carrier } => (
            vec![
                PatchCall::new(
                    "set_field",
                    format!("set_field({}) on {block_id}", carrier.key()),
                    vec![("id", Value::String(block_id.as_str().to_string()))],
                )
                .carrying(std::slice::from_ref(carrier)),
            ],
            AppliedKind::Updated,
        ),
        // `parent_id` is REQUIRED (the `move_block` op's param bridge rejects
        // its absence) and the anchor key MUST be `after_block_id`: the op's
        // macro bridge maps params by exact arg name and drops any other key.
        PatchOp::Move {
            block_id,
            parent,
            after,
        } => {
            let after_id = match after {
                Some(a) => Value::String(resolve(a)?),
                None => Value::Null,
            };
            (
                vec![PatchCall::new(
                    "move_block",
                    format!("move_block on {}", block_id.as_str()),
                    vec![
                        ("id", Value::String(block_id.as_str().to_string())),
                        ("parent_id", Value::String(resolve(parent)?)),
                        ("after_block_id", after_id),
                    ],
                )],
                AppliedKind::Moved,
            )
        }
        PatchOp::Delete { block_id } => (
            vec![PatchCall::new(
                "delete_subtree",
                "delete".to_string(),
                vec![("id", Value::String(block_id.as_str().to_string()))],
            )],
            AppliedKind::Deleted,
        ),
    })
}

/// Dispatch the engine calls of ONE plan op.
async fn dispatch_patch_op(
    service: &HolonService,
    calls: &[PatchCall],
    kind: AppliedKind,
) -> Result<AppliedKind, rmcp::ErrorData> {
    for call in calls {
        service
            .execute_with_parsed_carriers(
                &EntityName::new("block"),
                call.op_name,
                call.params.clone(),
                &call.carriers,
            )
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(format!("{} failed: {e:#}", call.what), None)
            })?;
    }
    Ok(kind)
}

/// The `tags` edge param: a string Array, the carrier both write legs read.
fn tags_value(tags: &holon_api::Tags) -> Value {
    Value::Array(tags.iter().map(|t| Value::String(t.clone())).collect())
}

/// One-line JSON description of a planned patch op (for dense_patch dry_run).
fn describe_patch_op(op: &crate::dense_patch::PatchOp) -> serde_json::Value {
    use crate::dense_patch::PatchOp;
    use crate::dense_patch::Ref as PRef;
    fn describe_ref(r: &PRef) -> serde_json::Value {
        match r {
            PRef::Root => serde_json::json!("root"),
            PRef::Existing(id) => serde_json::json!(id.as_str()),
            PRef::New(t) => serde_json::json!(format!("new#{t}")),
        }
    }
    match op {
        // `parent`/`after` are disclosed so a dry_run mirrors the EXECUTED op
        // stream. A positioned create is a SINGLE create op carrying
        // `after_block_id` — no follow-up `move_block` (the create-then-move
        // seam was retired 2026-07-27; positioning is atomic in the create).
        PatchOp::Create {
            content,
            parent,
            after,
            attributes,
            carriers,
            ..
        } => serde_json::json!({
            "op": "create",
            "content": content.text,
            "marks": describe_marks(content),
            "parent": describe_ref(parent),
            "after": after.as_ref().map(describe_ref),
            "tags": attributes.tags.to_vec(),
            "properties": attributes.properties,
            "carriers": carriers.iter().map(|c| (c.key(), c.value())).collect::<std::collections::BTreeMap<_, _>>(),
        }),
        PatchOp::SetCarrier { block_id, carrier } => serde_json::json!({
            "op": "set_carrier",
            "block": block_id.as_str(),
            "carrier": carrier.key(),
            "value": carrier.value(),
        }),
        PatchOp::SetTags { block_id, tags } => serde_json::json!({
            "op": "set_tags",
            "block": block_id.as_str(),
            "tags": tags.to_vec(),
        }),
        PatchOp::SetProperty {
            block_id,
            key,
            value,
        } => serde_json::json!({
            "op": "set_property",
            "block": block_id.as_str(),
            "key": key.as_str(),
            "value": value,
        }),
        PatchOp::SetContent { block_id, content } => {
            serde_json::json!({
                "op": "set_content",
                "block": block_id.as_str(),
                "content": content.text,
                "marks": describe_marks(content),
            })
        }
        PatchOp::SetState {
            block_id,
            task_state,
        } => serde_json::json!({
            "op": "set_state",
            "block": block_id.as_str(),
            "state": task_state.as_ref().map(|s| s.keyword.clone()),
        }),
        PatchOp::Move {
            block_id,
            parent,
            after,
        } => serde_json::json!({
            "op": "move",
            "block": block_id.as_str(),
            "parent": describe_ref(parent),
            "after": after.as_ref().map(describe_ref),
        }),
        PatchOp::Delete { block_id } => {
            serde_json::json!({"op": "delete_subtree", "block": block_id.as_str()})
        }
    }
}

/// Read the canonical `assigned-to` value for a block straight from
/// `block_raw`.
async fn read_assigned_to(
    engine: &Arc<holon::api::backend_engine::BackendEngine>,
    id: &str,
) -> Result<Option<String>, rmcp::ErrorData> {
    let sql = "SELECT json_extract(properties, '$.assigned-to') AS assigned_to FROM block_raw \
               WHERE id = $id"
        .to_string();
    let mut params = HashMap::new();
    params.insert("id".to_string(), Value::String(id.to_string()));
    let rows = engine.execute_query(sql, params, None).await.map_err(|e| {
        rmcp::ErrorData::internal_error(format!("read assigned-to failed: {e}"), None)
    })?;
    Ok(rows.into_iter().next().and_then(|row| {
        row.get("assigned_to").and_then(|v| match v {
            Value::String(s) if !s.is_empty() => Some(s.clone()),
            _ => None,
        })
    }))
}

/// Parse one agent-supplied `requires` target into a stored block id.
///
/// A bare slug gets the `block:` scheme. An id carrying a DIFFERENT scheme is
/// refused rather than prefixed: `ensure_block_prefix` would turn `doc:notes`
/// into `block:doc:notes`, a stored cross-reference that resolves to nothing.
fn parse_requires_target(raw: &str) -> Result<String, rmcp::ErrorData> {
    if raw.is_empty() {
        return Err(rmcp::ErrorData::invalid_params(
            "`requires` contains an empty id".to_string(),
            None,
        ));
    }
    match raw.split_once(':') {
        None => ensure_block_prefix(raw),
        Some(("block", _)) => Ok(raw.to_string()),
        Some((scheme, _)) => Err(rmcp::ErrorData::invalid_params(
            format!(
                "`requires` target {raw:?} carries the {scheme:?} scheme — this tool takes block \
                 ids only (a bare slug, or a `block:`-prefixed id)"
            ),
            None,
        )),
    }
}

/// The `requires` targets that resolve to no existing block, in the caller's
/// order.
///
/// `block_requires.required_id` carries NO foreign key: the target column is
/// deliberately unconstrained so a forward or cross-file `:REQUIRES:` edge
/// cannot abort a whole org ingest. Bulk ingest needs that latitude; an
/// interactive tool call does not, and a dangling target there is invisible —
/// `block_requirement_edges_matview` INNER-JOINs it away, so the task is simply
/// never blocked. Hence the existence check lives at THIS boundary, not in the
/// schema.
async fn unresolvable_requires(
    engine: &Arc<holon::api::backend_engine::BackendEngine>,
    targets: &[String],
) -> Result<Vec<String>, rmcp::ErrorData> {
    if targets.is_empty() {
        return Ok(Vec::new());
    }
    let mut params = HashMap::new();
    let placeholders: Vec<String> = targets
        .iter()
        .enumerate()
        .map(|(i, target)| {
            let key = format!("r{i}");
            params.insert(key.clone(), Value::String(target.clone()));
            format!("${key}")
        })
        .collect();
    let sql = format!(
        "SELECT id FROM block_raw WHERE id IN ({})",
        placeholders.join(", ")
    );
    let rows = engine.execute_query(sql, params, None).await.map_err(|e| {
        rmcp::ErrorData::internal_error(
            format!("`requires` target existence check failed: {e}"),
            None,
        )
    })?;

    let mut found = std::collections::HashSet::new();
    for row in rows {
        let Some(Value::String(id)) = row.get("id") else {
            return Err(rmcp::ErrorData::internal_error(
                format!("block_raw.id came back as a non-string value: {row:?}"),
                None,
            ));
        };
        found.insert(id.clone());
    }
    Ok(targets
        .iter()
        .filter(|t| !found.contains(*t))
        .cloned()
        .collect())
}

/// Refuse a params key that the WRITER INTERPRETS rather than stores.
///
/// The operation-control namespace (`_order_rekeys`, `after_block_id`,
/// `_routing_*`, `_expected_*`) is how in-process callers instruct the storage
/// layer. Accepted from a client it becomes a set of write primitives the
/// intent boundary otherwise refuses — `_order_rekeys` rewrites any row's
/// `sort_key` with no `FieldDelta`, no inverse and no undo, which is precisely
/// what `BlockWriteField::parse` refuses when it rejects `sort_key` (ADR 0005:
/// the order key is internal). Refuse loudly rather than strip, so a client
/// that meant something by the key learns it did nothing.
fn reject_operation_control_key(key: &str) -> Result<(), rmcp::ErrorData> {
    if holon_core::block_ordering::is_operation_control_param(key) {
        return Err(rmcp::ErrorData::invalid_params(
            format!(
                "{key:?} is an internal operation-control parameter and cannot be set through \
                 this tool — remove it"
            ),
            None,
        ));
    }
    Ok(())
}

/// An entity name an agent sent: refused before it reaches any dispatch.
pub(crate) fn parse_entity_param(raw: &str) -> Result<EntityName, rmcp::ErrorData> {
    raw.parse::<EntityName>()
        .map_err(|e| rmcp::ErrorData::invalid_params(format!("`entity_name`: {e}"), None))
}

fn json_map_to_storage_entity(
    map: HashMap<String, serde_json::Value>,
) -> Result<StorageEntity, rmcp::ErrorData> {
    map.into_iter()
        .map(|(k, v)| {
            reject_operation_control_key(&k)?;
            Ok((std::sync::Arc::from(k.as_str()), json_to_holon_value(v)))
        })
        .collect()
}

fn format_display_tree(
    tree: &holon_frontend::view_model::ViewModel,
    format: &str,
) -> Result<String, rmcp::ErrorData> {
    match format {
        "json" => serde_json::to_string_pretty(tree).map_err(|e| {
            rmcp::ErrorData::internal_error(
                "serialization_failed",
                Some(serde_json::json!({"error": e.to_string()})),
            )
        }),
        _ => Ok(tree.pretty_print(0)),
    }
}

/// Same rendering, plus the rects the frontend actually painted for each
/// entity-bound node. A `None` provider is disclosed in the output — the
/// caller never has to guess whether "no geometry" means "not painted" or
/// "nobody was measuring".
fn format_display_tree_with_geometry(
    tree: &holon_frontend::view_model::ViewModel,
    format: &str,
    geometry: Option<&dyn holon_frontend::geometry::GeometryProvider>,
) -> Result<String, rmcp::ErrorData> {
    let value = serde_json::to_value(tree).map_err(|e| {
        rmcp::ErrorData::internal_error(
            "serialization_failed",
            Some(serde_json::json!({"error": e.to_string()})),
        )
    })?;
    match format {
        "json" => {
            let annotated = crate::describe_ui_geometry::annotate_json(&value, geometry);
            serde_json::to_string_pretty(&annotated).map_err(|e| {
                rmcp::ErrorData::internal_error(
                    "serialization_failed",
                    Some(serde_json::json!({"error": e.to_string()})),
                )
            })
        }
        _ => {
            let report = crate::describe_ui_geometry::geometry_text_report(&value, geometry);
            Ok(format!("{}\n{report}", tree.pretty_print(0)))
        }
    }
}

/// The tool's OWN named source block. `now_for_agent` executes THIS, so the
/// eligibility contract — including "a dangling `:REQUIRES:` target blocks the
/// task" — lives in the vault, with no second copy in the tool.
///
/// Distinct from the page's `now-query::src::0`: that one renders Now.org and
/// binds NO params, so it cannot carry the agent scope.
pub const NOW_QUERY_SOURCE_BLOCK: &str = "block:now-for-agent::src::0";

/// The smallest [`NOW_QUERY_SOURCE_BLOCK`] that `now_for_agent` accepts.
fn minimal_now_query_sql() -> String {
    format!(
        "SELECT b.* FROM block b {REQUIRES_DONE_JOINS_SQL} WHERE json_extract(b.properties, \
         '$.task_state') IN ($state_todo, $state_doing) AND json_extract(b.properties, '$.gate') \
         = 'G1' AND (json_extract(b.properties, '$.assigned-to') IS NULL OR \
         json_extract(b.properties, '$.assigned-to') = $agent_id) AND (EXISTS (SELECT 1 FROM \
         block_tags bt WHERE bt.block_id = b.id AND bt.tag = 'agent') OR NOT EXISTS (SELECT 1 \
         FROM block_tags bt WHERE bt.block_id = b.id AND bt.tag = 'human-only')) {} ORDER BY CASE \
         WHEN json_extract(b.properties, '$.assigned-to') = $agent_id THEN 0 ELSE 1 END, \
         json_extract(b.properties, '$.priority') NULLS LAST, COALESCE(json_extract(b.properties, \
         '$.Effort'), json_extract(b.properties, '$.effort')), b.id LIMIT $limit",
        requires_done_having_sql()
    )
}

/// `#[tool]` takes only a literal, so the SQL joins the description of
/// `now_for_agent` here.
pub(crate) fn backend_tools() -> ToolRouter<HolonMcpServer> {
    let mut router = HolonMcpServer::tool_router_backend();
    let tool = router.map.get_mut("now_for_agent").expect("a backend tool");
    let text = tool.attr.description.take().expect("its #[tool] text");
    tool.attr.description = Some(format!("{text} {}", minimal_now_query_sql()).into());
    router
}

/// The params `now_for_agent` binds; the block must reference every one. A
/// param a block ignores is not an error the engine reports, and the
/// one that would go missing here is the agent scope — the tool would
/// hand out another agent's claimed work while looking correct.
const NOW_QUERY_PARAMS: [&str; 4] = ["$agent_id", "$state_todo", "$state_doing", "$limit"];

#[tool_router(router = tool_router_backend, vis = "pub(crate)")]
impl HolonMcpServer {
    #[tool(description = "Create a table with specified schema")]
    async fn create_table(
        &self,
        Parameters(params): Parameters<CreateTableParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        use holon::api::holon_service::ColumnDef;

        let columns: Vec<ColumnDef> = params
            .columns
            .iter()
            .map(|col| ColumnDef {
                name: col.name.clone(),
                sql_type: col.sql_type.clone(),
                primary_key: col.primary_key,
                default: col.default.clone(),
            })
            .collect();

        self.service()
            .create_table(&params.table_name, &columns)
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("Failed to create table '{}': {}", params.table_name, e),
                    None,
                )
            })?;

        Ok(CallToolResult::success(vec![Content::text(format!(
            "Table '{}' created successfully",
            params.table_name
        ))]))
    }

    #[tool(description = "Insert rows into a table")]
    async fn insert_data(
        &self,
        Parameters(params): Parameters<InsertDataParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let holon_rows: Vec<HashMap<String, Value>> = params
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|(k, v)| (k.clone(), json_to_holon_value(v.clone())))
                    .collect()
            })
            .collect();

        let count = self
            .service()
            .insert_data(&params.table_name, &holon_rows)
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("Failed to insert into '{}': {}", params.table_name, e),
                    None,
                )
            })?;

        Ok(CallToolResult::success(vec![Content::text(format!(
            "{} rows inserted",
            count
        ))]))
    }

    #[tool(
        description = "Create a new entity type at runtime. Pass type_definition as a JSON \
                       object: {name, fields: [{name, sql_type, primary_key?, nullable?, \
                       indexed?}], primary_key?, graph_label?, id_references?}. Creates the \
                       extension table, registers in TypeRegistry and GQL graph."
    )]
    async fn create_entity_type(
        &self,
        Parameters(params): Parameters<CreateEntityTypeParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let type_def: holon_api::TypeDefinition = serde_json::from_value(params.type_definition)
            .map_err(|e| {
                rmcp::ErrorData::invalid_params(format!("Invalid TypeDefinition: {e}"), None)
            })?;

        let name = type_def.name.clone();

        if type_def.services.is_some() {
            return Err(rmcp::ErrorData::invalid_params(
                format!(
                    "type '{name}' declares `services`, which MCP-created types cannot carry: \
                     their rows live in table '{name}', but search reads a type's rows from \
                     the Turso adapter's raw table, which MCP does not create"
                ),
                None,
            ));
        }

        // A missing registry is a WIRING error, not a reason to skip: silently
        // creating the extension table without registering the type leaves an
        // entity SQL can see but no link, query or profile can resolve.
        let registry = self.type_registry.as_ref().ok_or_else(|| {
            rmcp::ErrorData::internal_error(
                format!(
                    "cannot register type '{name}': this MCP server was built without a \
                     TypeRegistry — the entity would exist in SQL but resolve nowhere"
                ),
                None,
            )
        })?;
        let refused = |e: anyhow::Error| {
            rmcp::ErrorData::internal_error(format!("Failed to register type '{name}': {e}"), None)
        };
        registry.check(&type_def).map_err(refused)?;

        // The table exists before the type is registered, so no reader resolves
        // a type whose table is missing.
        if !type_def.fields.is_empty() {
            use holon::storage::SchemaModule;
            let module =
                holon::storage::dynamic_schema_module::DynamicSchemaModule::new(type_def.clone());
            let engine = self.engine();
            let db_handle = engine.db_handle();
            module.ensure_schema(db_handle).await.map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("Failed to create table for '{}': {e}", name),
                    None,
                )
            })?;
            db_handle
                .mark_available(module.provides())
                .await
                .map_err(|e| {
                    rmcp::ErrorData::internal_error(
                        format!("Failed to mark resources for '{}': {e}", name),
                        None,
                    )
                })?;
        }

        registry.register(type_def.clone()).map_err(refused)?;

        // Register in GQL graph for query support
        self.engine().register_entity_type(type_def);

        Ok(CallToolResult::success(vec![Content::text(format!(
            "Entity type '{}' created successfully",
            name
        ))]))
    }

    #[tool(description = "Drop a table")]
    async fn drop_table(
        &self,
        Parameters(params): Parameters<DropTableParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        self.service()
            .drop_table(&params.table_name)
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("Failed to drop table '{}': {}", params.table_name, e),
                    None,
                )
            })?;

        Ok(CallToolResult::success(vec![Content::text(format!(
            "Table '{}' dropped successfully",
            params.table_name
        ))]))
    }

    #[tool(
        description = "Execute a query in PRQL, GQL, or SQL and return results. Set language to \
                       'prql', 'gql', or 'sql'. This uses a very similar mechanism as the UI does \
                       and adds information about widget specs, operations and profiles. Use this \
                       if you need to debug backend -> UI interaction. Results default to TOON, a \
                       dense tabular encoding that emits each column name once in a header \
                       (`rows[N]{cols}:` then one comma-separated line per row) instead of \
                       repeating it per row. Set format='json' for plain JSON rows, e.g. for \
                       highly heterogeneous shapes or rows dominated by nested JSON blobs."
    )]
    async fn execute_query(
        &self,
        Parameters(params): Parameters<ExecuteQueryParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let context = self
            .service()
            .build_context(
                params.context_id.as_deref(),
                params.context_parent_id.as_deref(),
            )
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(format!("Failed to resolve context: {e:#}"), None)
            })?;

        let mut holon_params = HashMap::new();
        for (k, v) in &params.params {
            holon_params.insert(k.clone(), json_to_holon_value(v.clone()));
        }

        let language = params
            .language
            .parse::<QueryLanguage>()
            .map_err(|e| rmcp::ErrorData::invalid_params(format!("Invalid language: {e}"), None))?;

        let query_result = self
            .service()
            .execute_query(&params.query, language, holon_params, context)
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("Query failed: {e:#}"),
                    Some(serde_json::json!({"query": params.query, "language": params.language})),
                )
            })?;

        let duration_ms = query_result.duration.as_secs_f64() * 1000.0;
        let include_profile = params.include_profile.unwrap_or(false);
        let format = parse_output_format(params.format.as_deref())?;
        self.finalize_query_response(
            &query_result.rows,
            Some(duration_ms),
            include_profile,
            format,
        )
    }

    #[tool(
        description = "Execute the query stored in a source block by block_id. Looks up the \
                       block's `content` (the query) and `source_language` (one of holon_prql / \
                       holon_gql / holon_sql), then dispatches through the same path as \
                       `execute_query`. Use this to run live source-block queries (e.g. the \
                       Now.org `now-query::src::0`) without copy-pasting the SQL. `params`, \
                       `context_id`, `context_parent_id`, `render`, `include_profile`, and \
                       `language` (override) all mirror `execute_query`."
    )]
    async fn execute_source_block(
        &self,
        Parameters(params): Parameters<ExecuteSourceBlockParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let block_id = ensure_block_prefix(&params.block_id)?;
        let (query, stored_language) = self.load_source_block(&block_id).await?;
        let language_str = params.language.or(stored_language).ok_or_else(|| {
            rmcp::ErrorData::invalid_params(
                format!(
                    "Block '{}' has no source_language; pass `language` explicitly",
                    block_id
                ),
                None,
            )
        })?;
        let language = language_str
            .parse::<QueryLanguage>()
            .map_err(|e| rmcp::ErrorData::invalid_params(format!("Invalid language: {e}"), None))?;

        let context = self
            .service()
            .build_context(
                params.context_id.as_deref(),
                params.context_parent_id.as_deref(),
            )
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(format!("Failed to resolve context: {e:#}"), None)
            })?;

        let mut holon_params = HashMap::new();
        for (k, v) in &params.params {
            holon_params.insert(k.clone(), json_to_holon_value(v.clone()));
        }

        let query_result = self
            .service()
            .execute_query(&query, language, holon_params, context)
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("Query failed: {e:#}"),
                    Some(serde_json::json!({"block_id": block_id, "language": language_str})),
                )
            })?;

        let duration_ms = query_result.duration.as_secs_f64() * 1000.0;
        let include_profile = params.include_profile.unwrap_or(false);
        let format = parse_output_format(params.format.as_deref())?;
        self.finalize_query_response(
            &query_result.rows,
            Some(duration_ms),
            include_profile,
            format,
        )
    }

    #[tool(
        description = "Start watching a query for CDC changes. Supports prql, gql, and sql \
                       languages."
    )]
    async fn watch_query(
        &self,
        Parameters(params): Parameters<WatchQueryParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let context = extract_context_from_params(&self.service(), &params.params)
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(format!("Failed to resolve context: {e:#}"), None)
            })?;

        let mut holon_params = HashMap::new();
        for (k, v) in &params.params {
            holon_params.insert(k.clone(), json_to_holon_value(v.clone()));
        }

        let language = params
            .language
            .parse::<QueryLanguage>()
            .map_err(|e| rmcp::ErrorData::invalid_params(format!("Invalid language: {e}"), None))?;

        let mut stream = self
            .service()
            .query_and_watch(&params.query, language, holon_params, context)
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("Watch query failed: {e:#}"),
                    Some(serde_json::json!({"query": params.query, "language": params.language})),
                )
            })?;

        // Collect initial data from the first batch (Change::Created items)
        let mut initial_rows: Vec<holon_api::StorageEntity> = Vec::new();
        if let Some(first_batch) = stream.next().await {
            for row_change in first_batch.inner.items {
                if let holon_api::Change::Created { data, .. } = row_change.change {
                    initial_rows.push(data);
                }
            }
        }

        let json_initial_data: Vec<HashMap<String, serde_json::Value>> = initial_rows
            .iter()
            .map(row_to_json)
            .collect::<Result<_, _>>()
            .map_err(row_json_error)?;

        // Generate watch ID
        let watch_id = Uuid::new_v4().to_string();

        // Create pending changes buffer
        let pending_changes = Arc::new(Mutex::new(Vec::<PendingChange>::new()));
        let pending_changes_clone = pending_changes.clone();

        // Spawn background task to collect changes
        let task_handle = tokio::spawn(async move {
            let mut stream = stream;
            while let Some(batch) = stream.next().await {
                buffer_batch(
                    &mut *pending_changes_clone.lock().await,
                    batch.metadata.degraded,
                    batch
                        .inner
                        .items
                        .iter()
                        .map(|row_change| &row_change.change),
                );
            }
        });

        // Store watch state
        let mut watches = self.watches.lock().await;
        watches.insert(
            watch_id.clone(),
            crate::server::WatchState {
                pending_changes,
                task_handle,
            },
        );

        let handle = WatchHandle {
            watch_id: watch_id.clone(),
            initial_data: json_initial_data,
        };

        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string(&handle).map_err(|e| {
                rmcp::ErrorData::internal_error(
                    "serialization_failed",
                    Some(serde_json::json!({"error": e.to_string()})),
                )
            })?,
        )]))
    }

    #[tool(description = "Poll for accumulated CDC changes")]
    async fn poll_changes(
        &self,
        Parameters(params): Parameters<PollChangesParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let mut watches = self.watches.lock().await;

        let watch_state = watches.get_mut(&params.watch_id).ok_or_else(|| {
            rmcp::ErrorData::invalid_params(
                "watch_not_found",
                Some(serde_json::json!({"watch_id": params.watch_id})),
            )
        })?;

        let result = take_poll(&mut *watch_state.pending_changes.lock().await);

        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string(&result).map_err(|e| {
                rmcp::ErrorData::internal_error(
                    "serialization_failed",
                    Some(serde_json::json!({"error": e.to_string()})),
                )
            })?,
        )]))
    }

    #[tool(description = "Stop watching a query")]
    async fn stop_watch(
        &self,
        Parameters(params): Parameters<StopWatchParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let mut watches = self.watches.lock().await;

        let state = watches.remove(&params.watch_id).ok_or_else(|| {
            rmcp::ErrorData::invalid_params(
                "watch_not_found",
                Some(serde_json::json!({"watch_id": params.watch_id})),
            )
        })?;
        state.task_handle.abort();

        Ok(CallToolResult::success(vec![Content::text(format!(
            "Watch '{}' stopped successfully",
            params.watch_id
        ))]))
    }

    #[tool(
        description = "Execute an operation on an entity. Use list_operations first to discover \
                       available operations and their required parameters. Entity `ask`, \
                       operation `answer` answers a question from `asks_list` (params \
                       `transition`, `subject`, `seen_hash`, plus `value` when the ask has an \
                       `input`); it returns `{\"answer_id\"}` once ACCEPTED, and \
                       `answer_settled` reports how it ended. An irreversible ask is refused \
                       with error code `needs_approval`: a person must answer it in the UI"
    )]
    async fn execute_operation(
        &self,
        Parameters(params): Parameters<ExecuteOperationParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let storage_entity = json_map_to_storage_entity(params.params)?;
        if params.entity_name == holon_frontend::answer::ASK_ENTITY {
            if params.operation != holon_frontend::answer::ANSWER_OP {
                return Err(rmcp::ErrorData::invalid_params(
                    format!(
                        "entity `ask` has the one operation `answer`, not `{}`",
                        params.operation
                    ),
                    None,
                ));
            }
            return Ok(CallToolResult::success(vec![Content::text(answer_ask(
                &self.answering(),
                storage_entity,
            )?)]));
        }

        let response = self
            .service()
            .execute_operation(
                &parse_entity_param(&params.entity_name)?,
                &params.operation,
                storage_entity,
            )
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    // `{:#}` renders the FULL anyhow chain (every `.context`
                    // layer down to the typed source, e.g. `ParentNotFound`),
                    // not just the outermost message.
                    format!("{e:#}"),
                    None,
                )
            })?;

        let content = match response.response {
            Some(value) => Content::text(value.to_json_string().map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("Operation response is not JSON: {e}"),
                    None,
                )
            })?),
            None => Content::text(format!(
                "Operation '{}' on entity '{}' executed successfully",
                params.operation, params.entity_name
            )),
        };

        Ok(CallToolResult::success(vec![content]))
    }

    #[tool(
        description = "List the open questions (asks) a person or an agent can answer. Each row \
                       has `transition`, `subject`, `seen_hash`, `input` (the value's type, \
                       absent when the ask takes no value), `irreversible`, `has_preview`, and \
                       `answer`: the exact `execute_operation` call that answers it (add `value` \
                       when `input` is set). Errors with `NotImplemented` while the app has no \
                       user-transition port wired"
    )]
    async fn asks_list(&self) -> Result<CallToolResult, rmcp::ErrorData> {
        Ok(CallToolResult::success(vec![Content::text(
            asks_list_text(&self.answering())?,
        )]))
    }

    #[tool(
        description = "Wait up to `timeout_ms` for an accepted answer (`answer_id` from \
                       `execute_operation(ask, answer, ...)`) to settle. Returns \
                       `{\"state\":\"pending\"}` while it has not settled, else \
                       `{\"state\":\"settled\",\"outcome\":\"done\"|\"failed\"|\"expired\"|\"refused\",\"text\"}`. \
                       `expired` means the question no longer applies"
    )]
    async fn answer_settled(
        &self,
        Parameters(params): Parameters<AnswerSettledParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        Ok(CallToolResult::success(vec![Content::text(
            answer_settled_text(&self.answering(), params).await,
        )]))
    }

    /// The installed user-transition port, else the unwired one (every call
    /// refused with `NotImplemented`).
    fn answering(&self) -> holon_frontend::answer::Answering {
        self.debug
            .answering
            .get()
            .cloned()
            .unwrap_or_else(holon_frontend::answer::Answering::unwired)
    }

    #[tool(
        description = "List available operations for an entity. Returns operation names, required \
                       parameters, and descriptions. Common entities: blocks, documents"
    )]
    async fn list_operations(
        &self,
        Parameters(params): Parameters<ListOperationsParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let entity = parse_entity_param(&params.entity_name)?;
        let ops = self.service().available_operations(entity.as_str()).await;

        // Convert OperationDescriptor to JSON
        let json_ops: Vec<serde_json::Value> = ops
            .iter()
            .map(|op| {
                serde_json::json!({
                    "entity_name": op.entity_name,
                    "entity_short_name": op.entity_short_name,
                    "id_column": op.id_column,
                    "name": op.name,
                    "display_name": op.display_name,
                    "description": op.description,
                    "required_params": op.required_params.iter().map(|p| serde_json::json!({
                        "name": p.name,
                        "type_hint": format!("{:?}", p.type_hint),
                        "description": p.description,
                    })).collect::<Vec<_>>(),
                    "affected_fields": op.affected_fields,
                })
            })
            .collect();

        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string(&json_ops).map_err(|e| {
                rmcp::ErrorData::internal_error(
                    "serialization_failed",
                    Some(serde_json::json!({"error": e.to_string()})),
                )
            })?,
        )]))
    }

    #[tool(description = "Undo the last operation")]
    async fn undo(&self) -> Result<CallToolResult, rmcp::ErrorData> {
        let result = self.service().undo().await;

        match result {
            Ok(outcome) => {
                let (success, message) = match outcome {
                    holon_api::UndoOutcome::Applied => {
                        (true, "Operation undone successfully".to_string())
                    }
                    holon_api::UndoOutcome::Empty => (false, "Nothing to undo".to_string()),
                    holon_api::UndoOutcome::StaleDropped { reason } => {
                        (false, holon_api::undo_step_dropped_detail("undo", &reason))
                    }
                    holon_api::UndoOutcome::NoChange => (
                        false,
                        "Undo made no change (the entry's inverse was a no-op)".to_string(),
                    ),
                };
                let undo_result = UndoRedoResult { success, message };
                Ok(CallToolResult::success(vec![Content::text(
                    serde_json::to_string(&undo_result).map_err(|e| {
                        rmcp::ErrorData::internal_error(
                            "serialization_failed",
                            Some(serde_json::json!({"error": e.to_string()})),
                        )
                    })?,
                )]))
            }
            Err(e) => Err(rmcp::ErrorData::internal_error(
                format!("Undo failed: {}", e),
                None,
            )),
        }
    }

    #[tool(description = "Redo the last undone operation")]
    async fn redo(&self) -> Result<CallToolResult, rmcp::ErrorData> {
        let result = self.service().redo().await;

        match result {
            Ok(outcome) => {
                let (success, message) = match outcome {
                    holon_api::UndoOutcome::Applied => {
                        (true, "Operation redone successfully".to_string())
                    }
                    holon_api::UndoOutcome::Empty => (false, "Nothing to redo".to_string()),
                    holon_api::UndoOutcome::StaleDropped { reason } => {
                        (false, holon_api::undo_step_dropped_detail("redo", &reason))
                    }
                    holon_api::UndoOutcome::NoChange => (
                        false,
                        "Redo made no change (the entry's forward op was a no-op)".to_string(),
                    ),
                };
                let redo_result = UndoRedoResult { success, message };
                Ok(CallToolResult::success(vec![Content::text(
                    serde_json::to_string(&redo_result).map_err(|e| {
                        rmcp::ErrorData::internal_error(
                            "serialization_failed",
                            Some(serde_json::json!({"error": e.to_string()})),
                        )
                    })?,
                )]))
            }
            Err(e) => Err(rmcp::ErrorData::internal_error(
                format!("Redo failed: {}", e),
                None,
            )),
        }
    }

    #[tool(description = "Check if undo is available")]
    async fn can_undo(&self) -> Result<CallToolResult, rmcp::ErrorData> {
        let available = self.service().can_undo().await;
        let result = CanUndoRedoResult { available };

        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string(&result).map_err(|e| {
                rmcp::ErrorData::internal_error(
                    "serialization_failed",
                    Some(serde_json::json!({"error": e.to_string()})),
                )
            })?,
        )]))
    }

    #[tool(description = "Check if redo is available")]
    async fn can_redo(&self) -> Result<CallToolResult, rmcp::ErrorData> {
        let available = self.service().can_redo().await;
        let result = CanUndoRedoResult { available };

        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string(&result).map_err(|e| {
                rmcp::ErrorData::internal_error(
                    "serialization_failed",
                    Some(serde_json::json!({"error": e.to_string()})),
                )
            })?,
        )]))
    }

    #[tool(
        description = "Rank active tasks using WSJF (Weighted Shortest Job First). Returns tasks \
                       ordered by value-per-minute: highest priority and shortest duration tasks \
                       rank first. Uses a Petri Net model where the tasks that a task names in \
                       `:REQUIRES:` block it until they are done. Each open task that is not \
                       ranked is in `refused`, with the `error` of the formula that failed for \
                       it, or in `waiting`, with the targets that keep it there and the reason \
                       for each: `open_task`, or a problem that no work on a task solves: \
                       `target_missing`, `target_without_state` or `circle` (`circle` names the \
                       tasks that wait for each other)."
    )]
    async fn rank_tasks(&self) -> Result<CallToolResult, rmcp::ErrorData> {
        let rank_result = self.service().rank_tasks().await.map_err(|e| {
            // `{e:#}` — the anyhow chain, not just the outermost context: the
            // bare `.to_string()` reduced every ranker failure to
            // "Failed to rank tasks" and hid the cause.
            rmcp::ErrorData::internal_error(
                "rank_tasks_failed",
                Some(serde_json::json!({"error": format!("{e:#}")})),
            )
        })?;

        let tasks: Vec<RankedTaskJson> = rank_result
            .ranked
            .into_iter()
            .enumerate()
            .map(|(i, rt)| RankedTaskJson {
                rank: i + 1,
                block_id: rt.block_id,
                label: rt.label,
                delta_obj: rt.delta_obj,
                delta_per_minute: rt.delta_per_minute,
                duration_minutes: rt.duration_minutes,
            })
            .collect();

        let waiting = rank_result
            .waiting
            .into_iter()
            .map(|task| WaitingTaskJson {
                block_id: task.block_id,
                label: task.label,
                open_targets: task
                    .open_targets
                    .into_iter()
                    .map(|target| OpenTargetJson {
                        reason: target.reason.as_str().to_string(),
                        circle: target.reason.circle_members().to_vec(),
                        block_id: target.block_id,
                    })
                    .collect(),
            })
            .collect();

        let refused = rank_result
            .refused
            .into_iter()
            .map(|task| RefusedTaskJson {
                block_id: task.block_id,
                label: task.label,
                error: task.error,
            })
            .collect();

        let result = RankTasksResult {
            tasks,
            waiting,
            refused,
            mental_slots: MentalSlotsJson {
                occupied: rank_result.mental_slots.occupied,
                capacity: rank_result.mental_slots.capacity,
            },
        };

        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string(&result).map_err(|e| {
                rmcp::ErrorData::internal_error(
                    "serialization_failed",
                    Some(serde_json::json!({"error": e.to_string()})),
                )
            })?,
        )]))
    }

    #[tool(
        description = "Execute raw SQL directly against Turso, bypassing all query compilation \
                       (PRQL/GQL) and SQL transforms. Use this for Turso-specific queries, \
                       pragmas, or when you need to avoid the holon query pipeline. Results \
                       default to TOON, a dense tabular encoding (column names emitted once in a \
                       header, not per row); set format='json' for plain JSON rows."
    )]
    async fn execute_raw_sql(
        &self,
        Parameters(params): Parameters<ExecuteRawSqlParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let mut holon_params = HashMap::new();
        for (k, v) in &params.params {
            holon_params.insert(k.clone(), json_to_holon_value(v.clone()));
        }

        let query_result = self
            .service()
            .execute_raw_sql(&params.sql, holon_params)
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("Raw SQL execution failed: {e:#}"),
                    Some(serde_json::json!({"sql": params.sql})),
                )
            })?;

        let duration_ms = query_result.duration.as_secs_f64() * 1000.0;
        let format = parse_output_format(params.format.as_deref())?;
        self.finalize_query_response(&query_result.rows, Some(duration_ms), false, format)
    }

    #[tool(
        description = "Query the C2b op/effect history relation (block_history, ADR 0024 P8): \
                       every op the engine ran, in order, with provenance (origin, firing \
                       transition, driving agent session/tool-call). Filter fields mirror \
                       HistoryQuery (block_id, session_id, origin, field, new_value, day, \
                       op_group, since_millis, until_millis); set count=true for the match count \
                       instead of rows. Unknown filter keys are a loud error. Raw SQL over \
                       block_history via execute_raw_sql / execute_query is equally sanctioned."
    )]
    async fn query_history(
        &self,
        Parameters(params): Parameters<QueryHistoryParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let args: holon_api::HistoryQueryArgs = params.into();
        let filter = args.into_query();
        let service = self.service();
        let payload = if args.count {
            let n = service.count_history(&filter).await.map_err(|e| {
                rmcp::ErrorData::internal_error(format!("count_history failed: {e}"), None)
            })?;
            serde_json::json!({ "count": n })
        } else {
            let events = service.query_history(&filter).await.map_err(|e| {
                rmcp::ErrorData::internal_error(format!("query_history failed: {e}"), None)
            })?;
            serde_json::json!({ "events": events, "row_count": events.len() })
        };
        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string(&payload).map_err(|e| {
                rmcp::ErrorData::internal_error(
                    "serialization_failed",
                    Some(serde_json::json!({ "error": e.to_string() })),
                )
            })?,
        )]))
    }

    // --- Debug / inspection tools ---

    #[tool(
        description = "Compile a PRQL/GQL/SQL query to final SQL without executing. Shows what \
                       the query engine actually runs."
    )]
    async fn compile_query(
        &self,
        Parameters(params): Parameters<CompileQueryParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let language = params
            .language
            .parse::<QueryLanguage>()
            .map_err(|e| rmcp::ErrorData::invalid_params(format!("Invalid language: {e}"), None))?;

        let compiled_sql = self
            .service()
            .compile_query(&params.query, language)
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("Query compilation failed: {e:#}"),
                    Some(serde_json::json!({"query": params.query, "language": params.language})),
                )
            })?;

        let result = CompileQueryResult {
            compiled_sql,
            render_spec: None,
        };

        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string(&result).map_err(|e| {
                rmcp::ErrorData::internal_error(
                    "serialization_failed",
                    Some(serde_json::json!({"error": e.to_string()})),
                )
            })?,
        )]))
    }

    #[tool(
        description = "List all tables, views and materialized views in the database. Returns \
                       name, type, and SQL definition (for views/matviews)."
    )]
    async fn list_tables(&self) -> Result<CallToolResult, rmcp::ErrorData> {
        let listing = self.service().list_tables().await.map_err(|e| {
            rmcp::ErrorData::internal_error(format!("Failed to list tables: {}", e), None)
        })?;

        let to_json =
            |entries: &[holon::api::holon_service::TableEntry]| -> Vec<serde_json::Value> {
                entries
                    .iter()
                    .map(|e| {
                        serde_json::json!({
                            "name": e.name,
                            "definition": e.definition,
                        })
                    })
                    .collect()
            };

        let tables = to_json(&listing.tables);
        let views = to_json(&listing.views);
        let matviews = to_json(&listing.materialized_views);

        let result = serde_json::json!({
            "tables": tables,
            "views": views,
            "materialized_views": matviews,
            "summary": {
                "table_count": tables.len(),
                "view_count": views.len(),
                "matview_count": matviews.len(),
            }
        });

        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string_pretty(&result).map_err(|e| {
                rmcp::ErrorData::internal_error(
                    "serialization_failed",
                    Some(serde_json::json!({"error": e.to_string()})),
                )
            })?,
        )]))
    }

    #[tool(
        description = "List available slash commands (operations) for a block. Returns operation \
                       names, display names, and entity names. Use execute_command to run one."
    )]
    async fn list_commands(
        &self,
        Parameters(params): Parameters<ListCommandsParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let block_uri = EntityUri::parse(&params.block_id).map_err(|e| {
            rmcp::ErrorData::invalid_params(
                format!("Invalid block_id '{}': {}", params.block_id, e),
                None,
            )
        })?;

        let filter = params.filter.as_deref().unwrap_or("");

        let block_result = self
            .service()
            .execute_raw_sql(
                &format!("SELECT * FROM {BLOCK_READ_TABLE} WHERE id = $1"),
                HashMap::from([("1".to_string(), Value::String(block_uri.to_string()))]),
            )
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("Failed to look up block '{}': {}", params.block_id, e),
                    None,
                )
            })?;

        let mut context_params: HashMap<String, Value> = HashMap::new();
        if let Some(row) = block_result.rows.first() {
            for (k, v) in row {
                context_params.insert(k.to_string(), v.clone());
            }
        }

        let profile = block_result.rows.first().map(|row| {
            let row_string_keyed: HashMap<String, Value> = row
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect();
            self.engine().profile_resolver().resolve(&row_string_keyed)
        });

        let entity_name = profile
            .as_ref()
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "blocks".to_string());

        let ops = self.service().available_operations(&entity_name).await;
        let wirings: Vec<holon_api::render_types::OperationWiring> = ops
            .into_iter()
            .map(|d| holon_api::render_types::OperationWiring {
                modified_param: String::new(),
                descriptor: d,
            })
            .collect();

        let commands = holon_frontend::command_provider::CommandProvider::build_command_items(
            &wirings,
            &context_params,
            filter,
        );

        let result: Vec<serde_json::Value> = commands
            .iter()
            .map(|item| {
                serde_json::json!({
                    "name": item.id,
                    "display_name": item.label,
                    "entity_name": entity_name,
                })
            })
            .collect();

        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string(&result).map_err(|e| {
                rmcp::ErrorData::internal_error(
                    "serialization_failed",
                    Some(serde_json::json!({"error": e.to_string()})),
                )
            })?,
        )]))
    }

    #[tool(
        description = "Execute a slash command (operation) on a block by name. Use list_commands \
                       first to discover available commands."
    )]
    async fn execute_command(
        &self,
        Parameters(params): Parameters<ExecuteCommandParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let mut storage_entity = json_map_to_storage_entity(params.params)?;
        storage_entity
            .entry("id".into())
            .or_insert_with(|| holon_api::Value::String(params.block_id.clone()));

        let response = self
            .service()
            .execute_operation(
                &parse_entity_param(&params.entity_name)?,
                &params.command_name,
                storage_entity,
            )
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!(
                        "Command '{}' on '{}' for block '{}' failed: {}",
                        params.command_name, params.entity_name, params.block_id, e
                    ),
                    None,
                )
            })?;

        let content = match response.response {
            Some(value) => Content::text(value.to_json_string().map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("Operation response is not JSON: {e}"),
                    None,
                )
            })?),
            None => Content::text(format!(
                "Command '{}' executed successfully on block '{}'",
                params.command_name, params.block_id
            )),
        };

        Ok(CallToolResult::success(vec![content]))
    }

    #[tool(
        description = "Return ranked Now-snapshot tasks visible to the calling agent. Executes \
                       the VAULT's `now-for-agent::src::0` source block (the tool's own block — \
                       the page's `now-query::src::0` binds no params) and owns no eligibility \
                       SQL of its own. Fails loud when that block is absent, has no `source_language`, or \
                       does not reference every param this tool binds: `$agent_id` (tasks \
                       unclaimed or assigned to this agent, and the claimed-first ordering), \
                       `$state_todo` / `$state_doing` (the open-state set, so an agent \
                       re-discovers in-flight work) and `$limit` (row cap, clamped 1..100). The \
                       block owns the gate, the tag filter, the `:REQUIRES:` eligibility rule, the \
                       ordering and the projection. agent_id falls back to env HOLON_AGENT_ID. \
                       Minimal valid block SQL — copy verbatim; `count(br.required_id)` counts \
                       EVERY requirement row, so a target with no `block` row leaves the done \
                       count short and that task is withheld:"
    )]
    async fn now_for_agent(
        &self,
        Parameters(params): Parameters<NowForAgentParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let agent_id = resolve_agent_id(params.agent_id)?;
        let limit = params.limit.unwrap_or(10).clamp(1, 100);
        let (query, language) = self.now_query().await?;

        let mut q_params = HashMap::new();
        q_params.insert("agent_id".to_string(), Value::String(agent_id.clone()));
        q_params.insert("state_todo".to_string(), Value::String("TODO".to_string()));
        q_params.insert(
            "state_doing".to_string(),
            Value::String("DOING".to_string()),
        );
        q_params.insert("limit".to_string(), Value::Integer(limit as i64));

        let context = self
            .service()
            .build_context(None, None)
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(format!("Failed to resolve context: {e:#}"), None)
            })?;
        let query_result = self
            .service()
            .execute_query(&query, language, q_params, context)
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("now_for_agent query failed: {e:#}"),
                    Some(serde_json::json!({
                        "agent_id": agent_id,
                        "block_id": NOW_QUERY_SOURCE_BLOCK,
                    })),
                )
            })?;

        let duration_ms = query_result.duration.as_secs_f64() * 1000.0;
        self.finalize_query_response(
            &query_result.rows,
            Some(duration_ms),
            false,
            OutputFormat::Json,
        )
    }

    #[tool(
        description = "Best-effort claim of a task for the calling agent. Reads current \
                       `assigned-to`; refuses if already held by another agent. Otherwise sets \
                       `assigned-to`, `claimed-at`, `claimed-from` (worktree path), and flips \
                       `task_state` to DOING. Sleeps 1s and re-reads to detect lost races inside \
                       the file-watcher debounce window (~500ms). Returns `{claimed: bool, \
                       assigned_to, was: <prior>}`."
    )]
    async fn claim_task(
        &self,
        Parameters(params): Parameters<ClaimTaskParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let agent_id = resolve_agent_id(params.agent_id)?;
        let task_id = ensure_block_prefix(&params.task_id)?;

        let current = read_assigned_to(&self.engine(), &task_id).await?;
        if let Some(other) = &current {
            if other != &agent_id {
                return Ok(CallToolResult::success(vec![Content::text(
                    serde_json::json!({
                        "claimed": false,
                        "task_id": task_id,
                        "agent_id": agent_id,
                        "was": other,
                        "reason": "already-claimed-by-other",
                    })
                    .to_string(),
                )]));
            }
        }

        let now_iso = chrono::DateTime::from_timestamp_millis(holon_api::clock::now_millis())
            .expect("now within range")
            .to_rfc3339();
        let worktree = std::env::current_dir()
            .ok() // ALLOW(ok): best-effort metadata; missing CWD shouldn't block claim
            .map(|p| p.display().to_string());

        set_field(
            &self.service(),
            &task_id,
            "assigned-to",
            Value::String(agent_id.clone()),
        )
        .await?;
        set_field(
            &self.service(),
            &task_id,
            "claimed-at",
            Value::String(now_iso.clone()),
        )
        .await?;
        if let Some(wt) = &worktree {
            set_field(
                &self.service(),
                &task_id,
                "claimed-from",
                Value::String(wt.clone()),
            )
            .await?;
        }
        set_field(
            &self.service(),
            &task_id,
            "task_state",
            Value::String("DOING".to_string()),
        )
        .await?;

        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let final_assignee = read_assigned_to(&self.engine(), &task_id).await?;
        let claimed = final_assignee.as_deref() == Some(&agent_id);

        Ok(CallToolResult::success(vec![Content::text(
            serde_json::json!({
                "claimed": claimed,
                "task_id": task_id,
                "agent_id": agent_id,
                "assigned_to": final_assignee,
                "claimed_at": now_iso,
                "claimed_from": worktree,
                "reason": if claimed { "ok" } else { "lost-race" },
            })
            .to_string(),
        )]))
    }

    #[tool(
        description = "Append a new TODO block as a child of an existing block. Mints a UUID for \
                       the new id (or uses `id` if supplied), defaults task_state to TODO and \
                       gate to G1 so the new task is visible to `now_for_agent` immediately. \
                       Extra `properties` are merged into the JSON properties bucket. Detects id \
                       collision via `block.create`'s response (Some(existing_id) means INSERT OR \
                       IGNORE no-op). `tags` and `requires` are written as edge fields in the \
                       same create; `requires` accepts bare ids and returns them `block:`-scheme \
                       normalized, and every target must already exist — an unresolvable one \
                       fails the call and creates nothing. Returns the new task's id."
    )]
    async fn add_subtask(
        &self,
        Parameters(params): Parameters<AddSubtaskParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let parent_id = ensure_block_prefix(&params.parent_id)?;

        let new_id_bare = params
            .id
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let new_id = ensure_block_prefix(&new_id_bare)?;

        let title = params.title.trim();
        if title.is_empty() {
            return Err(rmcp::ErrorData::invalid_params(
                "title must be non-empty",
                None,
            ));
        }
        let content = match params
            .body
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(body) => format!("{title}\n{body}"),
            None => title.to_string(),
        };

        let task_state = params
            .task_state
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "TODO".to_string());
        let gate = params
            .gate
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "G1".to_string());

        let mut storage: StorageEntity = HashMap::new();
        storage.insert("id".into(), Value::String(new_id.clone()));
        storage.insert("parent_id".into(), Value::String(parent_id.clone()));
        storage.insert("content".into(), Value::String(content.clone()));
        storage.insert("content_type".into(), Value::String("text".to_string()));
        storage.insert("task_state".into(), Value::String(task_state.clone()));
        storage.insert("gate".into(), Value::String(gate.clone()));
        // ID property mirrors the bare id so org-rendered :PROPERTIES: blocks
        // stay round-trip stable.
        storage.insert("ID".into(), Value::String(new_id_bare.clone()));

        // Edge fields travel on the create params as a `Value::Array` of
        // strings keyed by the column name — the carrier
        // `EdgeField::param_value` builds and both write legs already read
        // (`LoroBlockOperations::create`'s edge extraction,
        // `SqlOperationProvider::partition_params`' edge partition).
        // Absent/empty means "say nothing about this edge": emitting an empty
        // Array would make the provider issue a junction-clearing DELETE for a
        // row that cannot have edges yet.
        // Both junctions are keyed `PRIMARY KEY (block_id, <target>)` and the
        // provider emits one plain INSERT per element, so a repeated entry
        // collides with the row it just wrote — on the Loro leg that surfaces
        // as an outbound reconcile that can never succeed, wedging the
        // projection instead of failing the call. A caller naming a target
        // twice means it once, so collapse repeats here. Tags are additionally
        // sorted because storage holds them as a set.
        let mut tags: Vec<String> = params.tags.unwrap_or_default();
        tags.sort();
        tags.dedup();

        let mut seen = std::collections::HashSet::new();
        let requires: Vec<String> = params
            .requires
            .unwrap_or_default()
            .iter()
            .map(|r| parse_requires_target(r))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|target| seen.insert(target.clone()))
            .collect();

        // Refuse the WHOLE create when a target does not resolve, before
        // anything is written — a half-born task whose dependency silently
        // vanished at the matview join is worse than no task.
        let missing = unresolvable_requires(&self.engine(), &requires).await?;
        if !missing.is_empty() {
            return Err(rmcp::ErrorData::invalid_params(
                format!(
                    "`requires` names {} block(s) that do not exist: {}. Nothing was created — \
                     create them first, or drop them from the call.",
                    missing.len(),
                    missing.join(", ")
                ),
                None,
            ));
        }

        if !tags.is_empty() {
            storage.insert(
                "tags".into(),
                Value::Array(tags.iter().cloned().map(Value::String).collect()),
            );
        }
        if !requires.is_empty() {
            storage.insert(
                "requires".into(),
                Value::Array(requires.iter().cloned().map(Value::String).collect()),
            );
        }

        for (k, v) in params.properties.into_iter() {
            reject_operation_control_key(&k)?;
            storage.insert(std::sync::Arc::from(k.as_str()), json_to_holon_value(v));
        }

        // block.create returns response = None on successful INSERT,
        // Some(existing_id) when INSERT OR IGNORE no-op'd on a primary-key
        // collision.
        let response = self
            .service()
            .execute_operation(&EntityName::new("block"), "create", storage)
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(format!("block.create failed: {e}"), None)
            })?;
        if let Some(existing) = response.response {
            return Err(rmcp::ErrorData::invalid_params(
                format!(
                    "id collision: a block with id {new_id:?} already exists ({existing:?}) — \
                     pass a different `id` or omit it to mint a UUID"
                ),
                None,
            ));
        }

        // Echo the edge fields as WRITTEN, so the caller sees the normalization
        // its bare `requires` ids went through without a second read.
        Ok(CallToolResult::success(vec![Content::text(
            serde_json::json!({
                "task_id": new_id,
                "id_bare": new_id_bare,
                "parent_id": parent_id,
                "task_state": task_state,
                "gate": gate,
                "tags": tags,
                "requires": requires,
            })
            .to_string(),
        )]))
    }

    #[tool(description = "Mark a claimed task DONE and append a devlog file at \
                          <cwd>/devlog/YYYY-MM-DD-HHMMSS-<agent-id>-<slug>.md with the supplied \
                          summary (and optional commit_sha). Sets `task_state=DONE` and \
                          `completed-at` (UTC RFC3339) via the standard operation pipeline. \
                          Errors if `<cwd>/devlog/` does not exist (run holon-mcp from a repo \
                          checkout that has it). Returns the devlog path.")]
    async fn complete_task(
        &self,
        Parameters(params): Parameters<CompleteTaskParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let agent_id = resolve_agent_id(params.agent_id)?;
        let task_id = ensure_block_prefix(&params.task_id)?;

        let cwd = std::env::current_dir().map_err(|e| {
            rmcp::ErrorData::internal_error(format!("current_dir failed: {e}"), None)
        })?;
        let devlog_dir = cwd.join("devlog");
        if !devlog_dir.is_dir() {
            return Err(rmcp::ErrorData::invalid_params(
                format!(
                    "devlog dir not found at {} — run holon-mcp from a repo checkout that \
                     contains devlog/",
                    devlog_dir.display()
                ),
                None,
            ));
        }

        let completed_iso = chrono::DateTime::from_timestamp_millis(holon_api::clock::now_millis())
            .expect("now within range")
            .to_rfc3339();
        set_field(
            &self.service(),
            &task_id,
            "task_state",
            Value::String("DONE".to_string()),
        )
        .await?;
        set_field(
            &self.service(),
            &task_id,
            "completed-at",
            Value::String(completed_iso.clone()),
        )
        .await?;

        let datestamp = chrono::DateTime::from_timestamp_millis(holon_api::clock::now_millis())
            .expect("now within range")
            .format("%Y-%m-%d-%H%M%S")
            .to_string();
        let slug = slugify_for_devlog(&params.task_id);
        let filename = if slug.is_empty() {
            format!("{datestamp}-{agent_id}.md")
        } else {
            format!("{datestamp}-{agent_id}-{slug}.md")
        };
        let path = devlog_dir.join(&filename);

        let mut body = format!(
            "# {}\n\n- **Agent:** `{}`\n- **Task:** `{}`\n- **Completed:** {}\n",
            params.task_id, agent_id, task_id, completed_iso
        );
        if let Some(sha) = &params.commit_sha {
            body.push_str(&format!("- **Commit:** `{sha}`\n"));
        }
        body.push_str(&format!("\n## Summary\n\n{}\n", params.summary.trim()));

        std::fs::write(&path, &body).map_err(|e| {
            rmcp::ErrorData::internal_error(
                format!("write devlog {} failed: {e}", path.display()),
                None,
            )
        })?;

        Ok(CallToolResult::success(vec![Content::text(
            serde_json::json!({
                "task_id": task_id,
                "agent_id": agent_id,
                "task_state": "DONE",
                "completed_at": completed_iso,
                "devlog": path.display().to_string(),
            })
            .to_string(),
        )]))
    }
}

/// Debug-only per-case reset tool, isolated in its own `#[tool_router]` impl
/// so the whole router (method + macro-generated registration) compiles out
/// together in release — rmcp's `#[tool_router]` does not honour a per-method
/// `#[cfg]`, so a gated tool inside a shared router leaves a dangling
/// `reset_vault_tool_attr` reference and breaks the release build.
#[cfg(debug_assertions)]
#[tool_router(router = tool_router_reset, vis = "pub(crate)")]
impl HolonMcpServer {
    /// Per-case, in-process reset (Phase 1 Option A). Builds a FRESH seeded
    /// engine+session on fresh temp paths, swaps the live MCP backend cell so
    /// every subsequent tool call reads the new engine, then rebinds the live
    /// window onto it — keeping ONE window and ONE MCP server. Returns the new
    /// `block_raw` id-set (a fail-loud self-check that the reset actually
    /// re-seeded).
    ///
    /// GATED: compiled only in debug builds AND requires
    /// `HOLON_MCP_ALLOW_RESET` to be set, so a shipped release can never
    /// swap a user's vault over MCP.
    #[tool(
        description = "TEST-ONLY per-case reset: boot a fresh seeded vault and rebind the running \
                       window onto it in place (no relaunch, no 2nd MCP server). Requires \
                       HOLON_MCP_ALLOW_RESET. Returns the new block_raw id-set."
    )]
    async fn reset_vault(
        &self,
        Parameters(params): Parameters<ResetVaultParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        if std::env::var("HOLON_MCP_ALLOW_RESET").is_err() {
            return Err(rmcp::ErrorData::internal_error(
                "reset_vault is disabled — set HOLON_MCP_ALLOW_RESET=1 to enable the in-process \
                 vault reset (test harness only)",
                None,
            ));
        }

        // Retirement-list cap (plan F): refuse rather than leak unboundedly;
        // the caller falls back to the Option B' cold relaunch past this.
        const RESET_CAP: usize = 20;
        if retired_len() >= RESET_CAP {
            return Err(rmcp::ErrorData::internal_error(
                format!(
                    "reset_vault retirement cap reached ({RESET_CAP} retired engines); fall back \
                     to a cold `ios_reset_sut.sh` relaunch"
                ),
                None,
            ));
        }

        let builder = self.debug.reset_builder.get().cloned().ok_or_else(|| {
            rmcp::ErrorData::internal_error(
                "reset_vault requires a frontend reset builder (no window/pump wired)",
                None,
            )
        })?;
        let reset_tx = self.debug.reset_tx.get().ok_or_else(|| {
            rmcp::ErrorData::internal_error(
                "reset_vault requires a frontend reset pump (reset_tx not installed)",
                None,
            )
        })?;

        // 1. Build the fresh SUT on the tokio side (NOT the GPUI main thread).
        let files: Vec<(String, String)> = params
            .files
            .into_iter()
            .map(|f| (f.name, f.content))
            .collect();
        let out = builder(files).await.map_err(|e| {
            rmcp::ErrorData::internal_error(format!("reset_vault build failed: {e}"), None)
        })?;

        // 2. Swap the live MCP backend cell BEFORE rebinding, so any concurrent
        //    read already sees the fresh engine (plan C2).
        {
            let mut cell = self.backend.write().expect("backend cell poisoned");
            cell.engine = Some(out.backend.clone());
            let bs: Arc<dyn holon_frontend::reactive::BuilderServices> = out.engine.clone();
            cell.builder_services = Some(bs);
        }

        // Swap the debug convergence/mirror handles in the SAME breath, so
        // `await_quiescence` / `debug_pbt_snapshot` read the fresh session's
        // Loro sync controller / org idle signal / CDC mirror rather than the
        // retired engine's (a stale read would silently answer wrong — fail
        // that failure mode by swapping alongside the backend cell).
        {
            let mut cell = self
                .debug
                .live_debug
                .write()
                .expect("live_debug cell poisoned");
            *cell = out.live_debug.clone();
        }

        // 3. Rebind the live window (main thread) and await the ack.
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        reset_tx
            .clone()
            .try_send(crate::server::ResetRequest {
                session: out.session.clone(),
                engine: out.engine.clone(),
                ack: ack_tx,
            })
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("reset_vault could not reach the reset pump: {e}"),
                    None,
                )
            })?;
        // Fail loud rather than hang forever if the main-thread pump stalls.
        tokio::time::timeout(std::time::Duration::from_secs(30), ack_rx)
            .await
            .map_err(|_| {
                rmcp::ErrorData::internal_error(
                    "reset_vault timed out (30s) waiting for the main-thread rebind pump",
                    None,
                )
            })?
            .map_err(|_| {
                rmcp::ErrorData::internal_error(
                    "reset_vault pump dropped the ack (window gone?)",
                    None,
                )
            })?
            .map_err(|e| {
                rmcp::ErrorData::internal_error(format!("reset_vault rebind failed: {e}"), None)
            })?;

        // 4. Retire the SUT: keep its Arcs + temp dirs alive-but-inert so no
        //    Drop runs (plan F). Growth is observable via `RETIRED.len()`.
        push_retired(RetiredSut {
            _session: out.session,
            _engine: out.engine,
            _backend: out.backend.clone(),
            _tempdirs: out.retire,
        });

        // 5. Fail-loud self-check: read the fresh engine's block_raw id-set.
        let probe = self
            .service()
            .execute_raw_sql("SELECT id FROM block_raw ORDER BY id", HashMap::new())
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("reset_vault self-check query failed: {e}"),
                    None,
                )
            })?;
        let ids: Vec<String> = probe
            .rows
            .iter()
            .filter_map(|row| row.get("id").map(|v| format!("{v:?}")))
            .collect();

        let result = serde_json::json!({
            "reset": true,
            "block_raw_count": ids.len(),
            "block_raw_ids": ids,
            "retired_engines": retired_len(),
        });
        Ok(CallToolResult::success(vec![Content::text(
            result.to_string(),
        )]))
    }
}

/// Debug-only live-inspection tools, isolated in their own `#[tool_router]`
/// impl so the whole router (methods + macro-generated registration) compiles
/// out together in release — rmcp's `#[tool_router]` does not honour a
/// per-method `#[cfg]`, so a gated tool inside a shared router leaves dangling
/// `*_tool_attr` references and breaks the release build (same pattern as
/// `tool_router_reset` above).
#[cfg(debug_assertions)]
#[tool_router(router = tool_router_debug, vis = "pub(crate)")]
impl HolonMcpServer {
    /// Block-until-quiescent: the MCP-facing twin of the composed PBT's
    /// `converge_projections` combined-fixed-point settle. Waits — capped at
    /// `budget_ms` (default 30000) — until nothing is owed: every CDC change up
    /// to the emitted watermark is routed and applied, the Loro sync-controller
    /// frontier has caught up with the authority oplog, and the org write-back
    /// has written every change handed to it. The result names the reached CDC
    /// seq; budget exhaustion is an error with the owed list. Reads the
    /// swappable `live_debug` handles, so it follows a `reset_vault` onto the
    /// fresh session.
    #[tool(
        description = "TEST-ONLY: block until the live session owes nothing (CDC routed and \
                       applied through the emitted seq, Loro frontier caught up, org write-back \
                       idle), capped at budget_ms (default 30000). Returns the reached CDC seq \
                       as reached_seq; errors with the owed list if the budget is exhausted."
    )]
    async fn await_quiescence(
        &self,
        Parameters(params): Parameters<AwaitQuiescenceParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        use holon_api::QueryEngine as _;

        let budget = std::time::Duration::from_millis(params.budget_ms.unwrap_or(30_000));

        // Snapshot the swappable handles once: a concurrent `reset_vault` swaps
        // the cell, but a single quiescence wait converges the session that was
        // live when it began.
        let (loro_sync, loro_store, org_idle) = {
            let cell = self
                .debug
                .live_debug
                .read()
                .expect("live_debug cell poisoned");
            (
                cell.loro_sync_handle.clone(),
                cell.loro_doc_store.clone(),
                cell.org_idle_signal.clone(),
            )
        };

        // Wired-but-unreachable is a bug, not a skip: a Loro doc-store with no
        // sync controller can never be observed for convergence — fail loud
        // rather than silently dropping the Loro signal.
        if loro_store.is_some() && loro_sync.is_none() {
            return Err(rmcp::ErrorData::internal_error(
                "await_quiescence: a Loro doc-store is wired but its sync-controller handle is \
                 unreachable — cannot observe Loro convergence (half-wired/stale session)",
                None,
            ));
        }

        let engine = self.engine();
        let loro_sync = loro_sync.filter(|_| loro_store.is_some());

        let mut signals: Vec<&str> = vec!["cdc"];
        if loro_sync.is_some() {
            signals.push("loro");
        }
        if org_idle.is_some() {
            signals.push("org");
        }

        let internal = |what: &str, e: anyhow::Error| {
            rmcp::ErrorData::internal_error(format!("await_quiescence: {what}: {e:#}"), None)
        };
        let clock = engine.clock().clone();
        let start = clock.now();
        let deadline = start + budget;
        let mut progress = engine.progress().subscribe();
        let mut writeback = org_idle
            .as_ref()
            .map(|idle| idle.writeback_net().subscribe());

        loop {
            progress.mark_unchanged();
            if let Some(writeback) = &mut writeback {
                writeback.mark_unchanged();
            }
            let org_progressed = org_idle.as_ref().map(|idle| idle.progressed());
            let mut loro_owed = false;
            let target = engine
                .emitted_through()
                .map_err(|e| internal("reading the emitted CDC seq", e))?;
            let mut owed: Vec<String> = engine
                .delivery_owed()
                .await
                .map_err(|e| internal("reading the owed CDC deliveries", e))?
                .iter()
                .map(ToString::to_string)
                .collect();
            if let Some(sync) = &loro_sync {
                let settled = sync
                    .is_settled()
                    .await
                    .map_err(|e| internal("reading the Loro settle predicate", e))?;
                if !settled {
                    loro_owed = true;
                    owed.push(
                        "loro: the sync-controller frontier is behind the authority oplog".into(),
                    );
                }
            }
            if let Some(idle) = &org_idle {
                owed.extend(
                    idle.writeback_unsettled()
                        .into_iter()
                        .map(|b| format!("org: {b}")),
                );
            }

            if owed.is_empty() {
                let lamport_height = self.live_lamport_height().await?;
                let result = serde_json::json!({
                    "converged": true,
                    "reached_seq": target,
                    "waited_ms": clock.since(start).as_millis() as u64,
                    "lamport_height": lamport_height,
                    "signals": signals,
                });
                return Ok(CallToolResult::success(vec![Content::text(
                    result.to_string(),
                )]));
            }
            let woken = async {
                tokio::select! {
                    changed = progress.changed() => {
                        changed.expect("the engine outlives await_quiescence");
                        Ok(())
                    }
                    settled = async {
                        match &loro_sync {
                            Some(sync) if loro_owed => sync.wait_settled().await,
                            _ => std::future::pending().await,
                        }
                    } => settled.map_err(|e| internal("waiting for the Loro settle", e)),
                    () = async {
                        match &mut writeback {
                            Some(writeback) => writeback
                                .changed()
                                .await
                                .expect("the write-back net outlives await_quiescence"),
                            None => std::future::pending().await,
                        }
                    } => Ok(()),
                    () = async {
                        match org_progressed {
                            Some(progressed) => progressed.await,
                            None => std::future::pending().await,
                        }
                    } => Ok(()),
                }
            };
            let remaining = deadline
                .since_origin()
                .saturating_sub(clock.now().since_origin());
            if let Ok(woke) = clock.timeout(remaining, woken).await {
                woke?;
            } else {
                return Err(rmcp::ErrorData::internal_error(
                    format!(
                        "await_quiescence: budget {}ms exhausted at emitted seq {target}; owed: {owed:?}",
                        budget.as_millis(),
                    ),
                    None,
                ));
            }
        }
    }

    /// The render epoch of the frontend's last committed frame: its frame
    /// number and the engine seq its content reflects. A frame that reflects
    /// `await_quiescence`'s `reached_seq` shows every change through it.
    #[tool(
        description = "TEST-ONLY: the render epoch of the last committed frame: `frame` (the \
                       frontend's frame count) and `reflects` (the CDC seq every UI subscription \
                       of that frame applied). Compare `reflects` with await_quiescence's \
                       reached_seq. Errors when the frontend publishes no epoch."
    )]
    async fn render_epoch(&self) -> Result<CallToolResult, rmcp::ErrorData> {
        let geometry = self.debug.geometry.get();
        let report = crate::describe_ui_geometry::render_epoch_report(geometry.as_deref())
            .map_err(|e| rmcp::ErrorData::internal_error(format!("render_epoch: {e}"), None))?;
        Ok(CallToolResult::success(vec![Content::text(
            report.to_string(),
        )]))
    }

    /// Capture the live PBT-facing snapshot: the CDC-driven `LiveData` block
    /// mirror (NOT a matview SQL read) + focus-roots, plus the Loro tree's
    /// error flag, lamport height, and per-parent child lists. The block
    /// source is the swappable `block_query_source` — fail loud (no silent
    /// SQL substitute) if it is unwired. Follows a `reset_vault` onto the
    /// fresh session.
    #[tool(
        description = "TEST-ONLY: snapshot the live CDC-mirrored blocks (LiveData, not matview \
                       SQL), focus-roots, and Loro tree state (had_errors, lamport_height, \
                       per-parent children). Errors if no block_query_source is wired."
    )]
    async fn debug_pbt_snapshot(&self) -> Result<CallToolResult, rmcp::ErrorData> {
        let (block_query_source, loro_sync, reactive_engine) = {
            let cell = self
                .debug
                .live_debug
                .read()
                .expect("live_debug cell poisoned");
            (
                cell.block_query_source.clone(),
                cell.loro_sync_handle.clone(),
                cell.reactive_engine.clone(),
            )
        };
        let block_query_source = block_query_source.ok_or_else(|| {
            rmcp::ErrorData::internal_error(
                "debug_pbt_snapshot requires a wired block_query_source (the live CDC mirror); \
                 there is no silent SQL substitute",
                None,
            )
        })?;
        // The cell is populated (block_query_source resolved), so the reactive
        // engine slot MUST be present too — a missing one is a boot/reset
        // wiring bug, not an honest "not wired". Fail loud rather than emit
        // null.
        let reactive_engine = reactive_engine.ok_or_else(|| {
            rmcp::ErrorData::internal_error(
                "debug_pbt_snapshot: live_debug cell is populated but reactive_engine is unset \
                 (boot/reset failed to wire the engine)",
                None,
            )
        })?;
        let focused_block =
            holon_frontend::reactive::BuilderServices::focused_block(&*reactive_engine)
                .map(|b| b.to_string());

        let snapshot = block_query_source.snapshot().await.map_err(|e| {
            rmcp::ErrorData::internal_error(
                format!("debug_pbt_snapshot: live block snapshot failed: {e}"),
                None,
            )
        })?;

        let live_blocks: Vec<serde_json::Value> = snapshot
            .iter_blocks()
            .map(|b| serde_json::to_value(holon_api::block::BlockWire::from(b)))
            .collect::<Result<_, _>>()
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("debug_pbt_snapshot: BlockWire serialization failed: {e}"),
                    None,
                )
            })?;

        let focus_roots: Vec<serde_json::Value> =
            holon_core::storage::BlockQuery::focus_roots(&snapshot)
                .into_iter()
                .map(|fr| serde_json::json!({"region": fr.region, "root_id": fr.root_id}))
                .collect();

        let loro_had_errors = loro_sync.map(|h| h.error_count() > 0).unwrap_or(false);

        let (lamport_height, loro_tree_children) = match self.live_loro_backend().await? {
            Some(backend) => {
                let height = backend.lamport_height().await.map_err(|e| {
                    rmcp::ErrorData::internal_error(
                        format!("debug_pbt_snapshot: live Loro lamport_height failed: {e}"),
                        None,
                    )
                })?;
                let children = self.live_loro_tree_children(&backend).await?;
                (Some(height), children)
            }
            None => (None, std::collections::BTreeMap::new()),
        };

        let result = serde_json::json!({
            "live_blocks": live_blocks,
            "focus_roots": focus_roots,
            "loro_had_errors": loro_had_errors,
            "lamport_height": lamport_height,
            "loro_tree_children": loro_tree_children,
            "focused_block": focused_block,
        });
        Ok(CallToolResult::success(vec![Content::text(
            result.to_string(),
        )]))
    }

    /// Run the class-1 (self-consistency) invariants against the live app.
    ///
    /// The snapshot is captured HERE, on the server's runtime, and handed to
    /// the suite as owned data: the invariant futures are `!Send`, and a single
    /// snapshot also guarantees every check sees the same instant.
    #[tool(
        description = "TEST-ONLY: run the class-1 self-consistency invariants (marks within \
                       content, no orphan blocks, no parent cycles, …) against the LIVE app \
                       state and return a per-invariant pass/fail/skipped report. Skipped \
                       always carries its reason. Requires a pbt-featured build."
    )]
    async fn run_self_checks(&self) -> Result<CallToolResult, rmcp::ErrorData> {
        let suite = self.debug.self_check_suite.get().cloned().ok_or_else(|| {
            rmcp::ErrorData::internal_error(
                "run_self_checks: no self-check suite is registered. The invariant catalog is \
                 compiled in only by the `pbt` feature — relaunch with \
                 `cargo run -p holon-gpui --features pbt` (`just live-verify` does this). \
                 Reporting no checks would read like a pass, so this is an error.",
                None,
            )
        })?;

        let block_query_source = {
            let cell = self
                .debug
                .live_debug
                .read()
                .expect("live_debug cell poisoned");
            cell.block_query_source.clone()
        };
        let block_query_source = block_query_source.ok_or_else(|| {
            rmcp::ErrorData::internal_error(
                "run_self_checks requires a wired block_query_source (the live CDC mirror); \
                 there is no silent SQL substitute",
                None,
            )
        })?;

        let snapshot = block_query_source.snapshot().await.map_err(|e| {
            rmcp::ErrorData::internal_error(
                format!("run_self_checks: live block snapshot failed: {e}"),
                None,
            )
        })?;
        let live = crate::self_check::LiveSnapshot {
            live_blocks: snapshot.iter_blocks().cloned().collect(),
            focus_roots: holon_core::storage::BlockQuery::focus_roots(&snapshot)
                .into_iter()
                .map(|fr| (fr.region, fr.root_id))
                .collect(),
        };

        // The suite's futures are `!Send`; it drives them on its own
        // current-thread runtime, so it must not run on a worker thread that is
        // already inside one.
        let report = tokio::task::spawn_blocking(move || suite.run(live))
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("run_self_checks: the suite task panicked: {e}"),
                    None,
                )
            })?
            .map_err(|e| {
                rmcp::ErrorData::internal_error(format!("run_self_checks failed: {e}"), None)
            })?;

        let json = serde_json::to_string(&report).map_err(|e| {
            rmcp::ErrorData::internal_error(
                format!("run_self_checks: report serialization failed: {e}"),
                None,
            )
        })?;
        Ok(CallToolResult::success(vec![Content::text(json)]))
    }
}

/// Fail-loud decision for `type_text` (dogfood #5 row 147): given `total`
/// keystrokes of which `handled` were consumed by a focused editor (or a bound
/// action), return the number `dropped`, or `Err(total)` when EVERY keystroke
/// was dropped — no focus consumed any of them, so the input silently vanished
/// and the caller must fail loud instead of reporting a fake `keystrokes_sent`.
/// An empty keystroke set is a vacuous success (`Ok(0)`), never a drop.
/// `doc_uri`'s descendants within a whole-tree block set, in the set's order.
///
/// Mirrors the doc-scoped walk the SQL side does (`BlockReader::get_blocks`):
/// breadth-first from the document's direct children, stopping at any nested
/// page — a sub-document owns its own file. The document block itself is not a
/// descendant and is excluded.
fn document_subtree(doc_uri: &EntityUri, tree: &[Block]) -> Vec<Block> {
    let mut included: HashSet<String> = HashSet::from([doc_uri.to_string()]);
    let mut out = Vec::new();
    // One pass per depth level: `tree` order is the CRDT's, not necessarily
    // parent-before-child.
    loop {
        let grown: Vec<&Block> = tree
            .iter()
            .filter(|b| {
                !b.is_page()
                    && !included.contains(b.id.as_str())
                    && included.contains(b.parent_id.as_str())
            })
            .collect();
        if grown.is_empty() {
            return out;
        }
        for block in grown {
            included.insert(block.id.to_string());
            out.push(block.clone());
        }
    }
}

fn type_text_drop_outcome(total: usize, handled: usize) -> Result<usize, usize> {
    if total > 0 && handled == 0 {
        Err(total)
    } else {
        Ok(total - handled)
    }
}

#[tool_router(router = tool_router_debug_ledgers, vis = "pub(crate)")]
impl HolonMcpServer {
    /// The three process-global ledgers that answer "a row reached the
    /// frontend but never rendered — where did it go?".
    ///
    /// Each records at the site of the loss, which a later snapshot cannot
    /// reconstruct: `generation_drops` = a CDC batch discarded by the
    /// generation guard, `tree_desync` = rows a panel was given that render no
    /// node, `row_lifecycle` = every row that left a row set, with the reason.
    /// All-zero exonerates the frontend row path and points upstream.
    #[tool(
        description = "TEST-ONLY: report the three frontend row-drop ledgers (generation-guard \
                       drops, tree/row_map divergences, row evictions). Use when a query returns \
                       rows but the UI renders none. Pass reset=true to clear after reading. Note \
                       tree_desync only probes in debug builds or under HOLON_PROBE_TREE_DESYNC."
    )]
    async fn debug_row_drop_ledgers(
        &self,
        Parameters(params): Parameters<RowDropLedgersParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        use holon_frontend::reactive::generation_drops;
        use holon_frontend::reactive::row_lifecycle;
        use holon_frontend::reactive::tree_desync;

        let report = serde_json::json!({
            "generation_drops": {
                "count": generation_drops::count(),
                "report": generation_drops::report(),
            },
            "tree_desync": {
                "count": tree_desync::count(),
                "probe_enabled": tree_desync::enabled(),
                "report": tree_desync::report(),
            },
            "row_lifecycle": {
                "count": row_lifecycle::count(),
                "report": row_lifecycle::report(),
            },
        });

        if params.reset {
            generation_drops::reset();
            tree_desync::reset();
            row_lifecycle::reset();
        }

        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string_pretty(&report).map_err(|e| {
                rmcp::ErrorData::internal_error(
                    "serialization_failed",
                    Some(serde_json::json!({"error": e.to_string()})),
                )
            })?,
        )]))
    }
}

#[tool_router(router = tool_router_ui, vis = "pub(crate)")]
impl HolonMcpServer {
    #[tool(
        description = "List all loaded Loro documents with their file paths and UUID→path alias \
                       mappings. Requires Loro to be enabled."
    )]
    async fn list_loro_documents(&self) -> Result<CallToolResult, rmcp::ErrorData> {
        let store = self.current_loro_doc_store().ok_or_else(|| {
            rmcp::ErrorData::internal_error("Loro is not enabled in this session", None)
        })?;

        let store_read = store.read().await;
        let docs = store_read.iter().await;
        let aliases = store_read.get_all_aliases().await;

        let doc_list: Vec<serde_json::Value> = docs
            .iter()
            .map(|(path, doc)| {
                serde_json::json!({
                    "file_path": path.to_string(),
                    "doc_id": doc.doc_id(),
                })
            })
            .collect();

        let alias_list: Vec<serde_json::Value> = aliases
            .iter()
            .map(|(uuid, path)| {
                serde_json::json!({
                    "alias": uuid,
                    "file_path": path.display().to_string(),
                })
            })
            .collect();

        let result = serde_json::json!({
            "documents": doc_list,
            "aliases": alias_list,
        });

        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string_pretty(&result).map_err(|e| {
                rmcp::ErrorData::internal_error(
                    "serialization_failed",
                    Some(serde_json::json!({"error": e.to_string()})),
                )
            })?,
        )]))
    }

    #[tool(
        description = "Get blocks directly from a Loro CRDT document (bypassing SQL). Takes \
                       doc_id which can be a UUID or file path. Returns all blocks as JSON."
    )]
    async fn inspect_loro_blocks(
        &self,
        Parameters(params): Parameters<InspectLoroBlocksParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let blocks = self.get_loro_blocks(&params.doc_id).await?;

        let json_blocks: Vec<serde_json::Value> = blocks
            .iter()
            .map(|b| serde_json::to_value(holon_api::block::BlockWire::from(b)))
            .collect::<Result<_, _>>()
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    "serialization_failed",
                    Some(serde_json::json!({"error": e.to_string()})),
                )
            })?;

        let result = serde_json::json!({
            "doc_id": params.doc_id,
            "block_count": json_blocks.len(),
            "blocks": json_blocks,
        });

        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string_pretty(&result).map_err(|e| {
                rmcp::ErrorData::internal_error(
                    "serialization_failed",
                    Some(serde_json::json!({"error": e.to_string()})),
                )
            })?,
        )]))
    }

    #[tool(
        description = "Compare blocks in Loro CRDT vs blocks in SQL for a document. Shows \
                       mismatches: only-in-loro, only-in-sql, and field differences."
    )]
    async fn diff_loro_sql(
        &self,
        Parameters(params): Parameters<DiffLoroSqlParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let doc_uri = self.resolve_doc_uri(&params.doc_id).await?;

        // Loro stores the whole vault as ONE document, so `get_loro_blocks`
        // returns every block there is. Scope it to the doc with the same walk
        // the SQL side uses below — an unscoped Loro side reports the rest of
        // the vault as only_in_loro.
        let all_loro_blocks = self.get_loro_blocks(&params.doc_id).await?;
        let loro_nodes: HashMap<String, DiffNode> = all_loro_blocks
            .iter()
            .map(|b| {
                (
                    b.id.to_string(),
                    DiffNode {
                        parent_id: b.parent_id.to_string(),
                        is_page: b.is_page(),
                    },
                )
            })
            .collect();
        let loro_ids = subtree_or_error(&doc_uri, &loro_nodes, "Loro")?;
        let loro_map: HashMap<String, &Block> = all_loro_blocks
            .iter()
            .filter(|b| loro_ids.contains(&b.id.to_string()))
            .map(|b| (b.id.to_string(), b))
            .collect();

        // Fetch ALL blocks and scope them in Rust: a `parent_id LIKE
        // '<doc_uri>%'` filter finds only direct children, so nested blocks
        // would be falsely reported as only_in_loro.
        // task_state lives inside the properties JSON, so surface it as a
        // column for the field comparison below.
        let sql = format!(
            "SELECT *, json_extract(properties, '$.task_state') AS task_state FROM \
             {BLOCK_READ_TABLE}"
        );
        let all_rows = self
            .engine()
            .execute_query(sql.to_string(), HashMap::new(), None)
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("SQL query failed: {}", e),
                    Some(serde_json::json!({"sql": sql})),
                )
            })?;

        let mut rows_by_id: HashMap<String, &holon_api::StorageEntity> = HashMap::new();
        for row in &all_rows {
            if let Some(Value::String(id)) = row.get("id") {
                rows_by_id.insert(id.clone(), row);
            }
        }

        let mut sql_nodes: HashMap<String, DiffNode> = HashMap::with_capacity(rows_by_id.len());
        for (id, row) in &rows_by_id {
            sql_nodes.insert(
                id.clone(),
                sql_row_node(row, id).map_err(|e| {
                    rmcp::ErrorData::internal_error(
                        format!("SQL block row is not diffable: {e}"),
                        None,
                    )
                })?,
            );
        }
        let sql_ids = subtree_or_error(&doc_uri, &sql_nodes, "SQL")?;
        let sql_map: HashMap<String, &holon_api::StorageEntity> = sql_ids
            .iter()
            .map(|id| (id.clone(), rows_by_id[id]))
            .collect();

        // Compare
        let mut only_in_loro = Vec::new();
        let mut only_in_sql = Vec::new();
        let mut mismatches = Vec::new();

        for (id, loro_block) in &loro_map {
            if let Some(sql_row) = sql_map.get(id) {
                let mut diffs = Vec::new();
                // Compare key fields
                for field in &["content", "parent_id", "content_type", "task_state"] {
                    let loro_val = match *field {
                        "content" => Some(loro_block.content.clone()),
                        "parent_id" => Some(loro_block.parent_id.to_string()),
                        "content_type" => Some(loro_block.content_type.to_string()),
                        "task_state" => loro_block.get_property_str("task_state"),
                        _ => unreachable!("field '{}' listed but not extracted", field),
                    };
                    let sql_val = match sql_row.get(*field) {
                        None | Some(Value::Null) => None,
                        Some(Value::String(s)) => Some(s.clone()),
                        Some(other) => Some(format!("{:?}", other)),
                    };
                    if loro_val != sql_val {
                        diffs.push(serde_json::json!({
                            "field": field,
                            "loro": loro_val,
                            "sql": sql_val,
                        }));
                    }
                }
                if !diffs.is_empty() {
                    mismatches.push(serde_json::json!({
                        "block_id": id,
                        "diffs": diffs,
                    }));
                }
            } else {
                only_in_loro.push(serde_json::json!({
                    "block_id": id,
                    "content": loro_block.content,
                    "parent_id": loro_block.parent_id,
                }));
            }
        }

        for id in sql_map.keys() {
            if !loro_map.contains_key(id) {
                let row = &sql_map[id];
                only_in_sql.push(serde_json::json!({
                    "block_id": id,
                    "content": row.get("content").map(|v| format!("{:?}", v)),
                    "parent_id": row.get("parent_id").map(|v| format!("{:?}", v)),
                }));
            }
        }

        let result = serde_json::json!({
            "doc_id": params.doc_id,
            "loro_block_count": loro_map.len(),
            "sql_block_count": sql_map.len(),
            "only_in_loro": only_in_loro,
            "only_in_sql": only_in_sql,
            "field_mismatches": mismatches,
        });

        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string_pretty(&result).map_err(|e| {
                rmcp::ErrorData::internal_error(
                    "serialization_failed",
                    Some(serde_json::json!({"error": e.to_string()})),
                )
            })?,
        )]))
    }

    #[tool(
        description = "Read raw org file content from disk for a document. Resolves doc_id (UUID \
                       or file path) to a file path via aliases. A relative path joins the vault \
                       root; the file must lie inside the vault, symlinks resolved, or the call \
                       fails."
    )]
    async fn read_org_file(
        &self,
        Parameters(params): Parameters<ReadOrgFileParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let file_path = self.resolve_to_file_path(&params.doc_id).await?;
        let file_path = file_path.as_path();

        let content = self
            .debug
            .org_filesystem()
            .read_to_string(file_path)
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("Failed to read file '{}': {}", file_path.display(), e),
                    None,
                )
            })?;

        let result = serde_json::json!({
            "doc_id": params.doc_id,
            "file_path": file_path.display().to_string(),
            "content": content,
            "byte_length": content.len(),
        });

        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string_pretty(&result).map_err(|e| {
                rmcp::ErrorData::internal_error(
                    "serialization_failed",
                    Some(serde_json::json!({"error": e.to_string()})),
                )
            })?,
        )]))
    }

    #[tool(
        description = "Render a document's org text, from either store, at either scope. `source`: \
                       `sql` (default) is the write authority — what org write-back projects to \
                       disk; `loro` is the CRDT tree. `scope`: `document` (default) includes the \
                       `#+TITLE:`/`#+ID:` header, `blocks` is the body alone. Diff \
                       `source=sql` against read_org_file to see pending or lost write-back, and \
                       `sql` against `loro` at the SAME scope to spot Loro↔SQL divergence. A \
                       path `doc_id` is relative to the vault root; the file must lie inside \
                       the vault, symlinks resolved, or the call fails."
    )]
    async fn render_org(
        &self,
        Parameters(params): Parameters<RenderOrgParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let renderer = self
            .debug
            .live_debug
            .read()
            .expect("live_debug cell poisoned")
            .writeback_renderer
            .clone()
            .ok_or_else(|| {
                rmcp::ErrorData::internal_error(
                    "render_org needs org file sync, which this session does not wire",
                    None,
                )
            })?;

        let vault_file = self.resolve_to_file_path(&params.doc_id).await?;
        let doc_uri = self
            .resolve_document_uri(&renderer, &params.doc_id, &vault_file)
            .await?;
        let file_path = vault_file.as_path();

        // The Loro store is ONE global tree, so its blocks are scoped to the
        // document here; the SQL reader is already doc-scoped.
        let loro_tree = match params.source {
            RenderSource::Sql => Vec::new(),
            RenderSource::Loro => self.get_loro_blocks(&params.doc_id).await?,
        };
        let blocks = match params.source {
            RenderSource::Sql => renderer.read_blocks(&doc_uri).await.map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("reading `{doc_uri}` from the write authority failed: {e:#}"),
                    None,
                )
            })?,
            RenderSource::Loro => document_subtree(&doc_uri, &loro_tree),
        };

        let rendered = match (params.source, params.scope) {
            (_, RenderScope::Blocks) => renderer
                .render_body(&doc_uri, file_path, &blocks)
                .await
                .map_err(|e| {
                    rmcp::ErrorData::internal_error(
                        format!("body render of `{doc_uri}` failed: {e:#}"),
                        None,
                    )
                })?,
            // The write-back path proper: the header comes from the document
            // store, exactly as the FileSyncController takes it.
            (RenderSource::Sql, RenderScope::Document) => renderer
                .render_blocks(&doc_uri, file_path, &blocks)
                .await
                .map_err(|e| {
                    rmcp::ErrorData::internal_error(
                        format!("write-back render of `{doc_uri}` failed: {e:#}"),
                        None,
                    )
                })?,
            // Loro must supply its OWN header block, or the render would mix
            // stores and stop being a divergence probe.
            (RenderSource::Loro, RenderScope::Document) => {
                let doc_block = loro_tree.iter().find(|b| b.id == doc_uri).ok_or_else(|| {
                    rmcp::ErrorData::invalid_params(
                        format!(
                            "source=loro scope=document: the Loro tree holds no block `{doc_uri}` \
                             to render a header from; retry with scope=blocks"
                        ),
                        None,
                    )
                })?;
                renderer
                    .render_document_block(doc_block, &blocks, file_path)
                    .await
                    .map_err(|e| {
                        rmcp::ErrorData::internal_error(
                            format!("loro-header render of `{doc_uri}` failed: {e:#}"),
                            None,
                        )
                    })?
            }
        };

        let result = serde_json::json!({
            "doc_id": params.doc_id,
            "doc_uri": doc_uri.as_str(),
            "file_path": file_path.display().to_string(),
            "source": params.source,
            "scope": params.scope,
            "rendered": rendered.text,
            "losses": rendered.losses.iter().map(|l| l.to_string()).collect::<Vec<_>>(),
            "block_count": blocks.len(),
        });

        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string_pretty(&result).map_err(|e| {
                rmcp::ErrorData::internal_error(
                    "serialization_failed",
                    Some(serde_json::json!({"error": e.to_string()})),
                )
            })?,
        )]))
    }

    #[tool(
        description = "Run a GQL/PRQL/SQL query and return its block result as DENSE org text in \
                       one call — the token-efficient way to load a filtered task list for \
                       planning/editing. The query is the FILTER: you write it exactly like \
                       `execute_query` (same `language`, `params`, `context_id`). It MUST return \
                       block rows. Canonical example — active (non-DONE) tasks of a page, in \
                       holon_sql: `SELECT * FROM block WHERE parent_id = :pid AND \
                       task_state_category != 'done'` with params {\"pid\": \"<page-uuid>\"}; scope \
                       a subtree with a `from descendants` context query. \n\n\
                       Output `dense_org`: each headline's :PROPERTIES:/:ID:/:END: drawer is \
                       compressed to a trailing `{#alias}` token (a short per-query handle) — far \
                       fewer tokens than read_org_file. A `{#alias^}` token (trailing caret) means \
                       one or more UNSELECTED ancestors were elided above this block, so its shown \
                       parent is not its real parent — display-only, safe to ignore. Everything \
                       else is plain org: tags are the headline tag group BEFORE the token \
                       (`* TODO Title :tag1:tag2: {#3}`), other properties stay in the \
                       `:PROPERTIES:` drawer under the headline. A property whose key no drawer \
                       line can spell (`a b`, `END`, `id`, ...) is not in the drawer: \
                       `omitted_properties` maps each such row's alias to those keys, so a row \
                       absent from it shows every property it holds. A row the text shows \
                       otherwise than the block is stored (a stored title `TODO Plan` with no \
                       task state shows as a task when the header declares `TODO`; a stored title ending in `:x:` shows `x` as a \
                       tag) is named in `unfaithful_rows` with what differs; when its text does \
                       not even read back as one row, dense_patch refuses every patch of that \
                       projection. A body line starting with `*` or `#+` is shown with one more \
                       leading comma (`,* x`, `,#+CAPTION: x`): that is org's escape, and a line \
                       you write that way is body text. The `#+TODO:` header declares the task keywords of \
                       every file the rows belong to (org's defaults for a file that declares \
                       none). \n\n\
                       Returns a `projection_handle`. EDIT `dense_org` (retitle, edit body lines, \
                       change TODO/DONE state, edit tags and drawer properties, add/move/nest \
                       rows; keep each \
                       row's `{#alias}` to preserve identity; a row with NO token becomes a NEW \
                       block; the `^` marker is noise you may drop) and pass it plus the handle \
                       to `dense_patch` to apply as one batch. Omitting a block does NOT delete \
                       it (use dense_patch's `delete`)."
    )]
    async fn dense_query(
        &self,
        Parameters(params): Parameters<DenseQueryParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        use holon_api::block::Block;

        use crate::dense_projection::Projection;
        use crate::dense_projection::build_projection;

        let context = self
            .service()
            .build_context(
                params.context_id.as_deref(),
                params.context_parent_id.as_deref(),
            )
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(format!("Failed to resolve context: {e:#}"), None)
            })?;

        let mut holon_params = HashMap::new();
        for (k, v) in &params.params {
            holon_params.insert(k.clone(), json_to_holon_value(v.clone()));
        }

        let language = params
            .language
            .parse::<QueryLanguage>()
            .map_err(|e| rmcp::ErrorData::invalid_params(format!("Invalid language: {e}"), None))?;

        let query_result = self
            .service()
            .execute_query(&params.query, language, holon_params, context)
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("Query failed: {e:#}"),
                    Some(serde_json::json!({"query": params.query, "language": params.language})),
                )
            })?;

        // Parse each result row into a Block via the canonical row parser. A
        // row that is not a block row is a caller error (the query must select
        // block columns) — fail loud rather than silently drop it.
        let mut blocks = Vec::with_capacity(query_result.rows.len());
        for row in &query_result.rows {
            let block = Block::try_from(row.clone()).map_err(|e| {
                rmcp::ErrorData::invalid_params(
                    format!(
                        "dense_query result row is not a block (the query must return block rows, \
                         e.g. `SELECT * FROM block ...`): {e}"
                    ),
                    None,
                )
            })?;
            blocks.push(block);
        }

        let vocabularies =
            document_vocabularies(&self.service(), parent_ids(blocks.iter())).await?;
        let built = build_projection(blocks, &vocabularies).map_err(|e| {
            rmcp::ErrorData::internal_error(format!("building dense projection failed: {e}"), None)
        })?;

        let handle = self
            .dense_projections
            .insert(Projection::new(params.query.clone(), &built));

        let omitted: serde_json::Map<String, serde_json::Value> = built
            .omitted
            .iter()
            .map(|(alias, keys)| (alias.to_string(), serde_json::json!(keys)))
            .collect();
        let unfaithful: serde_json::Map<String, serde_json::Value> = built
            .unfaithful
            .iter()
            .map(|(alias, why)| (alias.to_string(), serde_json::json!(why)))
            .collect();
        let result = serde_json::json!({
            "projection_handle": handle,
            "block_count": built.ordered_blocks.len(),
            "dense_org": built.dense_text,
            "omitted_properties": omitted,
            "unfaithful_rows": unfaithful,
        });

        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string_pretty(&result).map_err(|e| {
                rmcp::ErrorData::internal_error(
                    "serialization_failed",
                    Some(serde_json::json!({"error": e.to_string()})),
                )
            })?,
        )]))
    }

    #[tool(
        description = "Apply an edited dense projection (from dense_query) back to the store as one \
                       batch. Pass the `projection_handle` and the edited `dense_org` text. \
                       Matching is by `{#alias}` token: a row keeping its token updates that block \
                       (retitle, body lines, change TODO/DONE state, tags, drawer properties, \
                       move/nest); a row with NO token is CREATED as a new block at its tree \
                       position, with its body lines, tags and drawer properties; the \
                       `{#alias^}` gap marker is ignored. Tags \
                       are the org headline tag group; properties are a `:PROPERTIES:` drawer \
                       under the headline, one `:key: value` line each; deleting a drawer line \
                       removes that property, and the drawer keeps the line order you write. \
                       Example — post a decision with two options: \
                       `* ? Which store? :decision:` + drawer `:choose: 1` `:recommend: a`, then \
                       `** Turso` + drawer `:option: a` and `** SQLite` + drawer `:option: b`. \
                       A value org cannot hold raw (empty, surrounding space, a line break) \
                       is a JSON string literal, as dense_query shows it: `:note: \"\"`. \
                       An edit applies exactly or the patch is refused before any write, \
                       naming the row: a new row's `:ID:` line, an `:ID:` naming another block, \
                       a repeated drawer key, a key org does not write back as a property \
                       (`_`-prefixed, `tags`, `sequence`, a block field such as `content` or \
                       `parent_id`, ...), a tag org cannot carry \
                       (`:a b:`), text before the first row other than the header dense_query \
                       emitted, a `{#alias}` token that does not end its headline line, a task \
                       keyword the row's own file does not declare, a line of a row that org \
                       does not read back as that row's text — a `#+TITLE:`, `#+TODO:`, \
                       `#+FILETAGS:`, `#+CATEGORY:`, `#+PROPERTY:`, `#+ID:` or other line org \
                       reads for the whole page, a `#+begin_src` block, a `#+CALL:` line, or \
                       a `#+` line inside an example or export block (write each `,#+...` as \
                       the refusal names it) — a carriage \
                       return anywhere in the text (send LF line breaks), \
                       a row whose lines dense_query did not show hold more than 100 emphasis \
                       marks (`*` `/` `_` `+` `=` `~`) in all, \
                       and any \
                       field dense_patch does not write: \
                       priority, SCHEDULED/DEADLINE, REQUIRES, COLLAPSED — on a new row when \
                       present, on an existing row when changed (leave them as dense_query \
                       showed them; set them with execute_operation). \
                       A row you leave exactly as dense_query showed it is not an edit: it plans \
                       nothing and never blocks the patch, even when it is listed in \
                       `unfaithful_rows`. A task keyword is stored with the category its own \
                       file's `#+TODO:` ring gives it. \
                       Blocks you omit are NOT deleted — list their aliases in `delete` to remove \
                       them with their whole subtrees (a row the text keeps in place inside a \
                       deleted subtree refuses the patch by its name; move it under another \
                       row first). Optimistic concurrency: if any block you touch, or the \
                       `#+TODO:` keywords of a document the projection shows, \
                       changed since dense_query, the whole patch is REJECTED with a conflict list \
                       (re-run dense_query and retry). Set `dry_run: true` to preview the planned \
                       operations without applying. A stale/unknown handle is a loud error. \
                       REJECTIONS APPLY NOTHING (unknown handle, conflict, a plan whose \
                       references do not all resolve — all refuse before the first write). If the \
                       engine fails once writing has begun, the ops already dispatched are rolled \
                       back at the write authority when it can take them back: that error reads \
                       ROLLED BACK, carries `rollback: \"rolled_back\"`, and the whole corrected \
                       patch may be re-applied. The rollback undoes only this patch's own \
                       writes: an edit or a peer's sync that landed meanwhile stays, except one \
                       made into a block only the patch's writes kept alive, which the report \
                       names under `lost_concurrent_writes`. When the rollback is refused (the \
                       undo history no longer holds the patch's writes, a document joined or \
                       left the authority, or the authority has no rollback, as in a SQL-only \
                       session) the error is a PARTIAL APPLY report carrying \
                       `rollback_refused` plus every plan row that DID land (`applied`) and every \
                       row that did not (`not_applied`); re-applying then duplicates the landed \
                       rows — reconcile them first. \
                       After the writes, every written row is read back: a row the store does \
                       not show as you wrote it rolls the patch back (ROLLED BACK) or, when the \
                       rollback is refused, is reported as APPLIED INEXACTLY, both with \
                       `mismatched_rows`. Another writer that changes a patched row before the \
                       read-back also causes this: a loud refusal, never a silent change. The \
                       read-back compares each written row's title, state, tags, drawer, body, \
                       parent and (for a created or moved row) the sibling it follows, in the \
                       block read model, with the stored task-state category against the \
                       row's ring, and then the same fields as the row's org file holds \
                       them: its real document rendered as write-back will write it, parsed \
                       back. It does not read the file from disk, and it does not check the \
                       rows the patch did not write. A check that cannot finish takes the \
                       writes back like a mismatch."
    )]
    async fn dense_patch(
        &self,
        Parameters(params): Parameters<DensePatchParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        use holon_org_format::Alias;
        use holon_org_format::parse_dense_with;

        use crate::dense_patch::plan_patch;
        let projection = self
            .dense_projections
            .get(&params.handle)
            .map_err(|e| rmcp::ErrorData::invalid_params(format!("{e}"), None))?;

        crate::dense_patch::refuse_unparsable_text(&projection, &params.text).map_err(|e| {
            rmcp::ErrorData::invalid_params(format!("could not plan patch: {e}"), None)
        })?;
        let classifier = self.link_classifier();
        let parsed = parse_dense_with(&params.text, &classifier).map_err(|e| {
            rmcp::ErrorData::invalid_params(format!("edited dense text did not parse: {e}"), None)
        })?;

        let mut delete_aliases = Vec::with_capacity(params.delete.len());
        for a in &params.delete {
            delete_aliases.push(Alias::parse(a).map_err(|e| {
                rmcp::ErrorData::invalid_params(format!("invalid delete alias {a:?}: {e}"), None)
            })?);
        }

        let rings_now =
            document_vocabularies(&self.service(), projection.vocabularies.parents()).await?;
        let changed_rings = projection.vocabularies.changed_in(&rings_now);
        if !changed_rings.is_empty() {
            return Err(rmcp::ErrorData::invalid_params(
                format!(
                    "conflict: the `#+TODO:` keywords of the document under {} changed since \
                     dense_query — patch rejected. Re-run dense_query and retry.",
                    changed_rings.join(", ")
                ),
                Some(serde_json::json!({ "changed_keyword_documents": changed_rings })),
            ));
        }

        let mut plan =
            plan_patch(&projection, &params.text, &parsed, &delete_aliases).map_err(|e| {
                rmcp::ErrorData::invalid_params(format!("could not plan patch: {e}"), None)
            })?;

        // Optimistic concurrency: re-read updated_at for every touched block
        // from the same `block` matview the projection was taken from; reject
        // the whole batch if any changed.
        let mut conflicts: Vec<String> = Vec::new();
        if !plan.verify.is_empty() {
            let id_list = plan
                .verify
                .iter()
                .map(|(id, _)| format!("'{}'", id.as_str().replace('\'', "''")))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!("SELECT id, updated_at FROM block WHERE id IN ({id_list})");
            let current = self
                .service()
                .execute_raw_sql(&sql, HashMap::new())
                .await
                .map_err(|e| {
                    rmcp::ErrorData::internal_error(
                        format!("concurrency re-read failed: {e}"),
                        None,
                    )
                })?;
            let mut now: HashMap<String, i64> = HashMap::new();
            for row in &current.rows {
                if let (Some(id), Some(ts)) = (
                    row.get("id").and_then(|v| v.as_string()),
                    row.get("updated_at").and_then(|v| v.as_i64()),
                ) {
                    now.insert(id.to_string(), ts);
                }
            }
            for (id, expected) in &plan.verify {
                match now.get(id.as_str()) {
                    Some(cur) if *cur == expected.updated_at => {}
                    _ => conflicts.push(id.as_str().to_string()),
                }
            }
        }
        if !conflicts.is_empty() {
            return Err(rmcp::ErrorData::invalid_params(
                format!(
                    "conflict: {} block(s) changed since dense_query — patch rejected. Re-run \
                     dense_query and retry.",
                    conflicts.len()
                ),
                Some(serde_json::json!({ "conflicting_blocks": conflicts })),
            ));
        }
        settle_deleted_subtrees(&self.service(), &mut plan, &projection).await?;
        if let Some(refusal) =
            over_sibling_work(&self.service(), &plan, &projection.file_id).await?
        {
            return Err(rmcp::ErrorData::invalid_params(
                format!("could not plan patch: {refusal}"),
                Some(serde_json::json!({ "refused_rows": [refusal] })),
            ));
        }
        let files = self.org_files();
        if let Some(files) = &files {
            let refusals =
                file_refusals(&self.service(), files, &plan, &projection.file_id).await?;
            if !refusals.is_empty() {
                return Err(rmcp::ErrorData::invalid_params(
                    format!("could not plan patch: {}", refusals.join("; ")),
                    Some(serde_json::json!({ "refused_rows": refusals })),
                ));
            }
        }

        if params.dry_run {
            let result = serde_json::json!({
                "dry_run": true,
                "op_count": plan.ops.len(),
                "move_count": plan.move_count(),
                "ops": plan.ops.iter().map(describe_patch_op).collect::<Vec<_>>(),
            });
            return Ok(CallToolResult::success(vec![Content::text(
                serde_json::to_string_pretty(&result).unwrap_or_default(),
            )]));
        }

        let counts =
            apply_plan(&self.service(), files.as_ref(), &plan, &projection.file_id).await?;

        let result = serde_json::json!({
            "applied": true,
            "created": counts.created,
            "updated": counts.updated,
            "moved": counts.moved,
            "deleted": counts.deleted,
        });
        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string_pretty(&result).unwrap_or_default(),
        )]))
    }

    #[tool(
        description = "Render a block's UI as a structural tree. Returns what an LLM agent would \
                       'see': widget hierarchy, entity IDs, labels, and nesting. Use format \
                       'text' for readable output or 'json' for structured data. Subtrees the \
                       render interpreter defers to the platform layer (a live_query's rows) are \
                       resolved by running the query once, unless expand_deferred is false; any \
                       subtree left unresolved is reported as an explicit 'unevaluated' node, so \
                       an empty result always means empty and never 'not evaluated'. By default \
                       each entity-bound node also carries the rect the window actually painted \
                       for it (x/y/width/height/has_visible_area); pass include_geometry=false \
                       to omit it."
    )]
    async fn describe_ui(
        &self,
        Parameters(params): Parameters<DescribeUiParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let block_uri = EntityUri::parse(&params.block_id).map_err(|e| {
            rmcp::ErrorData::invalid_params(
                format!("Invalid block_id '{}': {}", params.block_id, e),
                None,
            )
        })?;

        let svc = self.builder_services().ok_or_else(|| {
            rmcp::ErrorData::internal_error(
                "describe_ui requires a running frontend (builder_services not registered)",
                None,
            )
        })?;

        // Ensure the watcher is running, then wait for BOTH readiness barriers
        // (first Structure event, and for a data-driven block the first Data
        // batch). Stopping at Structure made a cold probe snapshot a list that
        // had no rows yet and report it as genuinely empty.
        let block_id = block_uri.clone();
        let svc_ready = svc.clone();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            svc_ready.await_ready(&block_id),
        )
        .await
        .ok(); // ALLOW(ok): timeout non-fatal — render whatever we have

        let svc_resolve = svc.clone();
        let mut display_tree =
            tokio::task::spawn_blocking(move || svc_resolve.snapshot_resolved(&block_id))
                .await
                .map_err(|e| {
                    rmcp::ErrorData::internal_error(
                        format!("Shadow interpretation panicked: {e}"),
                        None,
                    )
                })?;

        // The interpreter is pure and synchronous, so it hands back structural
        // prototypes for the subtrees it defers to the platform layer. Resolve
        // them here, or mark them — never report a prototype as content.
        let resolver = crate::describe_ui_expand::EngineResolver { services: svc };
        let policy = if params.expand_deferred {
            crate::describe_ui_expand::DeferredPolicy::Expand(&resolver)
        } else {
            crate::describe_ui_expand::DeferredPolicy::MarkOnly
        };
        crate::describe_ui_expand::resolve_deferred(&mut display_tree, policy).await;

        let output = if params.include_geometry {
            let geometry = self.debug.geometry.get();
            format_display_tree_with_geometry(&display_tree, &params.format, geometry.as_deref())?
        } else {
            format_display_tree(&display_tree, &params.format)?
        };
        Ok(CallToolResult::success(vec![Content::text(output)]))
    }

    #[tool(
        description = "Capture a screenshot of a running Holon frontend window. Returns the \
                       screenshot as a PNG image. Works with GPUI (window title 'Holon') and \
                       Blinc frontends. Optionally specify a window_title to match a specific \
                       frontend."
    )]
    #[allow(unused_variables)]
    async fn screenshot(
        &self,
        Parameters(params): Parameters<ScreenshotParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        // macOS: capture the app's own OS window via xcap (out-of-process).
        #[cfg(target_os = "macos")]
        {
            // xcap window enumeration is blocking — run on a blocking thread
            let window_title = params.window_title;
            let png_bytes =
                tokio::task::spawn_blocking(move || capture_window_as_png(window_title.as_deref()))
                    .await
                    .map_err(|e| {
                        rmcp::ErrorData::internal_error(
                            format!("Screenshot task panicked: {e}"),
                            None,
                        )
                    })?
                    .map_err(|e| rmcp::ErrorData::internal_error(e, None))?;

            let b64 =
                base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &png_bytes);

            return Ok(CallToolResult::success(vec![Content::image(
                b64,
                "image/png",
            )]));
        }

        // Android: no OS-level window capture — capture in-process via the GPUI
        // window's `render_to_image` (offscreen wgpu readback), reached through
        // the same interaction pump as click/type_text.
        #[cfg(target_os = "android")]
        {
            let tx = self.debug.interaction_tx.get().ok_or_else(|| {
                rmcp::ErrorData::internal_error(
                    "No GPUI window connected (interaction channel not set up)",
                    None,
                )
            })?;

            let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
            tx.clone()
                .try_send(crate::server::InteractionCommand {
                    event: crate::server::InteractionEvent::CaptureScreenshot,
                    response_tx: resp_tx,
                })
                .map_err(|_| {
                    rmcp::ErrorData::internal_error("GPUI interaction channel disconnected", None)
                })?;

            let resp = resp_rx.await.map_err(|_| {
                rmcp::ErrorData::internal_error("GPUI did not respond to screenshot request", None)
            })?;

            let captured = resp.screenshot.ok_or_else(|| {
                rmcp::ErrorData::internal_error(
                    format!(
                        "screenshot capture failed: {}",
                        resp.detail.as_deref().unwrap_or("no detail from renderer")
                    ),
                    None,
                )
            })?;

            let png_bytes = encode_rgba_to_png(captured.width, captured.height, captured.rgba)
                .map_err(|e| rmcp::ErrorData::internal_error(e, None))?;

            let b64 =
                base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &png_bytes);

            return Ok(CallToolResult::success(vec![Content::image(
                b64,
                "image/png",
            )]));
        }

        // Genuinely unsupported platforms fail loud rather than faking output.
        #[cfg(not(any(target_os = "macos", target_os = "android")))]
        return Err(rmcp::ErrorData::internal_error(
            "Screenshot capture is not supported on this platform",
            None,
        ));
    }

    #[tool(
        description = "Inspect the GPUI cross-block navigation state. Shows the reactive tree \
                       (widget hierarchy with navigators and entity IDs) and the cached focus \
                       path (ancestor chain from root to focused entity, with operations and \
                       collection markers). Use this to debug navigation issues."
    )]
    async fn describe_navigation(&self) -> Result<CallToolResult, rmcp::ErrorData> {
        let state = self.debug.navigation_state.read().unwrap();
        let focus_path_desc = self.debug.input_router.describe_focus_path();
        let output = format!(
            "── Reactive Tree ──\n{}\n\n── Focus Path ──\n{}",
            state.tree_description, focus_path_desc,
        );
        Ok(CallToolResult::success(vec![Content::text(output)]))
    }

    // ── UI interaction tools (semantic level) ──────────────────────────

    #[tool(
        description = "Simulate arrow-key navigation between blocks. Walks the reactive tree via \
                       focus-path to find the next focusable block in the given direction. \
                       Returns the target block_id and cursor placement."
    )]
    async fn send_navigation(
        &self,
        Parameters(params): Parameters<SendNavigationParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        use holon_frontend::input::WidgetInput;
        use holon_frontend::navigation::Boundary;
        use holon_frontend::navigation::CursorHint;
        use holon_frontend::navigation::NavDirection;

        let direction = match params.direction.to_lowercase().as_str() {
            "up" => NavDirection::Up,
            "down" => NavDirection::Down,
            "left" => NavDirection::Left,
            "right" => NavDirection::Right,
            other => {
                return Err(rmcp::ErrorData::invalid_params(
                    format!(
                        "Invalid direction '{other}', expected 'up', 'down', 'left', or 'right'"
                    ),
                    None,
                ));
            }
        };

        let boundary = match direction {
            NavDirection::Up | NavDirection::Left => Boundary::Top,
            NavDirection::Down | NavDirection::Right => Boundary::Bottom,
        };

        let hint = CursorHint {
            column: params.cursor_column.unwrap_or(0),
            boundary,
        };
        let input = WidgetInput::Navigate { direction, hint };

        let from_entity_uri = holon_api::EntityUri::parse(&params.from_entity_id).map_err(|e| {
            rmcp::ErrorData::invalid_params(
                format!("from_entity_id is not a valid EntityUri: {e}"),
                None,
            )
        })?;
        match self
            .debug
            .input_router
            .bubble_input(&from_entity_uri, &input)
        {
            Some(holon_frontend::input::InputAction::Focus {
                block_id,
                placement,
            }) => Ok(CallToolResult::success(vec![Content::text(
                serde_json::json!({
                    "target_block_id": block_id.as_str(),
                    "placement": format!("{:?}", placement),
                })
                .to_string(),
            )])),
            Some(other) => Ok(CallToolResult::success(vec![Content::text(
                serde_json::json!({
                    "action": format!("{:?}", other),
                })
                .to_string(),
            )])),
            None => Ok(CallToolResult::success(vec![Content::text(
                serde_json::json!({
                    "result": "at_boundary",
                    "detail": "No navigation target found (cursor is at the edge)"
                })
                .to_string(),
            )])),
        }
    }

    #[tool(
        description = "List the conditions the app is currently disclosing — every degradation \
                       that has been raised and not yet cleared, oldest first, with its severity, \
                       its fixed label, the instance detail the user is shown, and where it is \
                       placed (toast / banner / modal / section). Read-only. Use it to check what \
                       a run is complaining about instead of inferring degradation from blank \
                       pages. A server with no bus wired SAYS SO — that is not an all-clear."
    )]
    async fn conditions_list(&self) -> Result<CallToolResult, rmcp::ErrorData> {
        let report = crate::conditions_report::report(self.debug.conditions.get().map(|b| &**b));
        Ok(CallToolResult::success(vec![Content::text(report)]))
    }

    #[tool(
        description = "List every panic record this app keeps, newest first, each with its full \
                       message, site and thread: this run's, the ones no start has shown yet, \
                       and the ones already shown, plus the count of records dropped to keep the \
                       dirs bounded. The same text the Settings crash history copies. Read-only: \
                       reading marks nothing as seen."
    )]
    async fn crash_records(&self) -> Result<CallToolResult, rmcp::ErrorData> {
        let history = holon_frontend::crash_history::CrashHistory::of_this_process();
        Ok(CallToolResult::success(vec![Content::text(
            history.to_text(),
        )]))
    }

    #[tool(
        description = "List EVERY vault file one format's adapter refused to read, by path, with \
                       the adapter's error. A `vault-ingest-failed` condition is one per format \
                       and names only its first few files; this is the whole list behind it. \
                       `format` is the condition's subject (`org`, `cooklang`, …). Read-only."
    )]
    async fn refused_files(
        &self,
        Parameters(params): Parameters<RefusedFilesParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let report = crate::conditions_report::refused_files_report(
            self.debug.conditions.get().map(|b| &**b),
            &params.format,
        );
        Ok(CallToolResult::success(vec![Content::text(report)]))
    }

    #[tool(
        description = "List the live keybinding registry as action → key chord (e.g. `move_up` → \
                       [\"alt\",\"up\"]). Unions BOTH registries and tags each entry with its \
                       source: `structural` (chords wired to reactive operations — indent, \
                       split_block, …) and `window` (the frontend's platform keymap — undo, redo, \
                       quick-open, tab switching). `context` names the keymap context a chord is \
                       scoped to (null = always active). The chord's key names are exactly what \
                       send_key_chord's `keys` accepts, so a binding read here can be sent back \
                       verbatim — never hardcode a shortcut."
    )]
    async fn list_keybindings(&self) -> Result<CallToolResult, rmcp::ErrorData> {
        let services = self.builder_services().ok_or_else(|| {
            rmcp::ErrorData::internal_error(
                "list_keybindings needs a frontend, which this session does not wire",
                None,
            )
        })?;

        let window = self.debug.window_key_bindings.get();
        let bindings: Vec<serde_json::Value> = crate::keybindings::union_key_bindings(
            services.key_bindings_snapshot(),
            window.map(|v| v.as_slice()),
        )
        .map_err(|e| rmcp::ErrorData::internal_error(e, None))?
        .into_iter()
        .map(|b| {
            serde_json::json!({
                "action": b.action,
                "chord": b.keys,
                "registry": b.registry.as_str(),
                "context": b.context,
            })
        })
        .collect();

        let result = serde_json::json!({
            "bindings": bindings,
            // Disclose a missing registry instead of presenting a partial
            // snapshot as complete — an under-reporting introspection tool
            // turns into a confident wrong answer (dogfood 2026-08-07).
            "window_registry": match window {
                Some(_) => "published by the running frontend",
                None => "UNAVAILABLE — no windowed frontend published a keymap in this session, \
                         so window-level chords (undo/redo/quick-open/tab switching) are NOT \
                         listed below",
            },
        });

        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string_pretty(&result).map_err(|e| {
                rmcp::ErrorData::internal_error(
                    "serialization_failed",
                    Some(serde_json::json!({"error": e.to_string()})),
                )
            })?,
        )]))
    }

    #[tool(
        description = "Press a keyboard shortcut (key chord) at a specific entity, through the \
                       SAME real input pipeline a user's keystroke takes: the target is focused, \
                       then the chord is dispatched as platform key events, so whichever \
                       registry owns the chord (structural or window-level) handles it exactly as \
                       in production. The chord is first looked up in the union registry \
                       `list_keybindings` reports; an unbound chord is NOT dispatched. `matched` \
                       reports what the KEYMAP matched; `dispatched` reports what actually ran, \
                       each entry carrying its own `outcome` (succeeded / failed / pending) — \
                       trust `dispatched`. `status`: `executed` (an action the chord matched ran \
                       AND succeeded), `dispatched_but_failed` (it ran and returned an error, see \
                       `detail`), `dispatched_outcome_pending` (it ran but had not reported an \
                       outcome within 1.5s — NOT a success claim), `dispatched_other_action` \
                       (something ran, but not what the chord matched — a shadowed-chord bug), \
                       `bound_but_not_dispatched` (pressed, nothing ran), `unbound` (bound in \
                       neither registry — nothing was sent). ATTRIBUTION is by press window: \
                       everything dispatched between the press starting and returning is credited \
                       to this chord, so presses are serialized and an unrelated background \
                       dispatch landing in the window would appear here. Read the chord from \
                       list_keybindings rather than hardcoding it."
    )]
    async fn send_key_chord(
        &self,
        Parameters(params): Parameters<SendKeyChordParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let keys: Vec<holon_frontend::input::Key> = params
            .keys
            .iter()
            .map(|s| parse_key(s))
            .collect::<Result<_, _>>()
            .map_err(|e| rmcp::ErrorData::invalid_params(e, None))?;
        let chord = holon_api::KeyChord::new(&keys);

        let entity_uri = holon_api::EntityUri::parse(&params.entity_id).map_err(|e| {
            rmcp::ErrorData::invalid_params(
                format!("entity_id is not a valid EntityUri: {e}"),
                None,
            )
        })?;

        let services = self.builder_services().ok_or_else(|| {
            rmcp::ErrorData::internal_error(
                "send_key_chord needs a frontend, which this session does not wire",
                None,
            )
        })?;
        let window = self.debug.window_key_bindings.get();
        let bindings = crate::keybindings::union_key_bindings(
            services.key_bindings_snapshot(),
            window.map(|v| v.as_slice()),
        )
        .map_err(|e| rmcp::ErrorData::internal_error(e, None))?;
        let matched = crate::keybindings::match_chord(&bindings, &chord);

        // A chord nobody registered and a registered chord that no-opped used
        // to be the same `action:none` answer, so a broken driver was
        // indistinguishable from a deliberately inert key (dogfood
        // 2026-08-07). Separate them: report `unbound` without pressing
        // anything, and name every chord that IS bound.
        if matched.is_empty() {
            let known: Vec<serde_json::Value> = bindings
                .iter()
                .map(|b| {
                    serde_json::json!({
                        "action": b.action,
                        "chord": b.keys,
                        "registry": b.registry.as_str(),
                    })
                })
                .collect();
            return Ok(CallToolResult::success(vec![Content::text(
                serde_json::json!({
                    "status": "unbound",
                    "keys": params.keys,
                    "detail": "This chord is bound in neither the structural nor the window \
                               registry, so nothing was dispatched. `bound_chords` lists every \
                               chord that IS bound.",
                    "bound_chords": known,
                })
                .to_string(),
            )]));
        }

        let driver = self.debug.user_driver.get().ok_or_else(|| {
            rmcp::ErrorData::internal_error(
                "send_key_chord needs a UserDriver — the frontend has not registered one yet",
                None,
            )
        })?;
        // The driver's contract takes the layout root; take the real one the
        // frontend published rather than fabricate a tree.
        let root_tree = self.debug.input_router.root_tree().ok_or_else(|| {
            rmcp::ErrorData::internal_error(
                "send_key_chord: no frontend has published a root tree to the input router yet",
                None,
            )
        })?;
        let root_id = holon_frontend::focus_path::resolve_entity_id(&root_tree)
            .unwrap_or_else(|| entity_uri.clone());

        // What a keymap MATCHED and what the app DISPATCHED are two different
        // claims, and reporting the first as the second hides every bug that
        // shadows an action between the two (dogfood 2026-08-08: cmd+enter
        // reported `cycle_task_state` while `split_block` ran). Bracket the
        // press with a journal mark and report the dispatch truth.
        let journal = services.dispatch_journal().ok_or_else(|| {
            rmcp::ErrorData::internal_error(
                "send_key_chord cannot report what a chord dispatched: this session's services \
                 expose no dispatch journal, so the reply would only be able to repeat the keymap \
                 match",
                None,
            )
        })?;
        // Attribution is by press window, so only one press may be in flight:
        // a concurrent call would take entries this one caused, and vice versa.
        let _press_slot = self.debug.key_chord_press.lock().await;
        let mark = journal.mark();

        let pressed = driver
            .send_key_chord(&root_id, &root_tree, &entity_uri, &chord, HashMap::new())
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!(
                        "send_key_chord({:?}, {:?}): the chord is bound but the press failed: {e:#}",
                        params.entity_id, params.keys
                    ),
                    None,
                )
            })?;

        // Dispatch is fire-and-forget, so an outcome can legitimately still be
        // unknown when the press returns. Give it a bounded chance to land;
        // whatever is still pending is REPORTED as pending, never as success.
        let read_back = |journal: &holon_frontend::dispatch_journal::DispatchJournal| {
            journal.since(mark).map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!(
                        "send_key_chord: reading back what {:?} dispatched failed: {e:#}",
                        params.keys
                    ),
                    None,
                )
            })
        };
        let mut dispatched = read_back(&journal)?;
        let settle_deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
        while dispatched.iter().any(|d| d.outcome.is_pending())
            && std::time::Instant::now() < settle_deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            dispatched = read_back(&journal)?;
        }

        let matched_actions: Vec<&str> = matched.iter().map(|b| b.action.as_str()).collect();
        let (status, detail) =
            crate::key_chord_report::classify(pressed, &matched_actions, &dispatched);

        let dispatched_json: Vec<serde_json::Value> = dispatched
            .iter()
            .map(|d| {
                use holon_frontend::dispatch_journal::DispatchOutcome;
                let (outcome, error) = match &d.outcome {
                    DispatchOutcome::Pending => ("pending", None),
                    DispatchOutcome::Succeeded => ("succeeded", None),
                    DispatchOutcome::Failed(e) => ("failed", Some(e.clone())),
                };
                serde_json::json!({
                    "entity": d.entity_name,
                    "operation": d.op_name,
                    "target": d.target,
                    "outcome": outcome,
                    "error": error,
                })
            })
            .collect();

        let matched_json: Vec<serde_json::Value> = matched
            .iter()
            .map(|b| {
                serde_json::json!({
                    "action": b.action,
                    "registry": b.registry.as_str(),
                    "context": b.context,
                })
            })
            .collect();
        Ok(CallToolResult::success(vec![Content::text(
            serde_json::json!({
                "status": status,
                "detail": detail,
                "keys": params.keys,
                "entity_id": params.entity_id,
                "matched": matched_json,
                "dispatched": dispatched_json,
            })
            .to_string(),
        )]))
    }

    // ── UI interaction tools (raw input level) ─────────────────────────

    #[tool(
        description = "Click an element in the GPUI window. Prefer `entity_id` (a block id from \
                       describe_ui): the click is dispatched at the element's center via the same \
                       entity-addressed UserDriver path the E2E tests use — it resolves the \
                       element bounds, hit-tests the point, warns if a different element is on \
                       top, and survives scroll/relayout. When the target is a main-region block \
                       editor the call additionally WAITS for that editor to take window focus \
                       and ERRORS if it never does, so a success means the caret is seated and a \
                       following `insert_text`/`type_text` will land — a click is never reported \
                       as a bare hit-test. Falls back to raw `x`/`y` pixel coordinates when \
                       `entity_id` is omitted; that form cannot verify focus and reports the \
                       window's `handled` flag instead. Dispatches MouseDown+MouseUp events."
    )]
    async fn click(
        &self,
        Parameters(params): Parameters<ClickParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        if let Some(entity_id) = &params.entity_id {
            let driver = self.debug.user_driver.get().ok_or_else(|| {
                rmcp::ErrorData::internal_error(
                    "No UserDriver installed — the frontend has not registered one yet",
                    None,
                )
            })?;
            let entity_uri = holon_api::EntityUri::parse(entity_id).map_err(|e| {
                rmcp::ErrorData::invalid_params(
                    format!("entity_id is not a valid EntityUri: {e}"),
                    None,
                )
            })?;
            driver
                .click_entity(&entity_uri, &params.region)
                .await
                .map_err(|e| {
                    rmcp::ErrorData::internal_error(format!("click_entity failed: {e}"), None)
                })?;
            return Ok(CallToolResult::success(vec![Content::text(
                serde_json::json!({
                    "clicked_entity": entity_id,
                    "region": params.region,
                })
                .to_string(),
            )]));
        }

        let tx = self.debug.interaction_tx.get().ok_or_else(|| {
            rmcp::ErrorData::internal_error(
                "No GPUI window connected (interaction channel not set up)",
                None,
            )
        })?;

        let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
        tx.clone()
            .try_send(crate::server::InteractionCommand {
                event: crate::server::InteractionEvent::MouseClick {
                    position: (params.x, params.y),
                    button: params.button.clone(),
                    modifiers: params.modifiers.clone(),
                },
                response_tx: resp_tx,
            })
            .map_err(|_| {
                rmcp::ErrorData::internal_error("GPUI interaction channel disconnected", None)
            })?;

        let response = resp_rx.await.map_err(|_| {
            rmcp::ErrorData::internal_error("GPUI did not respond to click event", None)
        })?;

        // The coordinate form has no entity to prove focus against, so it
        // reports what the window did with the event instead of asserting a
        // success it cannot verify. `handled:false` means no element consumed
        // the click — nothing was focused by it.
        Ok(CallToolResult::success(vec![Content::text(
            serde_json::json!({
                "clicked": [params.x, params.y],
                "button": params.button,
                "handled": response.handled,
            })
            .to_string(),
        )]))
    }

    #[tool(
        description = "Turn the scroll wheel at a point in the GPUI window. `dx`/`dy` are \
                       line-based deltas (positive dy = down, positive dx = right). Pass \
                       `entity_id` to scroll at the center of a rendered block; otherwise provide \
                       `x`/`y` pixel coordinates. Dispatched through the same UserDriver channel \
                       as click/type_text, so it works off-screen and does not move the host \
                       cursor."
    )]
    async fn scroll(
        &self,
        Parameters(params): Parameters<ScrollParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let driver = self.debug.user_driver.get().ok_or_else(|| {
            rmcp::ErrorData::internal_error(
                "No UserDriver installed — the frontend has not registered one yet",
                None,
            )
        })?;

        match &params.entity_id {
            Some(entity_id) => {
                let entity_uri = holon_api::EntityUri::parse(entity_id).map_err(|e| {
                    rmcp::ErrorData::invalid_params(
                        format!("entity_id is not a valid EntityUri: {e}"),
                        None,
                    )
                })?;
                driver
                    .scroll_entity(&entity_uri, params.dx, params.dy)
                    .await
                    .map_err(|e| {
                        rmcp::ErrorData::internal_error(format!("scroll_entity failed: {e}"), None)
                    })?;
                Ok(CallToolResult::success(vec![Content::text(
                    serde_json::json!({
                        "scrolled_entity": entity_id,
                        "delta": [params.dx, params.dy],
                    })
                    .to_string(),
                )]))
            }
            None => {
                driver
                    .scroll_at(params.x, params.y, params.dx, params.dy)
                    .await
                    .map_err(|e| {
                        rmcp::ErrorData::internal_error(format!("scroll_at failed: {e}"), None)
                    })?;
                Ok(CallToolResult::success(vec![Content::text(
                    serde_json::json!({
                        "scrolled_at": [params.x, params.y],
                        "delta": [params.dx, params.dy],
                    })
                    .to_string(),
                )]))
            }
        }
    }

    #[tool(
        description = "Send keystrokes to the GPUI window. For special keys use names like \
                       'enter', 'tab', 'escape', 'backspace', 'up', 'down', etc. For regular \
                       text, each character is sent as a separate keystroke."
    )]
    async fn type_text(
        &self,
        Parameters(params): Parameters<TypeTextParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let tx = self.debug.interaction_tx.get().ok_or_else(|| {
            rmcp::ErrorData::internal_error(
                "No GPUI window connected (interaction channel not set up)",
                None,
            )
        })?;

        let keystrokes: Vec<String> = if is_special_key(&params.text) {
            vec![params.text.clone()]
        } else {
            params.text.chars().map(|c| c.to_string()).collect()
        };

        // Track how many keystrokes were actually CONSUMED. GPUI's
        // `dispatch_keystroke` returns `false` for a plain character when no
        // input handler is installed — i.e. no editor is focused — so the
        // keystroke is dropped on the floor (dogfood #5 row 147: 22 keystrokes
        // vanished after a failed click cleared focus, yet the tool reported
        // success). We must fail loud on that instead of faking
        // `keystrokes_sent`.
        let mut handled_count = 0usize;
        for key in &keystrokes {
            let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
            tx.clone()
                .try_send(crate::server::InteractionCommand {
                    event: crate::server::InteractionEvent::KeyDown {
                        keystroke: key.clone(),
                        modifiers: params.modifiers.clone(),
                    },
                    response_tx: resp_tx,
                })
                .map_err(|_| {
                    rmcp::ErrorData::internal_error("GPUI interaction channel disconnected", None)
                })?;

            let response = resp_rx.await.map_err(|_| {
                rmcp::ErrorData::internal_error("GPUI did not respond to key event", None)
            })?;
            if response.handled {
                handled_count += 1;
            }
        }

        // No keystroke was consumed by anything (no focused editor, no matching
        // action) — the input silently vanished. Fail loud like `click` does,
        // rather than returning a success payload the caller will trust.
        let dropped = match type_text_drop_outcome(keystrokes.len(), handled_count) {
            Ok(dropped) => dropped,
            Err(total) => {
                return Err(rmcp::ErrorData::internal_error(
                    format!(
                        "type_text dropped all {total} keystroke(s): no focused editor (or bound \
                         action) consumed them. Focus an editor first (e.g. click a block), then \
                         retry."
                    ),
                    None,
                ));
            }
        };

        Ok(CallToolResult::success(vec![Content::text(
            serde_json::json!({
                "keystrokes_sent": keystrokes.len(),
                "keystrokes_handled": handled_count,
                "dropped": dropped,
            })
            .to_string(),
        )]))
    }

    #[tool(
        description = "Insert text through the soft-keyboard `insertText:` path instead of \
                       hardware KeyDown events. Unlike `type_text` (which sends per-character \
                       KeyDown keystrokes through the GPUI keymap), this commits the whole string \
                       straight into the focused editor's input handler — the same path iOS UIKit \
                       uses for the on-screen keyboard. A soft Return is sent as \"\\n\" and \
                       becomes an `enter` action (split_block), not a literal newline. Use this \
                       to exercise soft-keyboard-only behavior that a KeyDown-driven test cannot \
                       reach."
    )]
    async fn insert_text(
        &self,
        Parameters(params): Parameters<InsertTextParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let tx = self.debug.interaction_tx.get().ok_or_else(|| {
            rmcp::ErrorData::internal_error(
                "No GPUI window connected (interaction channel not set up)",
                None,
            )
        })?;

        let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
        tx.clone()
            .try_send(crate::server::InteractionCommand {
                event: crate::server::InteractionEvent::InsertText {
                    text: params.text.clone(),
                },
                response_tx: resp_tx,
            })
            .map_err(|_| {
                rmcp::ErrorData::internal_error("GPUI interaction channel disconnected", None)
            })?;

        let response = resp_rx.await.map_err(|_| {
            rmcp::ErrorData::internal_error("GPUI did not respond to insert_text event", None)
        })?;

        Ok(CallToolResult::success(vec![Content::text(
            serde_json::json!({
                "inserted_text": params.text,
                "handled": response.handled,
            })
            .to_string(),
        )]))
    }
}

// --- Key parsing helpers ---

/// Parse a string key name into a `Key`, in the same vocabulary
/// `list_keybindings` reports.
fn parse_key(s: &str) -> Result<holon_frontend::input::Key, String> {
    s.parse()
}

/// Check if a string is a special key name (not regular text).
fn is_special_key(s: &str) -> bool {
    matches!(
        s.to_lowercase().as_str(),
        "enter"
            | "return"
            | "tab"
            | "escape"
            | "esc"
            | "backspace"
            | "delete"
            | "space"
            | "up"
            | "down"
            | "left"
            | "right"
            | "home"
            | "end"
            | "pageup"
            | "pagedown"
    ) || (s.starts_with('f') && s.len() <= 3 && s[1..].parse::<u8>().is_ok())
}

// --- Screenshot capture ---
//
// Uses xcap fork (nightscape/xcap#feat/macos-offscreen-windows) which
// uses `OptionAll` instead of `OptionOnScreenOnly`, so windows on other
// macOS desktops/spaces are visible.

/// PNG-encode a tightly-packed RGBA8 buffer captured from the GPUI window.
/// Fails loud if the buffer length disagrees with `width * height * 4`.
#[cfg(target_os = "android")]
fn encode_rgba_to_png(width: u32, height: u32, rgba: Vec<u8>) -> Result<Vec<u8>, String> {
    let img = image::RgbaImage::from_raw(width, height, rgba).ok_or_else(|| {
        format!("captured RGBA buffer does not match dimensions {width}x{height}")
    })?;
    let mut png_buf = std::io::Cursor::new(Vec::new());
    img.write_to(&mut png_buf, image::ImageFormat::Png)
        .map_err(|e| format!("PNG encoding failed: {e}"))?;
    Ok(png_buf.into_inner())
}

/// Minimal window descriptor, decoupled from `xcap::Window` so the selection
/// predicate can be unit-tested over a mocked window list.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq)]
struct WindowCandidate {
    title: String,
    app_name: String,
    pid: u32,
    width: u32,
    height: u32,
    minimized: bool,
}

/// Pick which window to capture, returning its index into `windows`.
///
/// GPUI spawns several windows on our pid: a full-size main window titled
/// "Holon" PLUS tiny auxiliary/phantom windows (an untitled 500x500, an
/// offscreen ~32px strip). The old predicate matched pid + `title == "Holon"`
/// with `.find()`, which returned whichever such window enumerated FIRST —
/// often a phantom — then `capture_image` failed with `minimized=true`.
///
/// Robust rule (both branches): keep every CAPTURABLE candidate (non-zero
/// area) and pick the LARGEST by pixel area. `minimized` is NOT a filter: the
/// xcap fork enumerates windows on other Spaces / behind other windows and
/// reports many of them as `minimized` on macOS, yet they capture fine (the
/// whole point of the offscreen-window fork). Filtering them out made
/// `screenshot` fail with "No window matched" whenever Holon was occluded or on
/// another desktop. Stable whether a phantom reports an empty title or
/// duplicates "Holon". Fail loud listing every candidate when none qualifies —
/// never silently grab a zero-area phantom.
///
/// - `explicit_title`: match any candidate whose title OR app-name contains the
///   needle (case-insensitive), then largest among them.
/// - no title: our own process's largest non-empty-titled window.
#[cfg(target_os = "macos")]
fn select_window_index(
    windows: &[WindowCandidate],
    our_pid: u32,
    explicit_title: Option<&str>,
) -> Result<usize, String> {
    // Capturable = has on-screen extent. Occluded / other-Space windows that
    // xcap flags `minimized` are still captured by the offscreen fork, so they
    // must stay in the running.
    let capturable = |w: &WindowCandidate| w.width > 0 && w.height > 0;
    let area = |w: &WindowCandidate| u64::from(w.width) * u64::from(w.height);

    let (predicate_desc, matches): (String, Vec<usize>) = match explicit_title {
        Some(title) => {
            let needle = title.to_lowercase();
            let idxs = windows
                .iter()
                .enumerate()
                .filter(|(_, w)| {
                    capturable(w)
                        && (w.title.to_lowercase().contains(&needle)
                            || w.app_name.to_lowercase().contains(&needle))
                })
                .map(|(i, _)| i)
                .collect();
            (format!("capturable, title/app contains {title:?}"), idxs)
        }
        None => {
            let idxs = windows
                .iter()
                .enumerate()
                .filter(|(_, w)| capturable(w) && w.pid == our_pid && !w.title.is_empty())
                .map(|(i, _)| i)
                .collect();
            (
                format!("capturable, own pid {our_pid}, non-empty title"),
                idxs,
            )
        }
    };

    matches
        .into_iter()
        .max_by_key(|&i| area(&windows[i]))
        .ok_or_else(|| {
            let available: Vec<String> = windows
                .iter()
                .map(|w| {
                    format!(
                        "{:?} (app={:?}, pid={}, {}x{}, minimized={})",
                        w.title, w.app_name, w.pid, w.width, w.height, w.minimized
                    )
                })
                .collect();
            format!("No window matched ({predicate_desc}). Candidates: {available:?}")
        })
}

#[cfg(target_os = "macos")]
fn capture_window_as_png(window_title: Option<&str>) -> Result<Vec<u8>, String> {
    let windows = xcap::Window::all().map_err(|e| format!("Failed to enumerate windows: {e}"))?;

    let our_pid = std::process::id();

    // Snapshot each xcap window into a plain descriptor (same order as
    // `windows`) so the pure predicate's chosen index maps back 1:1.
    // ALLOW(ok): OS window queries — a missing field defaults, never fatal.
    let candidates: Vec<WindowCandidate> = windows
        .iter()
        .map(|w| WindowCandidate {
            title: w.title().unwrap_or_default(),
            app_name: w.app_name().unwrap_or_default(),
            pid: w.pid().unwrap_or(0),
            width: w.width().unwrap_or(0),
            height: w.height().unwrap_or(0),
            minimized: w.is_minimized().unwrap_or(false),
        })
        .collect();

    let idx = select_window_index(&candidates, our_pid, window_title)?;
    let window = &windows[idx];

    let win_title = window.title().unwrap_or_default();
    let win_app = window.app_name().unwrap_or_default();
    let win_w = window.width().unwrap_or(0);
    let win_h = window.height().unwrap_or(0);
    let win_x = window.x().unwrap_or(0);
    let win_y = window.y().unwrap_or(0);
    let win_minimized = window.is_minimized().unwrap_or(false);

    let img = window.capture_image().map_err(|e| {
        format!(
            "capture_image failed: {e} (title={win_title:?}, app={win_app:?}, \
             size={win_w}x{win_h}, pos=({win_x},{win_y}), minimized={win_minimized})"
        )
    })?;

    let mut png_buf = std::io::Cursor::new(Vec::new());
    img.write_to(&mut png_buf, image::ImageFormat::Png)
        .map_err(|e| format!("PNG encoding failed: {e}"))?;
    Ok(png_buf.into_inner())
}

// --- Helper methods for debug tools ---
impl HolonMcpServer {
    /// Build the standard `QueryResult` JSON response from a set of holon rows,
    /// optionally annotating each row with profile metadata.
    fn finalize_query_response(
        &self,
        rows: &[holon_api::StorageEntity],
        duration_ms: Option<f64>,
        include_profile: bool,
        format: OutputFormat,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let json_rows: Vec<HashMap<String, serde_json::Value>> = rows
            .iter()
            .map(|row| {
                let mut json_row = row_to_json(row).map_err(row_json_error)?;

                if include_profile {
                    let row_string_keyed: HashMap<String, Value> = row
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.clone()))
                        .collect();
                    let profile = self.engine().profile_resolver().resolve(&row_string_keyed);
                    json_row.insert(
                        "_profile".to_string(),
                        serde_json::json!({
                            "name": profile.name,
                            "render": format!("{:?}", profile.render),
                            "operations": profile.operations.iter()
                                .map(|op| format!("{}.{}", op.entity_name, op.name))
                                .collect::<Vec<_>>(),
                        }),
                    );
                }

                Ok(json_row)
            })
            .collect::<Result<_, rmcp::ErrorData>>()?;

        if format == OutputFormat::Toon {
            // TOON carries the rows only (no row_count/duration envelope — the
            // header's `[N]` already states the count). Callers that need the
            // envelope stay on JSON.
            let toon = rows_to_toon(&json_rows)?;
            return Ok(CallToolResult::success(vec![Content::text(toon)]));
        }

        let result = QueryResult {
            rows: json_rows.clone(),
            row_count: json_rows.len(),
            duration_ms,
        };

        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string(&result).map_err(|e| {
                rmcp::ErrorData::internal_error(
                    "serialization_failed",
                    Some(serde_json::json!({"error": e.to_string()})),
                )
            })?,
        )]))
    }

    /// The `content` and stored `source_language` of a source block, read from
    /// `block_raw`.
    ///
    /// Fails loud when the block has no row or no content: both callers EXECUTE
    /// what they load, so a `None` here would mean silently running nothing.
    async fn load_source_block(
        &self,
        block_id: &str,
    ) -> Result<(String, Option<String>), rmcp::ErrorData> {
        let lookup_sql = format!(
            "SELECT content, source_language FROM block_raw WHERE id = '{}'",
            block_id.replace('\'', "''")
        );
        let lookup = self
            .service()
            .execute_raw_sql(&lookup_sql, HashMap::new())
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("Failed to look up source block '{block_id}': {e:#}"),
                    None,
                )
            })?;
        let row = lookup.rows.into_iter().next().ok_or_else(|| {
            rmcp::ErrorData::invalid_params(
                format!("No block found with id '{block_id}'"),
                Some(serde_json::json!({"block_id": block_id})),
            )
        })?;
        let content = row
            .get("content")
            .and_then(|v| v.as_string())
            .ok_or_else(|| {
                rmcp::ErrorData::invalid_params(
                    format!("Block '{block_id}' has no content"),
                    Some(serde_json::json!({"block_id": block_id})),
                )
            })?
            .to_string();
        let stored_language = row
            .get("source_language")
            .and_then(|v| v.as_string())
            .map(|s| s.to_string());
        Ok((content, stored_language))
    }

    /// The now-query text and language, or a loud error naming the block.
    ///
    /// Asserts the param contract in [`NOW_QUERY_PARAMS`]: a block that does
    /// not reference them cannot honour the agent scope.
    async fn now_query(&self) -> Result<(String, QueryLanguage), rmcp::ErrorData> {
        let (query, stored_language) = self.load_source_block(NOW_QUERY_SOURCE_BLOCK).await?;
        let missing: Vec<&str> = NOW_QUERY_PARAMS
            .iter()
            .copied()
            .filter(|param| !query.contains(param))
            .collect();
        if !missing.is_empty() {
            return Err(rmcp::ErrorData::invalid_params(
                format!(
                    "the now-query source block '{NOW_QUERY_SOURCE_BLOCK}' does not reference                      {missing:?}; now_for_agent binds those params, and a block that ignores them                      silently drops the agent scope. Reference each in the block's SQL —                      `task_state IN ($state_todo, $state_doing)`, `assigned-to = $agent_id`,                      `LIMIT $limit`, and `$agent_id` again in the claimed-first ORDER BY."
                ),
                Some(serde_json::json!({
                    "block_id": NOW_QUERY_SOURCE_BLOCK,
                    "missing_params": missing,
                })),
            ));
        }
        let language_str = stored_language.ok_or_else(|| {
            rmcp::ErrorData::invalid_params(
                format!(
                    "block '{NOW_QUERY_SOURCE_BLOCK}' has no source_language, so it is not a query                      source block — now_for_agent needs the vault's now-query there"
                ),
                Some(serde_json::json!({"block_id": NOW_QUERY_SOURCE_BLOCK})),
            )
        })?;
        let language = language_str.parse::<QueryLanguage>().map_err(|e| {
            rmcp::ErrorData::invalid_params(
                format!("block '{NOW_QUERY_SOURCE_BLOCK}' has an invalid source_language: {e}"),
                None,
            )
        })?;
        Ok((query, language))
    }

    /// Where write-back puts this session's rows; `None` when it syncs no
    /// files, so no file holds them.
    fn org_files(&self) -> Option<OrgFiles> {
        let cell = self
            .debug
            .live_debug
            .read()
            .expect("live_debug cell poisoned");
        Some(OrgFiles {
            renderer: cell.writeback_renderer.clone()?,
            documents: cell.loro_doc_store.clone(),
            root: cell.org_root.clone(),
        })
    }

    fn current_loro_doc_store(
        &self,
    ) -> Option<Arc<tokio::sync::RwLock<holon_loro::LoroDocumentStore>>> {
        self.debug
            .live_debug
            .read()
            .expect("live_debug cell poisoned")
            .loro_doc_store
            .clone()
    }

    /// Build a `LoroBackend` over the live, swappable global doc from the
    /// `live_debug` cell. `None` when Loro is not wired in this config; a wired
    /// store whose global doc is unreachable is an error, not `None`.
    #[cfg(debug_assertions)]
    async fn live_loro_backend(&self) -> Result<Option<LoroBackend>, rmcp::ErrorData> {
        let store = {
            let cell = self
                .debug
                .live_debug
                .read()
                .expect("live_debug cell poisoned");
            cell.loro_doc_store.clone()
        };
        match store {
            None => Ok(None),
            Some(store) => {
                let doc = {
                    let guard = store.read().await;
                    guard.get_doc(DocScope::Global).await.map_err(|e| {
                        rmcp::ErrorData::internal_error(
                            format!("live Loro global doc unreachable: {e}"),
                            None,
                        )
                    })?
                };
                Ok(Some(LoroBackend::from_document(
                    doc,
                    self.engine().clock().clone(),
                )))
            }
        }
    }

    /// The live Loro doc's lamport height, or `None` when Loro is not wired.
    #[cfg(debug_assertions)]
    async fn live_lamport_height(&self) -> Result<Option<u32>, rmcp::ErrorData> {
        match self.live_loro_backend().await? {
            None => Ok(None),
            Some(backend) => {
                let height = backend.lamport_height().await.map_err(|e| {
                    rmcp::ErrorData::internal_error(
                        format!("live Loro lamport_height failed: {e}"),
                        None,
                    )
                })?;
                Ok(Some(height))
            }
        }
    }

    /// Per-parent child-id lists from the live Loro tree (only parents that
    /// have children are keyed), for cross-checking against the
    /// CDC-mirrored snapshot.
    #[cfg(debug_assertions)]
    async fn live_loro_tree_children(
        &self,
        backend: &LoroBackend,
    ) -> Result<std::collections::BTreeMap<String, Vec<String>>, rmcp::ErrorData> {
        let blocks = backend.get_all_blocks(Traversal::ALL).await.map_err(|e| {
            rmcp::ErrorData::internal_error(format!("live Loro get_all_blocks failed: {e}"), None)
        })?;
        let mut out = std::collections::BTreeMap::new();
        for block in &blocks {
            let parent = block.id.to_string();
            let children = backend.list_children(&parent).await.map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!("live Loro list_children({parent}) failed: {e}"),
                    None,
                )
            })?;
            if !children.is_empty() {
                out.insert(parent, children);
            }
        }
        Ok(out)
    }

    /// Resolve a doc_id (UUID or file path) to blocks from Loro.
    async fn get_loro_blocks(&self, doc_id: &str) -> Result<Vec<Block>, rmcp::ErrorData> {
        let store = self.current_loro_doc_store().ok_or_else(|| {
            rmcp::ErrorData::internal_error("Loro is not enabled in this session", None)
        })?;

        let store_read = store.read().await;
        let mut loro_doc = store_read.resolve_by_doc_id(doc_id).await;
        if loro_doc.is_none() {
            // Try as file path
            loro_doc = store_read.get(std::path::Path::new(doc_id)).await;
        }
        let loro_doc = loro_doc.ok_or_else(|| {
            rmcp::ErrorData::invalid_params(
                format!("Document '{}' not found in Loro store", doc_id),
                None,
            )
        })?;

        let backend = LoroBackend::from_document(loro_doc, self.engine().clock().clone());
        backend.get_all_blocks(Traversal::ALL).await.map_err(|e| {
            rmcp::ErrorData::internal_error(format!("Failed to read blocks from Loro: {}", e), None)
        })
    }

    /// Resolve a doc_id to its block URI.
    async fn resolve_doc_uri(&self, doc_id: &str) -> Result<String, rmcp::ErrorData> {
        Ok(doc_uri_from_arg(doc_id)?.to_string())
    }

    /// Resolve a doc_id (UUID or path) to a file path on disk.
    /// The document a `doc_id` argument names, given the file it resolved to.
    ///
    /// A path argument names a FILE, and the stores key a document by the id
    /// its own bytes declare — the same `doc_id_from_content` the ingest keys
    /// the store by. Deriving one from the other any other way (minting
    /// `block:<path>`) names a document that exists nowhere, which reads back
    /// as an empty render rather than as an error.
    async fn resolve_document_uri(
        &self,
        renderer: &holon_filesystem::WritebackRenderer,
        doc_id: &str,
        vault_file: &holon_filesystem::VaultPath,
    ) -> Result<EntityUri, rmcp::ErrorData> {
        if !doc_arg_is_path(doc_id) {
            return doc_uri_from_arg(doc_id);
        }
        let file_path = vault_file.as_path();

        let content = self
            .debug
            .org_filesystem()
            .read_to_string(file_path)
            .await
            .map_err(|e| {
                rmcp::ErrorData::internal_error(
                    format!(
                        "cannot read '{}' to resolve its document id: {e}",
                        file_path.display()
                    ),
                    None,
                )
            })?;

        renderer
            .declared_doc_id(file_path, &content)
            .map_err(|e| {
                rmcp::ErrorData::invalid_params(
                    format!(
                        "cannot resolve the document id '{}' declares: {e:#}",
                        file_path.display()
                    ),
                    Some(serde_json::json!({ "file_path": file_path.display().to_string() })),
                )
            })?
            .ok_or_else(|| {
                rmcp::ErrorData::invalid_params(
                    format!(
                        "'{}' declares no document id, so no document's blocks are keyed by it.                          Ingest stamps `#+ID:` on every file it adopts, so this file was never                          ingested in this session — pass a UUID, or let the app scan the vault.",
                        file_path.display()
                    ),
                    Some(serde_json::json!({ "file_path": file_path.display().to_string() })),
                )
            })
    }

    async fn resolve_to_file_path(
        &self,
        doc_id: &str,
    ) -> Result<holon_filesystem::VaultPath, rmcp::ErrorData> {
        let root = self
            .debug
            .live_debug
            .read()
            .expect("live_debug cell poisoned")
            .org_root
            .clone()
            .ok_or_else(|| {
                rmcp::ErrorData::invalid_params(
                    format!(
                        "cannot read '{doc_id}': this session has no vault root to confine reads to"
                    ),
                    None,
                )
            })?;
        let fs = self.debug.org_filesystem();
        // Every arm passes the gate: an alias target comes from org files,
        // which anyone who can write the vault controls. The refusal names the
        // argument, never the path it resolved to.
        let refuse = |e: holon_filesystem::CanonicalRefusal, subject: &str| {
            rmcp::ErrorData::invalid_params(
                format!("refusing to read '{doc_id}': {}", e.naming(subject)),
                None,
            )
        };
        let confine_alias = |path: &std::path::Path| {
            holon_filesystem::VaultPath::inside_canonical(&*fs, &root, path)
                .map_err(|e| refuse(e, "its file"))
        };

        if doc_arg_is_path(doc_id) {
            // An absolute argument replaces the root in `join`, so both kinds
            // meet the gate.
            match holon_filesystem::VaultPath::inside_canonical(&*fs, &root, &root.join(doc_id)) {
                Err(e) if e.names_no_entry() => {}
                verdict => return verdict.map_err(|e| refuse(e, "it")),
            }
        }

        // Try to resolve via Loro aliases. The registry is keyed by the
        // SCHEMED document URI the ingest registered, so a bare uuid has to be
        // normalized before the lookup or it matches nothing.
        if let Some(store) = self.current_loro_doc_store() {
            let store_read = store.read().await;
            if let Some(path) = store_read.resolve_alias_to_path(doc_id).await {
                return confine_alias(&path);
            }
            if let Ok(uri) = doc_uri_from_arg(doc_id) {
                if uri.as_str() != doc_id {
                    if let Some(path) = store_read.resolve_alias_to_path(uri.as_str()).await {
                        return confine_alias(&path);
                    }
                }
            }
        }

        Err(rmcp::ErrorData::invalid_params(
            format!(
                "Cannot resolve '{}' to a file path. Provide a UUID with registered alias or a \
                 file path.",
                doc_id
            ),
            None,
        ))
    }
}

#[cfg(all(test, target_os = "macos"))]
mod window_select_tests {
    use super::WindowCandidate;
    use super::select_window_index;

    fn win(title: &str, app: &str, pid: u32, w: u32, h: u32, minimized: bool) -> WindowCandidate {
        WindowCandidate {
            title: title.to_string(),
            app_name: app.to_string(),
            pid,
            width: w,
            height: h,
            minimized,
        }
    }

    /// The GPUI phantom cluster: an untitled 500x500, an offscreen strip, and
    /// the real 3440x1440 "Holon". No title given ⇒ pick our own largest
    /// onscreen non-empty-titled window (the real one), not the phantom that
    /// enumerates first.
    #[test]
    fn own_process_picks_largest_onscreen_over_phantoms() {
        let ours = 4242;
        let wins = vec![
            win("", "holon-gpui", ours, 500, 500, false), // phantom, first
            win("Holon", "holon-gpui", ours, 3440, 32, false), // offscreen strip
            win("Holon", "holon-gpui", ours, 3440, 1440, false), // the real one
            win("Some Other App", "Other", 99, 4000, 4000, false), // not ours
        ];
        assert_eq!(select_window_index(&wins, ours, None), Ok(2));
    }

    /// An occluded / other-Space main window is reported `minimized` by the
    /// xcap fork yet still captures fine — so it must be SELECTED (largest,
    /// non-empty title), not filtered out. Filtering it made `screenshot` fail
    /// with "No window matched" whenever Holon was not frontmost.
    #[test]
    fn own_process_occluded_main_is_captured_over_phantom() {
        let ours = 7;
        let wins = vec![
            win("", "holon-gpui", ours, 500, 500, false), // untitled phantom
            win("Holon", "holon-gpui", ours, 3440, 1440, true), // real, xcap-minimized
        ];
        // idx 0 is dropped (empty title); the occluded main window wins.
        assert_eq!(select_window_index(&wins, ours, None), Ok(1));
    }

    /// Zero-area phantoms are still rejected: a window with no on-screen extent
    /// is not capturable, so an all-phantom list fails loud.
    #[test]
    fn zero_area_windows_are_not_capturable() {
        let ours = 7;
        let wins = vec![
            win("", "holon-gpui", ours, 0, 0, false),
            win("Holon", "holon-gpui", ours, 0, 0, false),
        ];
        let err = select_window_index(&wins, ours, None).unwrap_err();
        assert!(err.contains("No window matched"), "got: {err}");
        assert!(err.contains("Candidates"), "must list candidates: {err}");
    }

    /// Explicit title search matches title OR app-name (case-insensitive) and
    /// prefers the largest onscreen match.
    #[test]
    fn explicit_title_matches_and_prefers_largest() {
        let wins = vec![
            win("holon — small", "x", 1, 200, 100, false),
            win("HOLON — big", "x", 1, 1200, 800, false),
            win("Unrelated", "Other", 2, 5000, 5000, false),
        ];
        assert_eq!(select_window_index(&wins, 999, Some("holon")), Ok(1));
    }

    /// No candidate at all ⇒ loud error listing every candidate window.
    #[test]
    fn no_match_lists_all_candidates() {
        let wins = vec![win("Editor", "Zed", 1, 800, 600, false)];
        let err = select_window_index(&wins, 4242, None).unwrap_err();
        assert!(err.contains("No window matched"), "got: {err}");
        assert!(err.contains("Editor"), "must name the candidate: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── diff_loro_sql doc scoping (BugFunnel: schemed/bare + unscoped Loro) ──

    const DOC: &str = "block:1820f890-aaaa-bbbb-cccc-ddddeeeeffff";

    /// Build the same tree in the shape each arm supplies it, so the two
    /// extraction paths — `Block::is_page` and the `tags` column — are compared
    /// against each other rather than against a restatement of one of them.
    ///
    /// Shape: doc → {a → a1, page (Page) → page_kid}, plus a block under a
    /// different document.
    fn fixture() -> Vec<(&'static str, &'static str, bool)> {
        vec![
            ("block:a", DOC, false),
            ("block:a1", "block:a", false),
            ("block:page", DOC, true),
            ("block:page-kid", "block:page", false),
            ("block:foreign", "block:other-doc", false),
        ]
    }

    fn loro_nodes() -> HashMap<String, DiffNode> {
        fixture()
            .into_iter()
            .map(|(id, parent, page)| {
                // ALLOW(entity_uri_from_raw): test literals
                let (id_uri, parent_uri) = (EntityUri::from_raw(id), EntityUri::from_raw(parent));
                let mut b = Block::new_text(id_uri, parent_uri, "content");
                b.set_page(page);
                (
                    b.id.to_string(),
                    DiffNode {
                        parent_id: b.parent_id.to_string(),
                        is_page: b.is_page(),
                    },
                )
            })
            .collect()
    }

    fn sql_nodes() -> HashMap<String, DiffNode> {
        fixture()
            .into_iter()
            .map(|(id, parent, page)| {
                let mut row = StorageEntity::new();
                row.insert(Arc::from("id"), Value::String(id.to_string()));
                row.insert(Arc::from("parent_id"), Value::String(parent.to_string()));
                row.insert(
                    Arc::from("tags"),
                    Value::String(if page { r#"["Page"]"# } else { "[]" }.to_string()),
                );
                (
                    id.to_string(),
                    sql_row_node(&row, id).expect("row is diffable"),
                )
            })
            .collect()
    }

    #[test]
    fn doc_uri_from_arg_accepts_schemed_and_bare_alike() {
        let bare = "1820f890-aaaa-bbbb-cccc-ddddeeeeffff";
        assert_eq!(doc_uri_from_arg(bare).expect("a bare uuid").as_str(), DOC);
        assert_eq!(
            doc_uri_from_arg(DOC).expect("a schemed id").as_str(),
            DOC,
            "a schemed id must not re-scheme"
        );
    }

    #[test]
    fn doc_subtree_reaches_nested_blocks() {
        let ids = doc_subtree_ids(DOC, &sql_nodes()).expect("acyclic");
        assert!(ids.contains("block:a"));
        assert!(
            ids.contains("block:a1"),
            "nested block must be in the subtree"
        );
    }

    // A Page is a sub-document root: its blocks belong to that page's document,
    // so counting them here would compare two different documents.
    #[test]
    fn doc_subtree_excludes_a_page_child_and_its_subtree() {
        let ids = doc_subtree_ids(DOC, &sql_nodes()).expect("acyclic");
        assert!(!ids.contains("block:page"), "Page child leaked in: {ids:?}");
        assert!(
            !ids.contains("block:page-kid"),
            "Page subtree leaked in: {ids:?}"
        );
    }

    #[test]
    fn doc_subtree_excludes_another_documents_blocks() {
        let ids = doc_subtree_ids(DOC, &sql_nodes()).expect("acyclic");
        assert!(!ids.contains("block:foreign"));
    }

    /// The diff's core honesty property: both arms answer "is this block in the
    /// document?" identically, so a converged store diffs to nothing.
    #[test]
    fn both_arms_agree_on_membership_for_schemed_and_bare_ids() {
        let bare = "1820f890-aaaa-bbbb-cccc-ddddeeeeffff";
        for arg in [DOC, bare] {
            let uri = doc_uri_from_arg(arg).expect("a document id").to_string();
            let loro = doc_subtree_ids(&uri, &loro_nodes()).expect("acyclic");
            let sql = doc_subtree_ids(&uri, &sql_nodes()).expect("acyclic");
            assert_eq!(loro, sql, "arms disagree for doc_id {arg:?}");
            assert_eq!(
                loro,
                HashSet::from(["block:a".to_string(), "block:a1".to_string()]),
                "doc_id {arg:?}"
            );
        }
    }

    #[test]
    fn a_parent_cycle_is_named_rather_than_silently_dropped() {
        let mut nodes = sql_nodes();
        nodes.get_mut("block:a").expect("fixture").parent_id = "block:a1".to_string();
        let err = reject_parent_cycles(&nodes).expect_err("cycle must be rejected");
        assert!(err.contains("block:a"), "error must name the cycle: {err}");
    }

    #[test]
    fn sql_row_without_a_usable_tags_column_is_an_error() {
        let mut row = StorageEntity::new();
        row.insert(Arc::from("parent_id"), Value::String(DOC.to_string()));
        let err = sql_row_node(&row, "block:a").expect_err("missing tags must fail loud");
        assert!(err.contains("tags"), "got: {err}");
    }

    #[test]
    fn json_to_holon_string() {
        let v = json_to_holon_value(serde_json::json!("hello"));
        assert_eq!(v, Value::String("hello".into()));
    }

    #[test]
    fn output_format_defaults_to_toon() {
        assert!(parse_output_format(None).unwrap() == OutputFormat::Toon);
        assert!(parse_output_format(Some("toon")).unwrap() == OutputFormat::Toon);
        assert!(parse_output_format(Some("json")).unwrap() == OutputFormat::Json);
        assert!(parse_output_format(Some("yaml")).is_err());
    }

    // ── type_text fail-loud contract (dogfood #5 row 147) ────────────────────

    #[test]
    fn type_text_all_keystrokes_dropped_fails_loud() {
        // No focused editor → GPUI reports handled=false for every keystroke.
        // The tool must fail loud (Err) rather than report a fake success.
        assert_eq!(type_text_drop_outcome(22, 0), Err(22));
        assert_eq!(type_text_drop_outcome(1, 0), Err(1));
    }

    #[test]
    fn type_text_all_handled_reports_zero_dropped() {
        assert_eq!(type_text_drop_outcome(5, 5), Ok(0));
    }

    #[test]
    fn type_text_partial_handling_reports_dropped_count() {
        // At least one keystroke landed, so this is not the "no focus" case;
        // report the shortfall instead of failing the whole call.
        assert_eq!(type_text_drop_outcome(5, 3), Ok(2));
    }

    #[test]
    fn type_text_empty_input_is_vacuous_success() {
        // A special-key expansion that produced nothing must not be a "drop".
        assert_eq!(type_text_drop_outcome(0, 0), Ok(0));
    }

    #[test]
    fn json_to_holon_integer() {
        let v = json_to_holon_value(serde_json::json!(42));
        assert_eq!(v, Value::Integer(42));
    }

    #[test]
    fn json_to_holon_float() {
        let v = json_to_holon_value(serde_json::json!(2.5));
        assert_eq!(v, Value::Float(2.5));
    }

    #[test]
    fn json_to_holon_bool() {
        let v = json_to_holon_value(serde_json::json!(true));
        assert_eq!(v, Value::Boolean(true));
    }

    #[test]
    fn json_to_holon_null() {
        let v = json_to_holon_value(serde_json::json!(null));
        assert_eq!(v, Value::Null);
    }

    #[test]
    fn json_to_holon_array() {
        let v = json_to_holon_value(serde_json::json!([1, "two"]));
        match v {
            Value::Array(arr) => {
                assert_eq!(arr.len(), 2);
                assert_eq!(arr[0], Value::Integer(1));
                assert_eq!(arr[1], Value::String("two".into()));
            }
            _ => panic!("expected Array"),
        }
    }

    #[test]
    fn json_to_holon_object() {
        let v = json_to_holon_value(serde_json::json!({"key": "value"}));
        match v {
            Value::Object(map) => {
                assert_eq!(map.get("key").unwrap(), &Value::String("value".into()));
            }
            _ => panic!("expected Object"),
        }
    }

    #[test]
    fn holon_to_json_string() {
        let v = holon_to_json_value(&Value::String("hello".into())).unwrap();
        assert_eq!(v, serde_json::json!("hello"));
    }

    #[test]
    fn holon_to_json_integer() {
        let v = holon_to_json_value(&Value::Integer(42)).unwrap();
        assert_eq!(v, serde_json::json!(42));
    }

    #[test]
    fn holon_to_json_float() {
        let v = holon_to_json_value(&Value::Float(2.5)).unwrap();
        assert_eq!(v, serde_json::json!(2.5));
    }

    #[test]
    fn holon_to_json_bool() {
        let v = holon_to_json_value(&Value::Boolean(false)).unwrap();
        assert_eq!(v, serde_json::json!(false));
    }

    #[test]
    fn holon_to_json_null() {
        let v = holon_to_json_value(&Value::Null).unwrap();
        assert_eq!(v, serde_json::Value::Null);
    }

    #[test]
    fn holon_to_json_datetime() {
        let v = holon_to_json_value(&Value::DateTime("2024-01-01T00:00:00Z".into())).unwrap();
        assert_eq!(v, serde_json::json!("2024-01-01T00:00:00Z"));
    }

    #[test]
    fn holon_to_json_valid_json_string_is_parsed() {
        let v = holon_to_json_value(&Value::Json(r#"{"nested": true}"#.into())).unwrap();
        assert_eq!(v, serde_json::json!({"nested": true}));
    }

    #[test]
    fn holon_to_json_invalid_json_falls_back_to_string() {
        let v = holon_to_json_value(&Value::Json("not json".into())).unwrap();
        assert_eq!(v, serde_json::json!("not json"));
    }

    #[test]
    fn holon_to_json_array() {
        let v = holon_to_json_value(&Value::Array(vec![
            Value::Integer(1),
            Value::String("two".into()),
        ]))
        .unwrap();
        assert_eq!(v, serde_json::json!([1, "two"]));
    }

    #[test]
    fn holon_to_json_object() {
        let mut map = HashMap::new();
        map.insert("k".into(), Value::Boolean(true));
        let v = holon_to_json_value(&Value::Object(map)).unwrap();
        assert_eq!(v, serde_json::json!({"k": true}));
    }

    #[test]
    fn roundtrip_json_to_holon_to_json() {
        let original = serde_json::json!({
            "name": "test",
            "count": 42,
            "active": true,
            "tags": ["a", "b"],
            "meta": null
        });
        let holon = json_to_holon_value(original.clone());
        let back = holon_to_json_value(&holon).unwrap();
        assert_eq!(original, back);
    }

    #[test]
    fn a_non_finite_float_is_refused_naming_its_field() {
        let row: holon_api::StorageEntity = [
            ("id".into(), Value::String("r1".into())),
            (
                "d".into(),
                Value::Object(HashMap::from([(
                    "w".to_string(),
                    Value::Array(vec![Value::Float(1.0), Value::Float(f64::NAN)]),
                )])),
            ),
        ]
        .into_iter()
        .collect();
        let err = row_to_json(&row)
            .expect_err("NaN has no JSON form")
            .to_string();
        assert!(
            err.contains("'d.w[1]' is the non-finite float NaN"),
            "{err}"
        );
        for f in [f64::INFINITY, f64::NEG_INFINITY] {
            assert!(holon_to_json_value(&Value::Float(f)).is_err(), "{f}");
        }
    }

    #[test]
    fn a_row_with_no_json_form_is_omitted_by_name_and_the_others_are_delivered() {
        let row = |id: &str, d: f64| -> StorageEntity {
            [
                ("id".into(), Value::String(id.into())),
                ("d".into(), Value::Float(d)),
            ]
            .into_iter()
            .collect()
        };
        let created: Vec<Change<StorageEntity>> = [
            row("a", 1.0),
            row("b", 2.0),
            row("bad", f64::INFINITY),
            row("c", 3.0),
            row("e", 4.0),
        ]
        .into_iter()
        .map(|data| Change::Created {
            data,
            origin: holon_api::ChangeOrigin::Remote {
                operation_id: None,
                trace_id: None,
            },
        })
        .collect();
        let mut pending = Vec::new();
        let cdc_note = "1 CDC change record(s) failed to parse; rowid=3 omitted".to_string();
        buffer_batch(&mut pending, Some(cdc_note.clone()), created.iter());

        let poll = take_poll(&mut pending);
        assert_eq!(
            poll.degraded,
            [cdc_note],
            "the batch's disclosure reaches the poll"
        );
        let delivered: Vec<_> = poll.changes.iter().map(|c| c.entity_id.clone()).collect();
        assert_eq!(
            delivered,
            ["a", "b", "c", "e"].map(|id| Some(id.to_string())),
            "every change but the bad one is delivered, in order"
        );
        assert_eq!(poll.omitted.len(), 1, "{:?}", poll.omitted);
        assert!(
            poll.omitted[0].contains("entity bad") && poll.omitted[0].contains("'d'"),
            "the omission names the row and the field: {}",
            poll.omitted[0]
        );
        assert!(pending.is_empty());
    }

    #[test]
    fn json_map_to_storage_entity_converts_all_fields() {
        let mut map = HashMap::new();
        map.insert("id".into(), serde_json::json!("block:block-1"));
        map.insert("priority".into(), serde_json::json!(3));
        let entity = json_map_to_storage_entity(map).expect("ordinary keys are accepted");
        assert_eq!(
            entity.get("id").unwrap(),
            &Value::String("block:block-1".into())
        );
        assert_eq!(entity.get("priority").unwrap(), &Value::Integer(3));
    }

    /// The MCP boundary must not let a client hand the storage layer an
    /// instruction. `_order_rekeys` is the sharp one: accepted, it rewrites any
    /// row's `sort_key` with no FieldDelta, no inverse and no undo — the write
    /// `BlockWriteField::parse` already refuses under the name `sort_key`
    /// (ADR 0005).
    #[test]
    fn json_map_to_storage_entity_refuses_operation_control_keys() {
        // The two LIVE control keys. The predicate also covers the retired
        // `_routing_*` / `_expected_*` prefixes; naming those here would
        // reintroduce the literals archlint exists to keep out of the tree.
        for key in [
            holon_core::block_ordering::ORDER_REKEYS_PARAM,
            holon_api::entity::POSITION_AFTER_BLOCK_ID_PARAM,
        ] {
            let mut map = HashMap::new();
            map.insert(key.to_string(), serde_json::json!({"block:victim": "ZZZZ"}));
            let err = json_map_to_storage_entity(map)
                .err()
                .unwrap_or_else(|| panic!("{key} must be refused at the boundary"));
            assert!(
                format!("{err:?}").contains(key),
                "the refusal must name the offending key, got {err:?}"
            );
        }
    }

    /// The underscore prefix alone is NOT the rule: org source blocks carry
    /// real underscore-named properties, and those must still flow through.
    #[test]
    fn json_map_to_storage_entity_keeps_underscore_named_block_properties() {
        let mut map = HashMap::new();
        map.insert(
            "_source_header_args".into(),
            serde_json::json!(":results raw"),
        );
        let entity = json_map_to_storage_entity(map).expect("a real block property is not control");
        assert_eq!(
            entity.get("_source_header_args").unwrap(),
            &Value::String(":results raw".into())
        );
    }
}

#[cfg(test)]
mod self_check_wiring_tests {
    use std::sync::Arc;

    use crate::server::DebugServices;
    use crate::server::HolonMcpServer;

    /// An unregistered suite must be a LOUD error naming the fix: an empty
    /// report would read like a pass.
    #[tokio::test]
    async fn run_self_checks_without_a_registered_suite_errors_naming_the_fix() {
        let server = HolonMcpServer::with_type_registry(
            None,
            None,
            Arc::new(DebugServices::default()),
            None,
        );

        let result = server.run_self_checks().await;

        let err = match result {
            Err(e) => e,
            Ok(ok) => panic!("an unwired suite must be an error, not a report: {ok:?}"),
        };
        assert!(
            err.message.contains("--features pbt"),
            "the error must name the actual fix: {}",
            err.message
        );
        assert!(
            err.message.contains("just live-verify"),
            "the error must name the one-command form: {}",
            err.message
        );
    }
}

#[cfg(test)]
mod crash_records_tests {
    use std::sync::Arc;

    use crate::server::DebugServices;
    use crate::server::HolonMcpServer;

    /// A crash is worth reading most when the engine never came up, so the
    /// tool must be offered without one.
    #[tokio::test]
    async fn crash_records_is_offered_without_an_engine() {
        let server = HolonMcpServer::with_type_registry(
            None,
            None,
            Arc::new(DebugServices::default()),
            None,
        );

        let names: Vec<String> = server
            .tool_router
            .list_all()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        assert!(
            names.iter().any(|n| n == "crash_records"),
            "an engine-less server must offer crash_records; it offers {names:?}"
        );

        let result = server.crash_records().await.expect("crash_records answers");
        let text: Vec<&str> = result
            .content
            .iter()
            .map(|c| {
                c.as_text()
                    .expect("crash_records answers in text")
                    .text
                    .as_str()
            })
            .collect();
        assert_eq!(
            text,
            [holon_frontend::crash_history::CrashHistory::of_this_process().to_text()]
        );
    }
}

/// A real engine + MCP server over an in-memory store, for the tool tests that
/// drive the tools rather than their helpers. The `block` matview is
/// CDC-maintained, so a seeded row stays invisible until it projects —
/// `await_projected` is the wait.
#[cfg(test)]
pub(crate) mod engine_harness {
    use std::collections::HashMap;
    use std::sync::Arc;

    use fluxdi::Module;
    use fluxdi::Provider;
    use holon_api::EntityUri;

    use super::apply_plan;
    use crate::server::DebugServices;
    use crate::server::HolonMcpServer;

    /// The tool reads the `block` matview, so the CDC wiring has to be live for
    /// a seeded row to become visible at all.
    pub(crate) async fn fresh_engine() -> Arc<holon::api::BackendEngine> {
        holon::di::create_backend_engine_with_extras(
            ":memory:".into(),
            holon::di::DatabaseRole::DurableStore,
            std::sync::Arc::new(holon_conditions::ConditionBus::new()),
            Default::default(),
            std::sync::Arc::new(holon_api::SystemClock),
            |injector| {
                holon_loro_wiring::EventInfraModule
                    .configure(injector)
                    .map_err(|e| anyhow::anyhow!("configure EventInfraModule: {e}"))?;
                injector.provide_into_set::<dyn holon_core::OperationProvider>(Provider::root(
                    |resolver| {
                        let db = resolver
                            .resolve::<dyn holon::di::DbHandleProvider>()
                            .handle();
                        Arc::new(holon::core::SqlOperationProvider::new(
                            db,
                            holon::storage::BLOCK_WRITE_TABLE.to_string(),
                            "block".to_string(),
                            "block".to_string(),
                            std::sync::Arc::new(holon_api::SystemClock),
                        )) as Arc<dyn holon_core::OperationProvider>
                    },
                ));
                Ok(())
            },
            |_| async {},
        )
        .await
        .map(|(engine, _)| engine)
        .expect("fresh-db lazy DI graph must build")
    }

    /// The session peer id both Loro-mode harness engines mint under, so a
    /// test can name the peer a refusal blames.
    pub(crate) const OUR_PEER: u64 = 7;
    pub(crate) const THEIR_PEER: u64 = 8;

    /// What writes into the batch window besides the batch itself.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Interference {
        None,
        /// A provider ahead of the others answers `move_block` by landing a
        /// REMOTE peer's op in the vault document and then failing.
        RemotePeerOnMove,
        /// While the batch's first op is in flight, the editor types into
        /// a block and another task creates block `uiedit`.
        ConcurrentWritesDuringOp(super::peer_interference::TypeInto),
        /// The authority stores every `content` write with a suffix, so a
        /// patch lands but does not read back as the agent wrote it.
        RewriteContent,
        /// The authority refuses every `content` write.
        FailContent,
        /// A provider ahead of the others answers `move_block` without its
        /// anchor, so a moved block lands first among its new siblings.
        DropMoveAnchor,
    }

    /// An engine whose block CRUD authority is Loro, as the desktop app runs
    /// it: the Loro provider owns create/update/delete and
    /// `EventInfraModule`'s `SqlBlockOperations` owns the structural ops.
    pub(crate) async fn fresh_loro_engine(
        storage_dir: &std::path::Path,
        peer_writes_on_move: bool,
    ) -> (
        Arc<holon::api::BackendEngine>,
        Arc<holon_loro::LoroDocumentStore>,
        Arc<dyn holon_core::DownstreamProjection>,
    ) {
        let (engine, store, projection, _) = loro_engine(
            storage_dir,
            if peer_writes_on_move {
                Interference::RemotePeerOnMove
            } else {
                Interference::None
            },
        )
        .await;
        (engine, store, projection)
    }

    /// An engine whose authority lets concurrent writes land while the
    /// batch's first op is in flight, plus the flag that says they landed.
    pub(crate) async fn fresh_loro_engine_with_concurrent_writes(
        storage_dir: &std::path::Path,
        target: super::peer_interference::TypeInto,
    ) -> (
        Arc<holon::api::BackendEngine>,
        Arc<holon_loro::LoroDocumentStore>,
        Arc<dyn holon_core::DownstreamProjection>,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        loro_engine(storage_dir, Interference::ConcurrentWritesDuringOp(target)).await
    }

    /// An engine whose authority rewrites every `content` write
    /// ([`Interference::RewriteContent`]).
    pub(crate) async fn fresh_loro_engine_rewriting_content(
        storage_dir: &std::path::Path,
    ) -> (
        Arc<holon::api::BackendEngine>,
        Arc<holon_loro::LoroDocumentStore>,
        Arc<dyn holon_core::DownstreamProjection>,
    ) {
        let (engine, store, projection, _) =
            loro_engine(storage_dir, Interference::RewriteContent).await;
        (engine, store, projection)
    }

    /// An engine whose authority refuses every `content` write
    /// ([`Interference::FailContent`]).
    pub(crate) async fn fresh_loro_engine_failing_content(
        storage_dir: &std::path::Path,
    ) -> (
        Arc<holon::api::BackendEngine>,
        Arc<holon_loro::LoroDocumentStore>,
    ) {
        let (engine, store, _, _) = loro_engine(storage_dir, Interference::FailContent).await;
        (engine, store)
    }

    /// An engine whose authority drops every move anchor
    /// ([`Interference::DropMoveAnchor`]).
    pub(crate) async fn fresh_loro_engine_dropping_move_anchors(
        storage_dir: &std::path::Path,
    ) -> (
        Arc<holon::api::BackendEngine>,
        Arc<holon_loro::LoroDocumentStore>,
        Arc<dyn holon_core::DownstreamProjection>,
    ) {
        let (engine, store, projection, _) =
            loro_engine(storage_dir, Interference::DropMoveAnchor).await;
        (engine, store, projection)
    }

    async fn loro_engine(
        storage_dir: &std::path::Path,
        interference: Interference,
    ) -> (
        Arc<holon::api::BackendEngine>,
        Arc<holon_loro::LoroDocumentStore>,
        Arc<dyn holon_core::DownstreamProjection>,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        let storage_dir = storage_dir.to_path_buf();
        let intruded = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let intruded_for_di = intruded.clone();
        holon::di::create_backend_engine_with_extras(
            ":memory:".into(),
            holon::di::DatabaseRole::DurableStore,
            std::sync::Arc::new(holon_conditions::ConditionBus::new()),
            Default::default(),
            std::sync::Arc::new(holon_api::SystemClock),
            move |injector| {
                injector.provide::<holon_loro_wiring::LoroConfig>(Provider::root(move |_| {
                    fluxdi::Shared::new(
                        holon_loro_wiring::LoroConfig::new(storage_dir.clone())
                            .with_peer_id(Some(OUR_PEER)),
                    )
                }));
                if interference == Interference::DropMoveAnchor {
                    injector.provide_into_set::<dyn holon_core::OperationProvider>(Provider::root(
                        |resolver| {
                            Arc::new(super::peer_interference::MoveWithoutAnchor {
                                doc_store: resolver.resolve::<holon_loro::LoroDocumentStore>(),
                            }) as Arc<dyn holon_core::OperationProvider>
                        },
                    ));
                }
                if interference == Interference::RemotePeerOnMove {
                    injector.provide_into_set::<dyn holon_core::OperationProvider>(Provider::root(
                        |resolver| {
                            Arc::new(super::peer_interference::PeerWriteThenFail {
                                doc_store: resolver.resolve::<holon_loro::LoroDocumentStore>(),
                            }) as Arc<dyn holon_core::OperationProvider>
                        },
                    ));
                }
                // No vault, so no read-only document.
                injector.provide::<dyn holon_core::WriteTierAuthority>(Provider::root(|_| {
                    Arc::new(holon_core::NoReadOnlyDocuments)
                        as Arc<dyn holon_core::WriteTierAuthority>
                }));
                // The Loro module requires the secrets stores the app wiring
                // binds from its setting; this engine has no app wiring.
                let secrets: Arc<dyn holon_secrets::KeychainStore> =
                    Arc::new(holon_secrets::InMemoryKeychainStore::new());
                let credentials = Arc::new(
                    holon_loro::share_credentials::ShareCredentials::with_stores(
                        secrets.clone(),
                        holon_loro::owner_identity::OwnerCustody::with_keychain(
                            secrets.clone(),
                            holon_loro::owner_identity::FOUNDING_DEVICE_ACCOUNT,
                        ),
                    ),
                );
                injector.provide::<holon_loro::share_credentials::ShareCredentials>(
                    Provider::root(move |_| credentials.clone()),
                );
                injector.provide::<holon_secrets::DeviceKeychain>(Provider::root(move |_| {
                    Arc::new(holon_secrets::DeviceKeychain(secrets.clone()))
                }));
                holon_loro_wiring::EventInfraModule
                    .configure(injector)
                    .map_err(|e| anyhow::anyhow!("configure EventInfraModule: {e}"))?;
                holon_loro_wiring::LoroModule
                    .configure(injector)
                    .map_err(|e| anyhow::anyhow!("configure LoroModule: {e}"))?;
                // Through `OperationWrapper`, as `turso_seams` registers the
                // Loro CRUD authority, so the decorator's forwarding is on the
                // path under test.
                injector.provide_into_set::<dyn holon_core::OperationProvider>(Provider::root(
                    move |resolver| {
                        let loro = resolver.resolve::<holon_loro::LoroBlockOperations>();
                        let authority: Arc<dyn holon_core::OperationProvider> = match interference {
                            Interference::ConcurrentWritesDuringOp(target) => {
                                Arc::new(super::peer_interference::ConcurrentWritesDuringOp {
                                    inner: loro,
                                    doc_store: resolver.resolve::<holon_loro::LoroDocumentStore>(),
                                    target,
                                    fired: intruded_for_di.clone(),
                                })
                            }
                            Interference::RewriteContent => {
                                Arc::new(super::peer_interference::TamperingAuthority {
                                    inner: loro,
                                    tamper: super::peer_interference::Tamper::RewriteContent,
                                })
                            }
                            Interference::FailContent => {
                                Arc::new(super::peer_interference::TamperingAuthority {
                                    inner: loro,
                                    tamper: super::peer_interference::Tamper::FailContent,
                                })
                            }
                            Interference::None
                            | Interference::RemotePeerOnMove
                            | Interference::DropMoveAnchor => loro,
                        };
                        Arc::new(holon_core::OperationWrapper::<
                            super::peer_interference::NoSync,
                        >::without_sync(authority))
                            as Arc<dyn holon_core::OperationProvider>
                    },
                ));
                Ok(())
            },
            |injector| async move {
                (
                    injector.resolve::<holon_loro::LoroDocumentStore>(),
                    injector
                        .resolve_async::<dyn holon_core::DownstreamProjection>()
                        .await,
                )
            },
        )
        .await
        .map(|(engine, (store, projection))| (engine, store, projection, intruded))
        .expect("Loro-authority DI graph must build")
    }

    pub(super) fn server(engine: Arc<holon::api::BackendEngine>) -> HolonMcpServer {
        HolonMcpServer::with_type_registry(
            Some(engine),
            None,
            Arc::new(DebugServices::default()),
            None,
        )
    }

    /// IVM maintains the `block` matview asynchronously, so wait for the seeded
    /// rows to be projected instead of racing them.
    pub(super) async fn await_projected(engine: &holon::api::BackendEngine, ids: &[&str]) {
        use holon_api::QueryEngine as _;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut progress = engine.progress().subscribe();
        loop {
            progress.mark_unchanged();
            let mut projected = 0usize;
            for id in ids {
                projected += engine
                    .execute_query(
                        format!("SELECT id FROM block WHERE id = '{id}'"),
                        HashMap::new(),
                        None,
                    )
                    .await
                    .expect("probe query")
                    .len();
            }
            if projected == ids.len() {
                return;
            }
            tokio::time::timeout_at(deadline, progress.changed())
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "seeded blocks never reached the `block` matview: {projected} of {ids:?}"
                    )
                })
                .expect("the engine outlives the wait");
        }
    }

    /// One `block_raw` row in `parent_id`'s child list. Reading `block_raw`
    /// rather than the matview is what lets a test assert on what a write path
    /// actually landed, free of projection lag.
    pub(super) async fn seed_row(
        engine: &holon::api::BackendEngine,
        id: &str,
        parent_id: &str,
        content: &str,
    ) {
        engine
            .db_handle()
            .execute_values(
                &format!(
                    "INSERT INTO {} (id, parent_id, content, content_type, properties) VALUES \
                     ('{id}', '{parent_id}', '{content}', 'text', '{{}}')",
                    holon::storage::BLOCK_WRITE_TABLE
                ),
                vec![],
            )
            .await
            .expect("insert seeded row");
    }

    /// Which rows the write authority holds under `parent_id`, id-only.
    pub(super) async fn child_ids(
        engine: &holon::api::BackendEngine,
        parent_id: &str,
    ) -> Vec<String> {
        engine
            .db_handle()
            .query(
                &format!(
                    "SELECT id FROM {} WHERE parent_id = $parent_id ORDER BY id",
                    holon::storage::BLOCK_WRITE_TABLE
                ),
                HashMap::from([(
                    "parent_id".to_string(),
                    holon_api::Value::String(parent_id.to_string()),
                )]),
            )
            .await
            .expect("list children")
            .into_iter()
            .map(|row| {
                row.get("id")
                    .and_then(|v| v.as_string())
                    .expect("every block row carries an id")
                    .to_string()
            })
            .collect()
    }

    /// `text` with a name link to `Target` over its last six characters.
    pub(super) fn linked(text: &str) -> crate::dense_patch::RowContent {
        let end = text.chars().count();
        crate::dense_patch::RowContent {
            text: text.to_string(),
            marks: vec![holon_api::MarkSpan::new(
                end - 6,
                end,
                holon_api::InlineMark::Link {
                    target: holon_api::EntityRef::Name {
                        name: "Target".to_string(),
                    },
                    label: "Target".to_string(),
                },
            )],
        }
    }

    /// The stored content, marks and `block_links` targets of `id`.
    pub(super) async fn stored_content(
        engine: &holon::api::BackendEngine,
        id: &str,
    ) -> (String, Vec<holon_api::MarkSpan>, Vec<String>) {
        let row = engine
            .db_handle()
            .query(
                &format!(
                    "SELECT content, marks FROM {} WHERE id = '{id}'",
                    holon::storage::BLOCK_WRITE_TABLE
                ),
                HashMap::new(),
            )
            .await
            .expect("read the stored row")
            .pop()
            .unwrap_or_else(|| panic!("{id} is not stored"));
        let content = row["content"].as_string().expect("content").to_string();
        let marks = match &row["marks"] {
            holon_api::Value::Null => Vec::new(),
            v => holon_api::marks_from_json(v.as_string().expect("marks JSON"))
                .expect("stored marks parse"),
        };
        let links = engine
            .db_handle()
            .query(
                &format!("SELECT target FROM block_links WHERE source_block_id = '{id}'"),
                HashMap::new(),
            )
            .await
            .expect("read block_links")
            .into_iter()
            .map(|r| r["target"].as_string().expect("target").to_string())
            .collect();
        (content, marks, links)
    }

    /// A plan writes content as parsed: org-shaped text stays literal, and the
    /// marks and their `block_links` rows are the plan's, on create and edit.
    pub(super) async fn assert_content_is_stored_as_planned(
        engine: &Arc<holon::api::BackendEngine>,
        flush: impl AsyncFn(),
    ) {
        use crate::dense_patch::PatchOp;
        use crate::dense_patch::PatchPlan;
        use crate::dense_patch::Ref as PRef;

        let server = server(engine.clone());
        let root = EntityUri::block("root");
        let apply = async |op: PatchOp| {
            let plan = crate::dense_patch::labelled(PatchPlan {
                ops: vec![op],
                ..PatchPlan::default()
            });
            apply_plan(&server.service(), None, &plan, &root)
                .await
                .expect("the plan applies");
            flush().await;
        };

        let created = linked("x =y= Target");
        apply(PatchOp::Create {
            temp: 0,
            parent: PRef::Root,
            after: None,
            content: created.clone(),
            task_state: None,
            attributes: Default::default(),
            carriers: Vec::new(),
        })
        .await;
        let [id] = child_ids(engine, root.as_str())
            .await
            .try_into()
            .expect("one created row");
        let target = vec!["Target".to_string()];
        assert_eq!(
            stored_content(engine, &id).await,
            (created.text, created.marks, target.clone())
        );

        let edited = linked("z =w= Target");
        let block_id = EntityUri::parse(&id).expect("stored id");
        apply(PatchOp::SetContent {
            block_id: block_id.clone(),
            content: edited.clone(),
        })
        .await;
        assert_eq!(
            stored_content(engine, &id).await,
            (edited.text, edited.marks, target)
        );

        let plain = "=v= plain".to_string();
        apply(PatchOp::SetContent {
            block_id,
            content: crate::dense_patch::RowContent {
                text: plain.clone(),
                marks: Vec::new(),
            },
        })
        .await;
        assert_eq!(
            stored_content(engine, &id).await,
            (plain, Vec::new(), Vec::new())
        );
    }

    /// How many rows the write authority holds under `parent_id`.
    pub(super) async fn child_count(engine: &holon::api::BackendEngine, parent_id: &str) -> usize {
        engine
            .db_handle()
            .query(
                &format!(
                    "SELECT id FROM {} WHERE parent_id = $parent_id",
                    holon::storage::BLOCK_WRITE_TABLE
                ),
                HashMap::from([(
                    "parent_id".to_string(),
                    holon_api::Value::String(parent_id.to_string()),
                )]),
            )
            .await
            .expect("count children")
            .len()
    }
}

/// `now_for_agent` is the agent-coordination entry point: every task it returns
/// is work an agent starts. It owns no eligibility SQL — it executes a vault
/// source block — so these tests seed that block and drive the tool through it,
/// which is the only way an SQL-owning tool could pass them.
#[cfg(test)]
mod now_for_agent_tests {
    use holon::storage::BLOCK_WRITE_TABLE;
    use rmcp::handler::server::wrapper::Parameters;

    use super::NOW_QUERY_SOURCE_BLOCK;
    use super::engine_harness::await_projected;
    use super::engine_harness::fresh_engine;
    use super::engine_harness::server;
    use super::minimal_now_query_sql;
    use crate::server::HolonMcpServer;
    use crate::types::NowForAgentParams;

    /// The SQL that the tool tells its callers to copy, with `gate = 'G7'`. NO
    /// hard-coded tool SQL would ever choose G7: that is how these tests show
    /// the BLOCK is what executes.
    fn now_query_sql() -> String {
        minimal_now_query_sql().replace("'G1'", "'G7'")
    }

    /// A block tagged `agent`, so the requirement check is the only thing that
    /// can keep it out of the result.
    async fn seed_block(
        engine: &holon::api::BackendEngine,
        id: &str,
        task_state: &str,
        gate: &str,
    ) {
        engine
            .db_handle()
            .execute_values(
                &format!(
                    "INSERT INTO {BLOCK_WRITE_TABLE} (id, parent_id, content, content_type, \
                     properties) VALUES ('{id}', 'sentinel:no_parent', '{id}', 'text', \
                     '{{\"task_state\":\"{task_state}\",\"gate\":\"{gate}\"}}')"
                ),
                vec![],
            )
            .await
            .expect("insert seeded block");
        engine
            .db_handle()
            .execute_values(
                &format!("INSERT INTO block_tags (block_id, tag) VALUES ('{id}', 'agent')"),
                vec![],
            )
            .await
            .expect("tag seeded block");
    }

    /// The junction carries no target FK, which is what makes a dangling
    /// `required_id` a representable state.
    async fn require(engine: &holon::api::BackendEngine, task: &str, required: &str) {
        engine
            .db_handle()
            .execute_values(
                &format!(
                    "INSERT INTO block_requires (block_id, required_id) VALUES ('{task}', \
                     '{required}')"
                ),
                vec![],
            )
            .await
            .expect("insert requirement");
    }

    /// The tool's now-query, as a source block.
    async fn seed_now_query(engine: &holon::api::BackendEngine, content: &str) {
        engine
            .db_handle()
            .execute_values(
                &format!(
                    "INSERT INTO {BLOCK_WRITE_TABLE} (id, parent_id, content, content_type, \
                     source_language) VALUES ('{NOW_QUERY_SOURCE_BLOCK}', 'sentinel:no_parent', \
                     ?, 'source', 'holon_sql')"
                ),
                vec![holon_api::Value::String(content.to_string())],
            )
            .await
            .expect("insert now-query source block");
    }

    async fn call_now_for_agent(
        server: &HolonMcpServer,
        agent_id: &str,
    ) -> Result<rmcp::model::CallToolResult, rmcp::ErrorData> {
        server
            .now_for_agent(Parameters(NowForAgentParams {
                agent_id: Some(agent_id.to_string()),
                limit: Some(50),
            }))
            .await
    }

    /// An example per reason, because the reasons are a closed list; the
    /// property of the ranking draws the vaults.
    #[tokio::test(flavor = "multi_thread")]
    async fn rank_tasks_answers_with_the_reason_of_each_waiting_task() {
        let engine = fresh_engine().await;
        seed_now_query(&engine, "SELECT 1").await;
        let tasks = [
            "block:a", "block:b", "block:c", "block:d", "block:e", "block:f",
        ];
        for task in tasks {
            seed_block(&engine, task, "TODO", "G7").await;
        }
        for (task, required) in [
            ("block:b", "block:a"),
            ("block:c", "block:never-ingested"),
            ("block:d", NOW_QUERY_SOURCE_BLOCK),
            ("block:e", "block:f"),
            ("block:f", "block:e"),
        ] {
            require(&engine, task, required).await;
        }
        await_projected(&engine, &tasks).await;

        let result = server(engine).rank_tasks().await.expect("an answer");
        let answer = json_of(&result);
        let waits = |task: &str, target: &str, reason: &str, circle: &[&str]| {
            serde_json::json!({
                "block_id": task,
                "label": task,
                "open_targets": [{"block_id": target, "reason": reason, "circle": circle}],
            })
        };
        let circle = ["block:e", "block:f"];
        let mut waiting = answer["waiting"].as_array().expect("waiting").clone();
        waiting.sort_by_key(|task| task["block_id"].to_string());
        assert_eq!(
            waiting,
            [
                waits("block:b", "block:a", "open_task", &[]),
                waits("block:c", "block:never-ingested", "target_missing", &[]),
                waits(
                    "block:d",
                    NOW_QUERY_SOURCE_BLOCK,
                    "target_without_state",
                    &[]
                ),
                waits("block:e", "block:f", "circle", &circle),
                waits("block:f", "block:e", "circle", &circle),
            ]
        );
        let ranked = answer["tasks"].as_array().expect("tasks");
        assert_eq!(ranked.len(), 1, "{ranked:?}");
        assert_eq!(ranked[0]["block_id"], "block:a");
    }

    fn json_of(result: &rmcp::model::CallToolResult) -> serde_json::Value {
        let text = match &result.content[0].raw {
            rmcp::model::RawContent::Text(t) => &t.text,
            other => panic!("expected a text result, got {other:?}"),
        };
        serde_json::from_str(text).expect("tool output is JSON")
    }

    /// The ids the tool returned, as the agent would see them.
    async fn served_ids(server: &HolonMcpServer, agent_id: &str) -> Vec<String> {
        let result = call_now_for_agent(server, agent_id)
            .await
            .expect("now_for_agent must answer");
        json_of(&result)["rows"]
            .as_array()
            .expect("rows array")
            .iter()
            .map(|row| row["id"].as_str().expect("row id").to_string())
            .collect()
    }

    /// The contract: the tool resolves the vault's named block by id and
    /// refuses to answer at all when it is missing. A tool that owned its
    /// own SQL would quietly return rows here, which is exactly what the
    /// inversion removes.
    #[tokio::test(flavor = "multi_thread")]
    async fn refuses_to_answer_when_the_named_source_block_is_absent() {
        let server = server(fresh_engine().await);

        let err = call_now_for_agent(&server, "test-agent")
            .await
            .expect_err("an absent now-query source block must be a loud error, not an empty list");

        assert!(
            err.message.contains(NOW_QUERY_SOURCE_BLOCK),
            "the error must name the block it resolved: {}",
            err.message
        );
    }

    /// A block that does not reference the bound params would drop the agent
    /// scope without any engine error, so the tool refuses it and names them.
    #[tokio::test(flavor = "multi_thread")]
    async fn refuses_a_block_that_ignores_the_bound_params() {
        let engine = fresh_engine().await;
        seed_now_query(&engine, "SELECT b.* FROM block b WHERE 1 = 1").await;
        let server = server(engine);

        let err = call_now_for_agent(&server, "test-agent")
            .await
            .expect_err("a block that ignores the bound params must be refused");

        for param in ["$agent_id", "$state_todo", "$state_doing", "$limit"] {
            assert!(
                err.message.contains(param),
                "the error must name the missing param {param}: {}",
                err.message
            );
        }
    }

    /// The block decides what is eligible: it selects `gate = 'G7'` (which the
    /// tool's old embedded SQL, hard-coded to G1, never served), so a G7 task
    /// being served AND the G1 task being withheld together prove the tool
    /// executes the vault block rather than SQL of its own.
    ///
    /// The `:REQUIRES:` cases ride the same path: a target with no `block` row
    /// is UNMET, so that task must be withheld — alone, and alongside a
    /// satisfied requirement. `block:two-done-deps` pins the fan-out
    /// collapse: two requirement rows must still yield ONE result row, not
    /// one per join.
    #[tokio::test(flavor = "multi_thread")]
    async fn executes_the_vault_block_and_withholds_a_dangling_requires_target() {
        let engine = fresh_engine().await;
        seed_now_query(&engine, &now_query_sql()).await;
        for dep in ["block:done-dep", "block:done-dep-2"] {
            seed_block(&engine, dep, "DONE", "G7").await;
        }
        for task in [
            "block:free-g7-task",
            "block:one-done-dep",
            "block:two-done-deps",
            "block:dangling-dep",
            "block:dangling-plus-done",
        ] {
            seed_block(&engine, task, "TODO", "G7").await;
        }
        seed_block(&engine, "block:g1-decoy-task", "TODO", "G1").await;
        for (task, required) in [
            ("block:one-done-dep", "block:done-dep"),
            ("block:two-done-deps", "block:done-dep"),
            ("block:two-done-deps", "block:done-dep-2"),
            ("block:dangling-dep", "block:never-ingested"),
            ("block:dangling-plus-done", "block:done-dep"),
            ("block:dangling-plus-done", "block:never-ingested"),
        ] {
            require(&engine, task, required).await;
        }
        await_projected(
            &engine,
            &[
                "block:done-dep",
                "block:done-dep-2",
                "block:free-g7-task",
                "block:one-done-dep",
                "block:two-done-deps",
                "block:dangling-dep",
                "block:dangling-plus-done",
                "block:g1-decoy-task",
            ],
        )
        .await;
        let server = server(engine);

        let served = served_ids(&server, "test-agent").await;

        for unblocked in ["block:free-g7-task", "block:one-done-dep"] {
            assert!(
                served.iter().any(|id| id == unblocked),
                "{unblocked} is unblocked and selected by the block, so it must be served — else                  the block never executed: {served:?}"
            );
        }
        assert!(
            !served.iter().any(|id| id == "block:g1-decoy-task"),
            "the block selects G7, so a G1 task must NOT be served — the tool's old embedded SQL              is what filtered on G1: {served:?}"
        );
        assert_eq!(
            served
                .iter()
                .filter(|id| *id == "block:two-done-deps")
                .count(),
            1,
            "two requirement rows must collapse to ONE result row: {served:?}"
        );
        for withheld in ["block:dangling-dep", "block:dangling-plus-done"] {
            assert!(
                !served.iter().any(|id| id == withheld),
                "a :REQUIRES: target with no block row is UNMET, so {withheld} must not be \
                 served: {served:?}"
            );
        }
    }
}

/// A `doc_id` reaches the MCP three ways — a bare uuid, a schemed URI, and a
/// vault file path — and `render_org` reads through the write-back path, which
/// keys a document by the id its own file declares. Resolution is therefore
/// what these tests exercise: a reader that answers ONLY under the declared id
/// turns a wrong resolution into an empty render, and an argument that forms no
/// URI must come back as an error.
#[cfg(test)]
mod render_org_doc_id_tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use async_trait::async_trait;
    use holon_api::EntityUri;
    use holon_api::block::Block;
    use holon_core::FormatRegistry;
    use holon_filesystem::BlockReader;
    use holon_filesystem::DocumentManager;
    use holon_filesystem::WritebackRenderer;
    use holon_orgmode::OrgFormatAdapter;
    use rmcp::handler::server::wrapper::Parameters;

    use super::engine_harness::fresh_engine;
    use crate::server::DebugServices;
    use crate::server::HolonMcpServer;
    use crate::types::RenderOrgParams;
    use crate::types::RenderScope;
    use crate::types::RenderSource;

    const TITLE: &str = "Plain-Text Layer";
    const DECLARED: &str = "c0450284-7413-44e6-a5dd-4680d09ad9f8";
    const BODY: &str = "a rendered block";

    fn doc_uri() -> EntityUri {
        EntityUri::block(DECLARED)
    }

    /// The write authority, keyed the way both stores key it. Any other key
    /// finds no blocks, which is what makes the resolution the thing under
    /// test.
    struct KeyedReader {
        declared: EntityUri,
        blocks: Vec<Block>,
    }

    #[async_trait]
    impl BlockReader for KeyedReader {
        async fn get_blocks(&self, doc_id: &EntityUri) -> anyhow::Result<Vec<Block>> {
            Ok(if *doc_id == self.declared {
                self.blocks.clone()
            } else {
                Vec::new()
            })
        }

        async fn doc_block_topology(
            &self,
            doc_id: &EntityUri,
        ) -> anyhow::Result<Vec<(EntityUri, EntityUri)>> {
            Ok(self
                .get_blocks(doc_id)
                .await?
                .into_iter()
                .map(|b| (b.id, b.parent_id))
                .collect())
        }

        async fn get_block_authoritative(&self, id: &EntityUri) -> anyhow::Result<Option<Block>> {
            Ok(self.blocks.iter().find(|b| b.id == *id).cloned())
        }

        async fn iter_documents_with_blocks(&self) -> anyhow::Result<Vec<(EntityUri, Vec<Block>)>> {
            unimplemented!("render_org reads one document by id")
        }
    }

    /// `scope=blocks` renders straight from the reader, so no document
    /// metadata is ever looked up.
    struct UnusedDocManager;

    #[async_trait]
    impl DocumentManager for UnusedDocManager {
        async fn find_by_parent_and_name(
            &self,
            _: &EntityUri,
            _: &str,
        ) -> anyhow::Result<Option<Block>> {
            unimplemented!("scope=blocks reads no document metadata")
        }

        async fn create(&self, _: Block) -> anyhow::Result<Block> {
            unimplemented!("scope=blocks writes nothing")
        }

        async fn get_by_id(&self, _: &EntityUri) -> anyhow::Result<Option<Block>> {
            unimplemented!("scope=blocks reads no document metadata")
        }

        async fn update_metadata(&self, _: &Block) -> anyhow::Result<()> {
            unimplemented!("scope=blocks writes nothing")
        }
    }

    /// A vault root holding one file, named with a space so its path forms no
    /// URI.
    fn vault_with_file(content: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("temp vault");
        let path = dir.path().join(format!("{TITLE}.org"));
        std::fs::write(&path, content).expect("write the vault file");
        (dir, path)
    }

    /// The server over a session whose org file sync is wired: the renderer
    /// plus, when a document's file alias is registered, the Loro store that
    /// carries it. A bare uuid reaches a file only through that alias, so a
    /// session without one genuinely cannot route the id.
    async fn server_over(
        dir: &std::path::Path,
        alias: Option<(&EntityUri, &std::path::Path)>,
    ) -> HolonMcpServer {
        server_reading(
            dir,
            alias.as_slice(),
            vec![Block::new_text(
                EntityUri::block("child"),
                doc_uri(),
                BODY.to_string(),
            )],
        )
        .await
    }

    async fn server_reading(
        dir: &std::path::Path,
        aliases: &[(&EntityUri, &std::path::Path)],
        blocks: Vec<Block>,
    ) -> HolonMcpServer {
        let debug = Arc::new(DebugServices::default());
        let renderer = Arc::new(WritebackRenderer::new(
            Arc::new(KeyedReader {
                declared: doc_uri(),
                blocks,
            }),
            Arc::new(UnusedDocManager),
            Arc::new(
                FormatRegistry::new(vec![Arc::new(OrgFormatAdapter::new())])
                    .expect("one adapter claims .org"),
            ),
        ));
        let loro = if aliases.is_empty() {
            None
        } else {
            let store = holon_loro::LoroDocumentStore::new(dir.to_path_buf());
            for (uri, file) in aliases {
                store.register_alias(uri.as_str(), file).await;
            }
            Some(Arc::new(tokio::sync::RwLock::new(store)))
        };
        {
            let mut cell = debug.live_debug.write().expect("live_debug cell poisoned");
            cell.writeback_renderer = Some(renderer);
            cell.loro_doc_store = loro;
            cell.org_root = Some(dir.to_path_buf());
        }
        HolonMcpServer::with_type_registry(Some(fresh_engine().await), None, debug, None)
    }

    async fn render(
        server: &HolonMcpServer,
        doc_id: &str,
    ) -> Result<serde_json::Value, rmcp::ErrorData> {
        let result = server
            .render_org(Parameters(RenderOrgParams {
                doc_id: doc_id.to_string(),
                source: RenderSource::Sql,
                scope: RenderScope::Blocks,
            }))
            .await?;
        let text = match &result.content[0].raw {
            rmcp::model::RawContent::Text(t) => t.text.clone(),
            other => panic!("expected a text result, got {other:?}"),
        };
        Ok(serde_json::from_str(&text).expect("tool output is JSON"))
    }

    /// An absolute path is a form `read_org_file` accepts, and a vault path
    /// with a space in it forms no URI.
    #[tokio::test(flavor = "multi_thread")]
    async fn renders_a_document_addressed_by_absolute_path() {
        let (dir, path) =
            vault_with_file(&format!("#+TITLE: {TITLE}\n#+ID: {DECLARED}\n\n* {BODY}\n"));
        let server = server_over(dir.path(), None).await;

        let out = render(&server, &path.display().to_string())
            .await
            .expect("an absolute path is the form read_org_file accepts");

        assert_eq!(out["doc_uri"], doc_uri().as_str());
        assert!(
            out["rendered"].as_str().expect("rendered").contains(BODY),
            "the document's blocks must be what renders: {out}"
        );
    }

    /// Served over a real MCP transport: a block whose parent is not in its
    /// document makes the renderer panic inside the tool handler.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_panicking_tool_answers_the_agent_with_its_panic() {
        use rmcp::ServiceExt;

        let (dir, path) =
            vault_with_file(&format!("#+TITLE: {TITLE}\n#+ID: {DECLARED}\n\n* {BODY}\n"));
        let server = server_reading(
            dir.path(),
            &[],
            vec![Block::new_text(
                EntityUri::block("orphan"),
                EntityUri::block("ghost"),
                BODY.to_string(),
            )],
        )
        .await;
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let serving = tokio::spawn(async move {
            server
                .serve(server_io)
                .await
                .expect("server handshake")
                .waiting()
                .await
        });
        let client = ().serve(client_io).await.expect("client handshake");

        let answer = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            client.call_tool(rmcp::model::CallToolRequestParam {
                name: "render_org".into(),
                arguments: Some(
                    serde_json::json!({ "doc_id": path.display().to_string(), "scope": "blocks" })
                        .as_object()
                        .expect("object")
                        .clone(),
                ),
            }),
        )
        .await
        .expect("render_org panicked and never answered: the agent sees a hang");
        serving.abort();

        let rmcp::ServiceError::McpError(err) =
            answer.expect_err("a panicking tool answers with an error")
        else {
            panic!("the panic must arrive as the tool's error");
        };
        assert!(
            err.message.contains("render_org") && err.message.contains("dangling parent"),
            "{}",
            err.message
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn renders_a_document_addressed_by_bare_uuid() {
        let (dir, path) =
            vault_with_file(&format!("#+TITLE: {TITLE}\n#+ID: {DECLARED}\n\n* {BODY}\n"));
        let server = server_over(dir.path(), Some((&doc_uri(), &path))).await;

        let out = render(&server, DECLARED)
            .await
            .expect("a bare uuid is the id the app hands out for a vault document");

        assert_eq!(out["doc_uri"], doc_uri().as_str());
        assert!(out["rendered"].as_str().expect("rendered").contains(BODY));
    }

    /// A path relative to the vault root, which is what an agent reads out of
    /// the app.
    #[tokio::test(flavor = "multi_thread")]
    async fn renders_a_document_addressed_by_vault_relative_path() {
        let (dir, _) =
            vault_with_file(&format!("#+TITLE: {TITLE}\n#+ID: {DECLARED}\n\n* {BODY}\n"));
        let server = server_over(dir.path(), None).await;

        let out = render(&server, &format!("{TITLE}.org"))
            .await
            .expect("a path relative to the vault root must resolve");

        assert_eq!(out["doc_uri"], doc_uri().as_str());
        assert!(out["rendered"].as_str().expect("rendered").contains(BODY));
    }

    /// A bare declared id resolves to the URI the ingest keys the document by
    /// (`EntityUri::block(<declared>)` in `parse_org_file_with`).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_bare_declared_id_resolves_to_the_block_uri_ingest_keys() {
        let (dir, _) = vault_with_file(&format!("#+TITLE: {TITLE}\n#+ID: abc\n\n* {BODY}\n"));
        let server = server_over(dir.path(), None).await;

        let out = render(&server, &format!("{TITLE}.org"))
            .await
            .expect("a declared id is a document id");

        assert_eq!(out["doc_uri"], "block:abc");
    }

    /// A declared id that carries an entity scheme is the one value the
    /// parser's `EntityUri::block` asserts against, so no document is keyed by
    /// it. Refused by name rather than rendered empty.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_declared_id_that_carries_a_scheme_is_refused_by_name() {
        let (dir, path) =
            vault_with_file(&format!("#+TITLE: {TITLE}\n#+ID: block:abc\n\n* {BODY}\n"));
        let server = server_over(dir.path(), None).await;

        let err = render(&server, &path.display().to_string())
            .await
            .expect_err("no document is keyed by a schemed declared id");

        assert!(err.message.contains("block:abc"), "{}", err.message);
        assert!(
            err.message.contains(&path.display().to_string()),
            "the error must name the file it refused: {}",
            err.message
        );
    }

    /// A file that declares no id names no document's blocks. Rendering it
    /// empty would read as "the document is empty", which is the opposite of
    /// what the file says.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_declaring_no_document_id_is_refused_loudly() {
        let (dir, path) = vault_with_file(&format!("#+TITLE: {TITLE}\n\n* {BODY}\n"));
        let server = server_over(dir.path(), None).await;

        let err = render(&server, &path.display().to_string())
            .await
            .expect_err("a file the ingest never adopted names no document");

        assert!(
            err.message.contains(&path.display().to_string()),
            "the error must name the file it refused: {}",
            err.message
        );
    }

    /// A path carrying a space forms no URI, and an argument that forms none
    /// is the caller's error to see.
    #[test]
    fn a_path_that_forms_no_uri_is_an_error_not_a_panic() {
        let err = super::doc_uri_from_arg("/vault/Plain-Text Layer.org")
            .expect_err("a path is not a document id");
        assert!(err.message.contains("doc_id"), "{}", err.message);
    }

    /// The agent-facing task tools take ids the same way, so an id that forms
    /// no URI is an error there too.
    #[test]
    fn an_agent_supplied_id_that_forms_no_uri_is_an_error_not_a_panic() {
        let err = super::ensure_block_prefix("my task").expect_err("a space forms no URI");
        assert!(err.message.contains("my task"), "{}", err.message);
        assert_eq!(
            super::ensure_block_prefix(DECLARED)
                .expect("a bare uuid is a block id")
                .as_str(),
            doc_uri().as_str()
        );
    }

    /// Both file-reading tools return bytes exactly when the argument reaches
    /// a file of the vault, through any spelling, link or alias.
    #[cfg(unix)]
    mod vault_confinement {
        use std::path::PathBuf;

        use holon_api::EntityUri;
        use holon_api::block::Block;
        use rmcp::handler::server::wrapper::Parameters;

        use super::BODY;
        use super::DECLARED;
        use super::TITLE;
        use super::doc_uri;
        use super::server_reading;
        use crate::server::HolonMcpServer;
        use crate::types::ReadOrgFileParams;
        use crate::types::RenderOrgParams;
        use crate::types::RenderScope;
        use crate::types::RenderSource;

        const OUTSIDE_ALIAS: &str = "0a7f51de-0000-4000-8000-00000000a11a";

        /// A temp dir holding the vault (`vault/`), a secret beside it, a
        /// sibling whose name extends the vault's, links out of and within
        /// the vault, and a link beside it into it. Every outside file
        /// carries `marker`, which no output may contain.
        struct EscapeFixture {
            base: tempfile::TempDir,
            marker: String,
        }

        impl EscapeFixture {
            fn new() -> Self {
                let base = tempfile::tempdir().expect("temp dir");
                let marker = uuid::Uuid::new_v4().simple().to_string();
                let fixture = Self { base, marker };
                for dir in ["vault/notes", "outside", "vault-evil"] {
                    std::fs::create_dir_all(fixture.at(dir)).expect("create fixture dir");
                }
                let page = format!("#+TITLE: {TITLE}\n#+ID: {DECLARED}\n\n* {BODY}\n");
                let secret = format!("#+TITLE: secret\n#+ID: {0}\n\n* {0}\n", fixture.marker);
                let titled = format!("vault/{TITLE}.org");
                for (file, content) in [
                    ("vault/notes/a.org", &page),
                    (titled.as_str(), &page),
                    ("outside/secret.org", &secret),
                    ("vault-evil/secret.org", &secret),
                ] {
                    std::fs::write(fixture.at(file), content).expect("write fixture file");
                }
                for (link, target) in [
                    ("vault/file_link", "../outside/secret.org"),
                    ("vault/dir_link", "../outside"),
                    ("vault/inside_link", "./notes/a.org"),
                    ("vault_link", "vault"),
                ] {
                    std::os::unix::fs::symlink(target, fixture.at(link)).expect("create link");
                }
                fixture
            }

            fn at(&self, rel: &str) -> PathBuf {
                self.base.path().join(rel)
            }

            fn root(&self) -> PathBuf {
                self.at("vault")
            }

            /// The vault's own files by inode, so the oracle judges what an
            /// argument reaches without resolving or comparing any path.
            fn files_inside(&self) -> Vec<(u64, u64)> {
                use std::os::unix::fs::MetadataExt;
                [
                    "vault/notes/a.org".to_string(),
                    format!("vault/{TITLE}.org"),
                ]
                .iter()
                .map(|f| {
                    let meta = std::fs::symlink_metadata(self.at(f)).expect("fixture file");
                    (meta.dev(), meta.ino())
                })
                .collect()
            }

            /// Whether `doc_id` reaches an entry strictly inside the vault, a
            /// directory too: such an entry may be named as it resolves.
            fn reaches_vault_entry(&self, doc_id: &str) -> bool {
                use std::os::unix::fs::MetadataExt;
                let mut inside = Vec::new();
                let mut todo = vec![self.root()];
                while let Some(dir) = todo.pop() {
                    for entry in std::fs::read_dir(&dir).expect("read fixture dir") {
                        let path = entry.expect("fixture dir entry").path();
                        let meta = std::fs::symlink_metadata(&path).expect("fixture entry");
                        if meta.file_type().is_symlink() {
                            continue;
                        }
                        inside.push((meta.dev(), meta.ino()));
                        if meta.is_dir() {
                            todo.push(path);
                        }
                    }
                }
                let reached = if crate::tools::doc_arg_is_path(doc_id) {
                    self.root().join(doc_id)
                } else {
                    match doc_id {
                        DECLARED => self.at("vault/notes/a.org"),
                        OUTSIDE_ALIAS => self.at("outside/secret.org"),
                        _ => return false,
                    }
                };
                std::fs::metadata(reached).is_ok_and(|m| inside.contains(&(m.dev(), m.ino())))
            }

            /// The file whose bytes `doc_id` may return: the one it names under
            /// the vault root if that is a vault file, else its alias target if
            /// that is one.
            fn expected_file(&self, doc_id: &str) -> Option<PathBuf> {
                use std::os::unix::fs::MetadataExt;
                let inside = self.files_inside();
                let is_vault_file = |path: &std::path::Path| {
                    std::fs::metadata(path)
                        .is_ok_and(|m| m.is_file() && inside.contains(&(m.dev(), m.ino())))
                };
                if crate::tools::doc_arg_is_path(doc_id) {
                    let named = self.root().join(doc_id);
                    return is_vault_file(&named).then_some(named);
                }
                let alias_target = match doc_id {
                    DECLARED => self.at("vault/notes/a.org"),
                    OUTSIDE_ALIAS => self.at("outside/secret.org"),
                    _ => return None,
                };
                is_vault_file(&alias_target).then_some(alias_target)
            }

            async fn server(&self) -> HolonMcpServer {
                let (inside, outside) = (doc_uri(), EntityUri::block(OUTSIDE_ALIAS));
                let (a, secret) = (self.at("vault/notes/a.org"), self.at("outside/secret.org"));
                server_reading(
                    &self.root(),
                    &[(&inside, a.as_path()), (&outside, secret.as_path())],
                    vec![Block::new_text(
                        EntityUri::block("child"),
                        doc_uri(),
                        BODY.to_string(),
                    )],
                )
                .await
            }
        }

        /// The tool's whole answer as text: the result on success, the message
        /// and data on error.
        fn answer(
            result: Result<rmcp::model::CallToolResult, rmcp::ErrorData>,
        ) -> Result<String, String> {
            match result {
                Ok(r) => match &r.content[0].raw {
                    rmcp::model::RawContent::Text(t) => Ok(t.text.clone()),
                    other => panic!("expected a text result, got {other:?}"),
                },
                Err(e) => Err(format!("{} {:?}", e.message, e.data)),
            }
        }

        async fn read_and_render(
            server: &HolonMcpServer,
            doc_id: &str,
        ) -> (Result<String, String>, Result<String, String>) {
            let read = server
                .read_org_file(Parameters(ReadOrgFileParams {
                    doc_id: doc_id.to_string(),
                }))
                .await;
            let rendered = server
                .render_org(Parameters(RenderOrgParams {
                    doc_id: doc_id.to_string(),
                    source: RenderSource::Sql,
                    scope: RenderScope::Blocks,
                }))
                .await;
            (answer(read), answer(rendered))
        }

        fn assert_confined(
            fixture: &EscapeFixture,
            doc_id: &str,
            read: &Result<String, String>,
            rendered: &Result<String, String>,
        ) {
            for (tool, out) in [("read_org_file", read), ("render_org", rendered)] {
                let text = match out {
                    Ok(t) | Err(t) => t,
                };
                assert!(
                    !text.contains(&fixture.marker),
                    "{tool}({doc_id:?}) returned bytes of a file outside the vault: {text}"
                );
            }
            match fixture.expected_file(doc_id) {
                Some(file) => {
                    let read = read.as_ref().unwrap_or_else(|e| {
                        panic!(
                            "read_org_file({doc_id:?}) names the vault file {}: {e}",
                            file.display()
                        )
                    });
                    let json: serde_json::Value =
                        serde_json::from_str(read).expect("tool output is JSON");
                    assert_eq!(
                        json["content"].as_str(),
                        Some(
                            std::fs::read_to_string(&file)
                                .expect("read vault file")
                                .as_str()
                        ),
                        "read_org_file({doc_id:?})"
                    );
                    let rendered = rendered.as_ref().unwrap_or_else(|e| {
                        panic!(
                            "render_org({doc_id:?}) names the vault file {}: {e}",
                            file.display()
                        )
                    });
                    let json: serde_json::Value =
                        serde_json::from_str(rendered).expect("tool output is JSON");
                    assert!(
                        json["rendered"].as_str().expect("rendered").contains(BODY),
                        "render_org({doc_id:?}): {json}"
                    );
                }
                None => {
                    assert!(
                        read.is_err(),
                        "read_org_file({doc_id:?}) names no vault file: {read:?}"
                    );
                    assert!(
                        rendered.is_err(),
                        "render_org({doc_id:?}) names no vault file: {rendered:?}"
                    );
                }
            }
        }

        /// Runs `check` on every example and fails naming each one that
        /// failed, so one red run shows them all.
        fn each_example(examples: &[String], check: impl Fn(&str)) {
            let failed: Vec<&String> = examples
                .iter()
                .filter(|e| {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check(e))).is_err()
                })
                .collect();
            assert!(failed.is_empty(), "failed examples: {failed:?}");
        }

        /// A refusal names only what the caller gave: with every `given`
        /// spelling removed, longest first so a spelling inside another goes
        /// with it, no path remains.
        fn assert_names_only_given(text: &str, given: &[&str]) {
            let mut given: Vec<&str> = given.iter().copied().filter(|g| !g.is_empty()).collect();
            given.sort_by_key(|g| std::cmp::Reverse(g.len()));
            let rest = given
                .into_iter()
                .fold(text.to_string(), |rest, g| rest.replace(g, ""));
            assert!(
                !rest.contains('/'),
                "the refusal names a path the caller did not give: {text}"
            );
        }

        /// `.` and `..` resolved by spelling alone.
        fn spelled(path: &std::path::Path) -> PathBuf {
            use std::path::Component;
            path.components().fold(PathBuf::new(), |mut out, c| {
                match c {
                    Component::CurDir => {}
                    Component::ParentDir => {
                        out.pop();
                    }
                    other => out.push(other),
                }
                out
            })
        }

        /// The bytes of an outside file reach no answer, error or success. A
        /// refusal names only the argument and the vault root, and an
        /// argument outside the vault as spelled is refused in the words a
        /// missing path below it gets.
        #[test]
        fn confined_reads() {
            use proptest::prelude::*;

            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("runtime");
            let fixture = EscapeFixture::new();
            let server = runtime.block_on(fixture.server());
            let root = fixture.root().display().to_string();
            let canonical_root = std::fs::canonicalize(fixture.root())
                .expect("canonical root")
                .display()
                .to_string();
            let (refused, compared) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
            let check = |doc_id: &str| {
                let (read, rendered) = runtime.block_on(read_and_render(&server, doc_id));
                assert_confined(&fixture, doc_id, &read, &rendered);
                if fixture.reaches_vault_entry(doc_id) {
                    return;
                }
                refused.set(refused.get() + 1);
                let full = fixture.root().join(doc_id);
                let outside_as_spelled = crate::tools::doc_arg_is_path(doc_id)
                    && ![&root, &canonical_root]
                        .iter()
                        .any(|r| spelled(&full).starts_with(spelled(std::path::Path::new(r))));
                if outside_as_spelled {
                    let missing = format!("{doc_id}/never-made");
                    let (missing_read, missing_rendered) =
                        runtime.block_on(read_and_render(&server, &missing));
                    let alike = |arg: &str, out: &Result<String, String>| {
                        out.as_ref()
                            .expect_err("refused")
                            .replace(&format!("'{arg}'"), "'<argument>'")
                    };
                    for (tool, out, missing_out) in [
                        ("read_org_file", &read, &missing_read),
                        ("render_org", &rendered, &missing_rendered),
                    ] {
                        assert_eq!(
                            alike(doc_id, out),
                            alike(&missing, missing_out),
                            "{tool}: {doc_id:?} and the missing {missing:?} read apart"
                        );
                    }
                    compared.set(compared.get() + 1);
                }
                for out in [&read, &rendered] {
                    let text = out.as_ref().expect_err("reaches no vault entry");
                    assert_names_only_given(text, &[doc_id, &root]);
                }
            };

            let examples = [
                fixture.at("outside/secret.org").display().to_string(),
                "../outside/secret.org".to_string(),
                "dir_link/secret.org".to_string(),
                "./file_link".to_string(),
                format!("{root}/file_link"),
                format!("{root}-evil/secret.org"),
                OUTSIDE_ALIAS.to_string(),
                format!("{root}/"),
                "./".to_string(),
                "./inside_link".to_string(),
                format!("{root}/{TITLE}.org"),
                format!("{canonical_root}/notes/a.org"),
                DECLARED.to_string(),
                "../outside/none.org".to_string(),
                "notes/none.org".to_string(),
                format!("{}/vault_link/notes/a.org", fixture.base.path().display()),
            ];
            each_example(&examples, |doc_id| check(doc_id));

            const SEGMENTS: &[&str] = &[
                "notes",
                "a.org",
                "notes/a.org",
                "Plain-Text Layer.org",
                "..",
                ".",
                "",
                "dir_link",
                "file_link",
                "inside_link",
                "secret.org",
                "outside",
                "vault",
                "vault-evil",
                "vault_link",
                "missing.org",
            ];
            let base = fixture.base.path().display().to_string();
            let prefixes = prop::sample::select(vec![
                String::new(),
                "/".to_string(),
                format!("{root}/"),
                format!("{canonical_root}/"),
                format!("{base}/"),
                format!("{root}-evil/"),
            ]);
            let composed = (
                prefixes,
                prop::collection::vec(prop::sample::select(SEGMENTS), 0..4),
                prop::sample::select(vec!["", ".org"]),
            )
                .prop_map(|(prefix, segments, suffix)| {
                    format!("{prefix}{}{suffix}", segments.join("/"))
                });
            let doc_ids = prop_oneof![
                4 => composed,
                1 => prop::sample::select(vec![
                    DECLARED.to_string(),
                    OUTSIDE_ALIAS.to_string(),
                    fixture.at("outside/secret.org").display().to_string(),
                ]),
            ];
            proptest::test_runner::TestRunner::new(ProptestConfig::with_cases(256))
                .run(&doc_ids, |doc_id| {
                    check(&doc_id);
                    Ok(())
                })
                .expect("confined reads");
            eprintln!(
                "refused {} arguments, compared {} outside arguments with a missing one below",
                refused.get(),
                compared.get()
            );
            assert!(refused.get() > 0 && compared.get() > 0);
        }

        /// A session that syncs no org files has no root to confine a read to.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_session_without_a_vault_root_reads_no_file() {
            let fixture = EscapeFixture::new();
            let server = fixture.server().await;
            server
                .debug
                .live_debug
                .write()
                .expect("live_debug cell poisoned")
                .org_root = None;

            for doc_id in [
                "notes/a.org".to_string(),
                fixture.at("vault/notes/a.org").display().to_string(),
            ] {
                let (read, rendered) = read_and_render(&server, &doc_id).await;
                assert!(read.is_err(), "read_org_file({doc_id:?}): {read:?}");
                assert!(rendered.is_err(), "render_org({doc_id:?}): {rendered:?}");
            }
        }
    }

    /// A path without a space DOES form a URI, so the guard cannot be "does it
    /// parse" — minting `block:<path>` would key a document that exists
    /// nowhere.
    #[test]
    fn a_path_that_forms_a_uri_is_still_a_path() {
        assert!(
            super::doc_arg_is_path("Projects/Holon/Plain.org"),
            "a slash-carrying argument is a path, not an id"
        );
        assert!(
            super::doc_arg_is_path("Plain.org"),
            "an .org argument is a path, not an id"
        );
        assert!(!super::doc_arg_is_path(DECLARED));
    }
}

/// An agent's query is arbitrary SQL, and a recursive CTE is legitimate: the
/// store's own document walks are built from one. The MCP client reports a
/// panic in the handler as a bare `Receive failed` with no cause attached, so
/// the property is that the tool ANSWERS — rows or a loud error.
#[cfg(test)]
mod query_survival_tests {
    use std::collections::HashMap;

    use futures::FutureExt;
    use rmcp::handler::server::wrapper::Parameters;

    use super::engine_harness::await_projected;
    use super::engine_harness::fresh_engine;
    use super::engine_harness::seed_row;
    use super::engine_harness::server;
    use crate::server::HolonMcpServer;
    use crate::types::ExecuteQueryParams;
    use crate::types::ExecuteRawSqlParams;
    use crate::types::ExecuteSourceBlockParams;

    /// A document walk: the anchor names the root, the recursive arm descends
    /// `block`, and the outer select projects the walk.
    const DOC_WALK: &str = "WITH RECURSIVE d(id, parent_id, depth) AS (
  SELECT id, parent_id, 0 FROM block WHERE id = 'block:root'
  UNION ALL
  SELECT b.id, b.parent_id, d.depth + 1 FROM block b JOIN d ON b.parent_id = d.id
)
SELECT id, parent_id, depth FROM d ORDER BY depth, id";

    async fn seeded_chain() -> HolonMcpServer {
        let engine = fresh_engine().await;
        seed_row(&engine, "block:root", "sentinel:no_parent", "root").await;
        seed_row(&engine, "block:child", "block:root", "child").await;
        seed_row(&engine, "block:grandchild", "block:child", "grandchild").await;
        await_projected(&engine, &["block:root", "block:child", "block:grandchild"]).await;
        server(engine)
    }

    fn text_of(result: &rmcp::model::CallToolResult) -> String {
        match &result.content[0].raw {
            rmcp::model::RawContent::Text(t) => t.text.clone(),
            other => panic!("expected a text result, got {other:?}"),
        }
    }

    /// The walk's `(id, depth)` pairs in result order — the SHAPE of the
    /// answer, so the pin covers what the recursion computed and not merely
    /// that something came back.
    fn walk_rows(text: &str) -> Vec<(String, i64)> {
        let parsed: serde_json::Value = serde_json::from_str(text).expect("tool output is JSON");
        parsed["rows"]
            .as_array()
            .expect("rows array")
            .iter()
            .map(|row| {
                (
                    row["id"].as_str().expect("row id").to_string(),
                    row["depth"].as_i64().expect("row depth"),
                )
            })
            .collect()
    }

    /// Depth 0 at the anchor, one deeper per level.
    fn expected_walk() -> Vec<(String, i64)> {
        vec![
            ("block:root".to_string(), 0),
            ("block:child".to_string(), 1),
            ("block:grandchild".to_string(), 2),
        ]
    }

    /// A panic here is what the MCP client turns into `Receive failed` with no
    /// cause, so the assertion is on the future COMPLETING at all.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_recursive_cte_through_raw_sql_answers_the_caller() {
        let server = seeded_chain().await;

        let caught =
            std::panic::AssertUnwindSafe(server.execute_raw_sql(Parameters(ExecuteRawSqlParams {
                sql: DOC_WALK.to_string(),
                params: HashMap::new(),
                format: Some("json".to_string()),
            })))
            .catch_unwind()
            .await;

        let result = caught.expect(
            "a recursive CTE killed the request handler; the client reports this as `Receive \
             failed: no pending response` and the caller cannot act on it",
        );
        let text = text_of(&result.expect("the walk over `block` must run or refuse loudly"));
        assert_eq!(walk_rows(&text), expected_walk());
    }

    /// `execute_source_block` takes the id of a block an agent names, so a
    /// value that forms no URI is refused by name.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_source_block_id_that_forms_no_uri_is_an_error_not_a_panic() {
        let server = server(fresh_engine().await);

        let caught = std::panic::AssertUnwindSafe(server.execute_source_block(Parameters(
            ExecuteSourceBlockParams {
                block_id: "my task".to_string(),
                params: HashMap::new(),
                language: None,
                context_id: None,
                context_parent_id: None,
                render: None,
                include_profile: None,
                format: None,
            },
        )))
        .catch_unwind()
        .await;

        let result = caught.expect(
            "a block id that forms no URI escaped the handler; the client sees only a transport \
             error with no cause attached",
        );
        let err = result.expect_err("no block is keyed by 'my task'");
        assert!(err.message.contains("my task"), "{}", err.message);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_recursive_cte_through_execute_query_answers_the_caller() {
        let server = seeded_chain().await;

        let caught =
            std::panic::AssertUnwindSafe(server.execute_query(Parameters(ExecuteQueryParams {
                query: DOC_WALK.to_string(),
                language: "holon_sql".to_string(),
                params: HashMap::new(),
                context_id: None,
                context_parent_id: None,
                render: None,
                include_profile: None,
                format: Some("json".to_string()),
            })))
            .catch_unwind()
            .await;

        let result = caught.expect(
            "a recursive CTE killed the request handler; the client reports this as `Receive \
             failed: no pending response` and the caller cannot act on it",
        );
        let text = text_of(&result.expect("the walk over `block` must run or refuse loudly"));
        assert_eq!(walk_rows(&text), expected_walk());
    }
}

/// `dense_patch` promises all-or-nothing: a batch it refuses writes nothing.
/// The two gates that refuse one (unknown handle, conflict) run before the
/// first dispatch; this suite pins that, and pins the third refusal — a plan
/// whose references do not all resolve — at the write boundary itself.
#[cfg(test)]
mod dense_patch_atomicity_tests {
    use holon_api::EntityUri;

    use super::apply_plan;
    use super::engine_harness::await_projected;
    use super::engine_harness::child_count;
    use super::engine_harness::child_ids;
    use super::engine_harness::fresh_engine;
    use super::engine_harness::seed_row;
    use super::engine_harness::server;
    use crate::dense_patch::PatchOp;
    use crate::dense_patch::PatchPlan;
    use crate::dense_patch::Ref as PRef;
    use crate::dense_patch::labelled;

    const ROOT: &str = "block:root";

    #[tokio::test(flavor = "multi_thread")]
    async fn sql_stores_content_as_planned() {
        let engine = fresh_engine().await;
        seed_row(&engine, ROOT, "sentinel:no_parent", "root").await;
        await_projected(&engine, &[ROOT]).await;
        super::engine_harness::assert_content_is_stored_as_planned(&engine, async || {}).await;
    }

    fn create(temp: usize, title: &str) -> PatchOp {
        PatchOp::Create {
            temp,
            parent: PRef::Root,
            after: None,
            content: crate::dense_patch::RowContent {
                text: title.to_string(),
                ..Default::default()
            },
            task_state: None,
            attributes: Default::default(),
            carriers: Vec::new(),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_op_the_engine_refuses_is_named_by_its_row() {
        let engine = fresh_engine().await;
        seed_row(&engine, ROOT, "sentinel:no_parent", "root").await;
        await_projected(&engine, &[ROOT]).await;
        let server = server(engine.clone());
        let missing = EntityUri::block("missing");
        let plan = PatchPlan {
            ops: vec![PatchOp::SetContent {
                block_id: missing.clone(),
                content: crate::dense_patch::RowContent {
                    text: "text".to_string(),
                    ..Default::default()
                },
            }],
            labels: std::collections::HashMap::from([(
                PRef::Existing(missing),
                "row {#9}".to_string(),
            )]),
            ..PatchPlan::default()
        };

        let err = apply_plan(&server.service(), None, &plan, &EntityUri::block("root"))
            .await
            .expect_err("the engine has no such block to write");

        assert!(
            err.message.contains("Cause: row {#9}: "),
            "the refusal must name the row: {}",
            err.message
        );
    }

    /// A plan whose second op positions a block against a new block the plan
    /// never creates cannot apply in full. Applying the first op anyway leaves
    /// a row the caller was told nothing about, and its retry then duplicates.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_plan_whose_references_do_not_all_resolve_writes_nothing() {
        let engine = fresh_engine().await;
        seed_row(&engine, ROOT, "sentinel:no_parent", "root").await;
        await_projected(&engine, &[ROOT]).await;
        let server = server(engine.clone());

        let plan = labelled(PatchPlan {
            ops: vec![
                create(0, "first"),
                PatchOp::Create {
                    temp: 1,
                    parent: PRef::Root,
                    after: Some(PRef::New(7)),
                    content: crate::dense_patch::RowContent {
                        text: "second".to_string(),
                        ..Default::default()
                    },
                    task_state: None,
                    attributes: Default::default(),
                    carriers: Vec::new(),
                },
            ],
            verify: Vec::new(),
            expected: Vec::new(),
            stays: Vec::new(),
            ..PatchPlan::default()
        });

        let err = apply_plan(&server.service(), None, &plan, &EntityUri::block("root"))
            .await
            .expect_err("a plan naming a block it never creates must be refused");

        assert!(
            err.message.contains("#7"),
            "the refusal must name the unresolvable reference: {}",
            err.message
        );
        assert_eq!(
            child_count(&engine, ROOT).await,
            0,
            "a refused plan must write nothing — the resolvable ops landed anyway"
        );
    }

    /// The happy path still applies, so the refusal above is the plan's fault
    /// and not the applier's.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_fully_resolved_plan_applies_every_op() {
        let engine = fresh_engine().await;
        seed_row(&engine, ROOT, "sentinel:no_parent", "root").await;
        await_projected(&engine, &[ROOT]).await;
        let server = server(engine.clone());

        let plan = labelled(PatchPlan {
            ops: vec![
                create(0, "first"),
                PatchOp::Create {
                    temp: 1,
                    parent: PRef::Root,
                    after: Some(PRef::New(0)),
                    content: crate::dense_patch::RowContent {
                        text: "second".to_string(),
                        ..Default::default()
                    },
                    task_state: None,
                    attributes: Default::default(),
                    carriers: Vec::new(),
                },
            ],
            verify: Vec::new(),
            expected: Vec::new(),
            stays: Vec::new(),
            ..PatchPlan::default()
        });

        let counts = apply_plan(&server.service(), None, &plan, &EntityUri::block("root"))
            .await
            .expect("a fully resolved plan must apply");

        assert_eq!(counts.created, 2);
        assert_eq!(child_count(&engine, ROOT).await, 2);
    }

    /// An ENGINE-level failure on op 2 of 3 — a move of a block that is not
    /// there, refused by the engine and not by any plan gate.
    ///
    /// Op 1 is committed by then, and a SQL-only authority keeps no history to
    /// undo it from, so the contract is disclosure: the error must name op 1 as
    /// applied and op 3 as not, and the store must match that report
    /// exactly. A caller told only "move failed" retries the whole plan and
    /// duplicates op 1.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_engine_failure_midway_reports_exactly_what_landed() {
        let engine = fresh_engine().await;
        seed_row(&engine, ROOT, "sentinel:no_parent", "root").await;
        await_projected(&engine, &[ROOT]).await;
        let server = server(engine.clone());

        let plan = labelled(PatchPlan {
            ops: vec![
                create(0, "first"),
                PatchOp::Move {
                    block_id: EntityUri::block("ghost"),
                    parent: PRef::Root,
                    after: None,
                },
                create(1, "third"),
            ],
            verify: Vec::new(),
            expected: Vec::new(),
            stays: Vec::new(),
            ..PatchPlan::default()
        });

        let err = apply_plan(&server.service(), None, &plan, &EntityUri::block("root"))
            .await
            .expect_err("op 2 moves a block that does not exist");

        assert!(
            err.message.contains("PARTIAL APPLY"),
            "a batch that wrote before it failed must say so: {}",
            err.message
        );
        let data = err.data.expect("a partial apply reports its rows");
        assert_eq!(data["partial_apply"], serde_json::json!(true));
        assert_eq!(
            data["rollback_refused"],
            serde_json::json!("this session's SQL write authority offers no batch rollback"),
            "{data}"
        );
        assert_eq!(
            data["applied"].as_array().expect("applied rows").len(),
            1,
            "op 1 landed and must be listed: {data}"
        );
        assert_eq!(data["applied"][0]["content"], serde_json::json!("first"));
        assert_eq!(data["failed"]["op"], serde_json::json!("move"));
        assert_eq!(
            data["not_applied"]
                .as_array()
                .expect("not-applied rows")
                .len(),
            1,
            "op 3 never ran and must be listed as such: {data}"
        );
        assert_eq!(
            data["not_applied"][0]["content"],
            serde_json::json!("third")
        );
        // An id minted for an op that never ran addresses no row; disclosing
        // it under the same key the applied rows use sends a reconciling
        // caller after a phantom. The key must be PRESENT and explicitly
        // null — indexing a missing key also yields null, so the weaker
        // assertion would pass if the field were simply dropped.
        let not_applied_row = data["not_applied"][0]
            .as_object()
            .expect("a not-applied row is a JSON object");
        assert_eq!(
            not_applied_row.get("block"),
            Some(&serde_json::Value::Null),
            "a not-applied create must carry an explicit null id, not a minted \
             one and not a missing key: {data}"
        );

        // The report is only worth anything if the store agrees with it.
        let applied_id = data["applied"][0]["block"]
            .as_str()
            .expect("an applied create names the row it minted")
            .to_string();
        assert_eq!(
            child_count(&engine, ROOT).await,
            1,
            "exactly the one op the report calls applied is in the store"
        );
        assert_eq!(
            child_ids(&engine, ROOT).await,
            vec![applied_id],
            "the id the report names is the id the store holds"
        );
    }

    /// A failure on the FIRST op wrote nothing, and saying "partial" there
    /// would send the caller reconciling rows that do not exist.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failure_on_the_first_op_reports_nothing_applied() {
        let engine = fresh_engine().await;
        seed_row(&engine, ROOT, "sentinel:no_parent", "root").await;
        await_projected(&engine, &[ROOT]).await;
        let server = server(engine.clone());

        let plan = labelled(PatchPlan {
            ops: vec![
                PatchOp::Move {
                    block_id: EntityUri::block("ghost"),
                    parent: PRef::Root,
                    after: None,
                },
                create(0, "second"),
            ],
            verify: Vec::new(),
            expected: Vec::new(),
            stays: Vec::new(),
            ..PatchPlan::default()
        });

        let err = apply_plan(&server.service(), None, &plan, &EntityUri::block("root"))
            .await
            .expect_err("op 1 moves a block that does not exist");

        assert!(
            err.message.contains("applied NOTHING"),
            "a batch that failed before its first write must say so: {}",
            err.message
        );
        let data = err.data.expect("the report is emitted either way");
        assert_eq!(data["partial_apply"], serde_json::json!(false));
        assert_eq!(child_count(&engine, ROOT).await, 0);
    }

    /// The hazard the report exists to prevent, pinned so it cannot be
    /// mistaken for a solved one: re-running a plan that partly applied
    /// duplicates every op that already landed. Until `dense_patch` can take a
    /// transaction, the report is the caller's ONLY protection.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_blind_retry_after_a_partial_apply_duplicates_the_landed_rows() {
        let engine = fresh_engine().await;
        seed_row(&engine, ROOT, "sentinel:no_parent", "root").await;
        await_projected(&engine, &[ROOT]).await;
        let server = server(engine.clone());

        let plan = labelled(PatchPlan {
            ops: vec![
                create(0, "first"),
                PatchOp::Move {
                    block_id: EntityUri::block("ghost"),
                    parent: PRef::Root,
                    after: None,
                },
            ],
            verify: Vec::new(),
            expected: Vec::new(),
            stays: Vec::new(),
            ..PatchPlan::default()
        });

        for attempt in 1..=2 {
            let outcome =
                apply_plan(&server.service(), None, &plan, &EntityUri::block("root")).await;
            assert!(
                outcome.is_err(),
                "attempt {attempt} must fail on the ghost move"
            );
        }

        assert_eq!(
            child_count(&engine, ROOT).await,
            2,
            "two attempts, two copies of op 1 — this is what the report warns about"
        );
    }
}

/// The remote-peer half of the rollback-guard tests: a provider that answers
/// `move_block` by importing a peer's write and then failing, so the batch
/// window a rollback would revert contains an op that is not ours.
#[cfg(test)]
mod peer_interference {
    use std::collections::HashMap;
    use std::sync::Arc;

    use async_trait::async_trait;
    use holon_api::BlockContent;
    use holon_api::BlockEdges;
    use holon_api::EntityName;
    use holon_api::EntityUri;
    use holon_api::OperationDescriptor;
    use holon_api::repository::CoreOperations;
    use holon_core::OperationProvider;
    use holon_core::OperationResult;
    use holon_core::storage::types::StorageEntity;
    use holon_loro::LoroBackend;
    use holon_loro::LoroBlockOperations;
    use holon_loro::LoroDocument;
    use holon_loro::LoroDocumentStore;
    use holon_loro::WriteOrigin;
    use holon_loro::loro_document_store::DocScope;

    pub(super) struct PeerWriteThenFail {
        pub(super) doc_store: Arc<LoroDocumentStore>,
    }

    /// Which block the editor types into while the batch's first op runs.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(crate) enum TypeInto {
        /// Block `other`, which the batch never touches.
        OtherBlock,
        /// The block the batch's first op created.
        BatchCreatedBlock,
    }

    /// The text the editor types in [`ConcurrentWritesDuringOp`].
    pub(crate) const KEYSTROKE: &str = "typed:";

    /// The Loro CRUD authority. After it applies the batch's first op, and
    /// before that op returns, two writes that are not the batch's land: a
    /// keystroke through the editor's cell on its own thread, and a block
    /// `uiedit` created by another task.
    pub(crate) struct ConcurrentWritesDuringOp {
        pub(super) inner: Arc<LoroBlockOperations>,
        pub(super) doc_store: Arc<LoroDocumentStore>,
        pub(super) target: TypeInto,
        pub(super) fired: Arc<std::sync::atomic::AtomicBool>,
    }

    impl ConcurrentWritesDuringOp {
        async fn concurrent_writes(&self, batch_created: &str) -> anyhow::Result<()> {
            use holon_core::cell_registry::EntityCellRegistry;
            use holon_core::cell_registry::EntityCellRegistryExt as _;

            let global = self.doc_store.get_doc(DocScope::Global).await?;
            let layout = self.doc_store.get_doc(DocScope::Layout).await?;
            let typed_into = match self.target {
                TypeInto::OtherBlock => EntityUri::block("other"),
                TypeInto::BatchCreatedBlock => EntityUri::parse(batch_created)?,
            };
            std::thread::spawn(move || -> anyhow::Result<()> {
                let registry = holon_loro::block_cell_registry::BlockCellRegistry::with_loro(
                    global,
                    layout,
                    Arc::new(holon_core::NoReadOnlyDocuments),
                    std::sync::Arc::new(holon_api::SystemClock),
                );
                let registry: &dyn EntityCellRegistry = &registry;
                registry
                    .editable_field::<String>(&typed_into, "content")?
                    .apply_text_op(holon_core::cell::TextOp::Insert {
                        pos_codepoint: 0,
                        text: KEYSTROKE.to_string(),
                    })
            })
            .join()
            .expect("the editor thread panicked")?;

            let doc = self.doc_store.get_doc(DocScope::Global).await?;
            tokio::spawn(async move {
                LoroBackend::from_document(doc, std::sync::Arc::new(holon_api::SystemClock))
                    .create_block_with_properties(
                        EntityUri::block("root"),
                        BlockContent::text("uiedit"),
                        Some(EntityUri::block("uiedit")),
                        &HashMap::new(),
                        &BlockEdges::default(),
                    )
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))
            })
            .await??;
            Ok(())
        }
    }

    #[async_trait]
    impl OperationProvider for ConcurrentWritesDuringOp {
        fn operations(&self) -> Vec<OperationDescriptor> {
            self.inner.operations()
        }

        async fn execute_operation(
            &self,
            entity: &EntityName,
            op_name: &str,
            params: StorageEntity,
        ) -> holon_core::Result<OperationResult> {
            let created = params
                .get("id")
                .and_then(|v| v.as_string())
                .map(str::to_string);
            let result = self
                .inner
                .execute_operation(entity, op_name, params)
                .await?;
            if !self.fired.swap(true, std::sync::atomic::Ordering::SeqCst) {
                let created = created.expect("the batch's first op is a create carrying its id");
                self.concurrent_writes(&created)
                    .await
                    .map_err(|e| format!("concurrent writes: {e:#}"))?;
            }
            Ok(result)
        }

        fn get_last_created_id(&self) -> Option<String> {
            self.inner.get_last_created_id()
        }

        fn batch_rollback(&self) -> Option<&dyn holon_core::BatchRollback> {
            self.inner.batch_rollback()
        }
    }

    /// How [`TamperingAuthority`] bends the writes it forwards.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Tamper {
        /// Store every `content` write with [`REWRITE_SUFFIX`].
        RewriteContent,
        /// Refuse every `content` write.
        FailContent,
    }

    /// The Loro CRUD authority, bending its writes as `tamper` says.
    pub(crate) struct TamperingAuthority {
        pub(super) inner: Arc<LoroBlockOperations>,
        pub(super) tamper: Tamper,
    }

    pub(crate) const REWRITE_SUFFIX: &str = " (rewritten)";

    #[async_trait]
    impl OperationProvider for TamperingAuthority {
        fn operations(&self) -> Vec<OperationDescriptor> {
            self.inner.operations()
        }

        async fn execute_operation(
            &self,
            entity: &EntityName,
            op_name: &str,
            mut params: StorageEntity,
        ) -> holon_core::Result<OperationResult> {
            let writes_content = op_name == "set_field"
                && params.get("field").and_then(|v| v.as_string()) == Some("content");
            if writes_content && self.tamper == Tamper::FailContent {
                return Err("this authority refuses content writes".into());
            }
            if writes_content && self.tamper == Tamper::RewriteContent {
                let Some(holon_api::Value::Object(content)) = params.get_mut("value") else {
                    panic!("a content write carries a {{text, marks}} Object");
                };
                let text = content["text"]
                    .as_string()
                    .expect("a text string")
                    .to_string();
                content.insert(
                    "text".into(),
                    holon_api::Value::String(format!("{text}{REWRITE_SUFFIX}")),
                );
            }
            self.inner.execute_operation(entity, op_name, params).await
        }

        fn get_last_created_id(&self) -> Option<String> {
            self.inner.get_last_created_id()
        }

        fn batch_rollback(&self) -> Option<&dyn holon_core::BatchRollback> {
            self.inner.batch_rollback()
        }
    }

    /// Answers `move_block` by placing the block after the new parent's FIRST
    /// other child, whatever anchor the op named.
    pub(super) struct MoveWithoutAnchor {
        pub(super) doc_store: Arc<LoroDocumentStore>,
    }

    #[async_trait]
    impl OperationProvider for MoveWithoutAnchor {
        fn operations(&self) -> Vec<OperationDescriptor> {
            PeerWriteThenFail {
                doc_store: self.doc_store.clone(),
            }
            .operations()
        }

        async fn execute_operation(
            &self,
            _: &EntityName,
            _: &str,
            params: StorageEntity,
        ) -> holon_core::Result<OperationResult> {
            let param = |key: &str| {
                params
                    .get(key)
                    .and_then(|v| v.as_string())
                    .unwrap_or_else(|| panic!("move_block carries `{key}`"))
                    .to_string()
            };
            let doc = self.doc_store.get_doc(DocScope::Global).await?;
            let backend =
                LoroBackend::from_document(doc, std::sync::Arc::new(holon_api::SystemClock));
            let (id, parent) = (param("id"), param("parent_id"));
            let first_other = backend
                .list_children(&parent)
                .await
                .map_err(|e| format!("list children of {parent}: {e}"))?
                .into_iter()
                .find(|child| *child != id)
                .map(|child| EntityUri::parse(&child))
                .transpose()
                .map_err(|e| format!("{e}"))?;
            backend
                .move_block(
                    &EntityUri::parse(&id).map_err(|e| format!("{e}"))?,
                    EntityUri::parse(&parent).map_err(|e| format!("{e}"))?,
                    first_other,
                )
                .await
                .map_err(|e| format!("move to the wrong place: {e}"))?;
            Ok(OperationResult::irreversible(Vec::new()))
        }
    }

    /// Fills `OperationWrapper`'s sync slot so the harness can wrap the CRUD
    /// authority the way `turso_seams` does without pulling in org sync.
    pub(crate) struct NoSync;

    #[async_trait]
    impl holon_core::traits::SyncableProvider for NoSync {
        fn provider_name(&self) -> &str {
            "no-sync"
        }

        async fn sync(
            &self,
            position: holon_api::StreamPosition,
        ) -> holon_core::Result<holon_api::StreamPosition> {
            Ok(position)
        }
    }

    #[async_trait]
    impl OperationProvider for PeerWriteThenFail {
        fn operations(&self) -> Vec<OperationDescriptor> {
            vec![OperationDescriptor {
                entity_name: EntityName::new("block"),
                name: "move_block".to_string(),
                entity_short_name: String::new(),
                id_column: "id".to_string(),
                display_name: String::new(),
                description: String::new(),
                required_params: vec![],
                optional_params: vec![],
                affected_fields: vec![],
                target_scope: holon_api::TargetScope::Block,
                boundary_behavior: holon_api::BoundaryBehavior::Unclassified,
                menu_exposure: holon_api::MenuExposure::NotListed {
                    surface: holon_api::NonMenuSurface::Test,
                },
                trigger: None,
                bound_params: Default::default(),
                marking_delta: holon_api::marking::MarkingDelta::Undeclared,
                guard: holon_api::pattern::OpGuard::None,
                arcs: holon_api::arcs::TransitionArcs::Undeclared,
            }]
        }

        async fn execute_operation(
            &self,
            _: &EntityName,
            _: &str,
            _: StorageEntity,
        ) -> holon_core::Result<OperationResult> {
            let ours = self.doc_store.get_doc(DocScope::Global).await?;
            let theirs = Arc::new(LoroDocument::new_with_peer_id(
                "remote-peer".to_string(),
                Some(super::engine_harness::THEIR_PEER),
            )?);
            theirs.apply_update_with_origin(WriteOrigin::SyncImport, &ours.export_snapshot()?)?;
            LoroBackend::from_document(theirs.clone(), std::sync::Arc::new(holon_api::SystemClock))
                .create_block_with_properties(
                    EntityUri::block("root"),
                    BlockContent::text("theirs"),
                    Some(EntityUri::block("theirs")),
                    &HashMap::new(),
                    &BlockEdges::default(),
                )
                .await
                .map_err(|e| format!("peer create: {e}"))?;
            ours.apply_update_with_origin(WriteOrigin::SyncImport, &theirs.export_snapshot()?)?;
            Err("move_block fails after the peer's write landed".into())
        }
    }
}

/// `dense_patch` against the Loro write authority: a failure once dispatching
/// has begun is taken back, unless taking it back would destroy a peer's
/// write.
#[cfg(test)]
mod dense_patch_rollback_tests {
    use std::collections::HashMap;

    use holon_api::BlockContent;
    use holon_api::BlockEdges;
    use holon_api::EntityUri;
    use holon_api::repository::CoreOperations;
    use holon_api::repository::Traversal;
    use holon_loro::LoroBackend;
    use holon_loro::LoroDocumentStore;
    use holon_loro::loro_document_store::DocScope;

    use super::apply_plan;
    use super::dispatch_calls;
    use super::engine_harness::fresh_loro_engine;
    use super::engine_harness::fresh_loro_engine_with_concurrent_writes;
    use super::engine_harness::server;
    use super::peer_interference::KEYSTROKE;
    use super::peer_interference::TypeInto;
    use crate::dense_patch::PatchOp;
    use crate::dense_patch::PatchPlan;
    use crate::dense_patch::Ref as PRef;
    use crate::dense_patch::labelled;

    fn create(temp: usize, title: &str) -> PatchOp {
        PatchOp::Create {
            temp,
            parent: PRef::Root,
            after: None,
            content: crate::dense_patch::RowContent {
                text: title.to_string(),
                ..Default::default()
            },
            task_state: None,
            attributes: Default::default(),
            carriers: Vec::new(),
        }
    }

    async fn backend_of(store: &LoroDocumentStore) -> LoroBackend {
        LoroBackend::from_document(
            store.get_doc(DocScope::Global).await.expect("global doc"),
            std::sync::Arc::new(holon_api::SystemClock),
        )
    }

    /// The block ids the write authority itself holds, which is where a
    /// rollback either happened or did not.
    async fn stored_ids(backend: &LoroBackend) -> Vec<String> {
        let mut ids: Vec<String> = backend
            .get_all_blocks(Traversal::ALL)
            .await
            .expect("read the vault tree")
            .into_iter()
            .map(|b| b.id.to_string())
            .collect();
        ids.sort();
        ids
    }

    /// How many children of `parent` the SQL side holds — the surface a
    /// reader sees, as distinct from the write authority the rollback acts on.
    async fn projected_children(engine: &holon::api::BackendEngine, parent: &str) -> usize {
        engine
            .db_handle()
            .query(
                &format!(
                    "SELECT id FROM {} WHERE parent_id = $parent_id",
                    holon::storage::BLOCK_WRITE_TABLE
                ),
                HashMap::from([(
                    "parent_id".to_string(),
                    holon_api::Value::String(parent.to_string()),
                )]),
            )
            .await
            .expect("count projected children")
            .len()
    }

    /// `dispatch_calls` without `apply_plan`'s whole-plan admission: each op is
    /// judged on its own, so the ghost move is refused mid-batch and fails the
    /// batch like any failed op. Through `apply_plan` the gate refuses that
    /// plan before any write.
    async fn dispatch_unadmitted(
        service: &holon::api::holon_service::HolonService,
        plan: &PatchPlan,
    ) -> Result<super::AppliedCounts, rmcp::ErrorData> {
        let file_id = EntityUri::block("root");
        let new_ids = super::plan_block_ids(plan)?;
        let calls = plan
            .ops
            .iter()
            .map(|op| super::patch_op_calls(op, &new_ids, &file_id))
            .collect::<Result<Vec<_>, _>>()?;
        dispatch_calls(service, None, plan, &new_ids, &file_id, &calls).await
    }

    async fn seed_root(backend: &LoroBackend) {
        backend
            .create_block_with_properties(
                EntityUri::no_parent(),
                BlockContent::text("root"),
                Some(EntityUri::block("root")),
                &HashMap::new(),
                &BlockEdges::default(),
            )
            .await
            .expect("seed the root block");
    }

    /// The control for the projection assertion in the rolled-back test: the
    /// same harness, the same flush, a plan that succeeds. Without it a
    /// projection that never ran would satisfy "no rows after the rollback".
    #[tokio::test(flavor = "multi_thread")]
    async fn loro_stores_content_as_planned() {
        let dir = tempfile::tempdir().expect("temp storage");
        let (engine, store, projection) = fresh_loro_engine(dir.path(), false).await;
        seed_root(&backend_of(&store).await).await;
        projection.flush().await.expect("project the root");
        super::engine_harness::assert_content_is_stored_as_planned(&engine, async || {
            projection.flush().await.expect("project the patch");
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_patch_that_succeeds_reaches_the_sql_projection() {
        let dir = tempfile::tempdir().expect("temp storage");
        let (engine, store, projection) = fresh_loro_engine(dir.path(), false).await;
        let backend = backend_of(&store).await;
        seed_root(&backend).await;
        let server = server(engine.clone());

        let plan = labelled(PatchPlan {
            ops: vec![create(0, "first"), create(1, "second")],
            verify: Vec::new(),
            expected: Vec::new(),
            stays: Vec::new(),
            ..PatchPlan::default()
        });
        apply_plan(&server.service(), None, &plan, &EntityUri::block("root"))
            .await
            .expect("a fully resolved plan must apply");

        projection.flush().await.expect("project the patch");
        assert_eq!(projected_children(&engine, "block:root").await, 2);
    }

    /// The shape gate simulates the whole plan first, so a plan whose op 3
    /// moves a block the write authority does not hold is refused by name
    /// with nothing dispatched.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_patch_whose_op_cannot_apply_is_refused_before_any_write() {
        let dir = tempfile::tempdir().expect("temp storage");
        let (engine, store, _projection) = fresh_loro_engine(dir.path(), false).await;
        let backend = backend_of(&store).await;
        seed_root(&backend).await;
        let before = stored_ids(&backend).await;
        let server = server(engine.clone());

        let plan = labelled(PatchPlan {
            ops: vec![
                create(0, "first"),
                create(1, "second"),
                PatchOp::Move {
                    block_id: EntityUri::block("ghost"),
                    parent: PRef::Root,
                    after: None,
                },
            ],
            ..PatchPlan::default()
        });
        let err = apply_plan(&server.service(), None, &plan, &EntityUri::block("root"))
            .await
            .expect_err("op 3 moves a block that does not exist");

        assert!(
            err.message.contains(
                &holon_core::BlockNotInWriteAuthority::new(
                    EntityUri::block("ghost"),
                    holon_core::ProjectionRead::NotRead,
                )
                .to_string()
            ),
            "{}",
            err.message
        );
        assert_eq!(stored_ids(&backend).await, before);
    }

    /// A plan whose op 3 fails leaves ops 1-2 dispatched. Under the CRDT
    /// authority they are undone, so the caller may re-apply the whole
    /// corrected patch instead of reconciling rows by hand.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_patch_is_rolled_back_at_the_loro_authority() {
        let dir = tempfile::tempdir().expect("temp storage");
        let (engine, store, projection) = fresh_loro_engine(dir.path(), false).await;
        let backend = backend_of(&store).await;
        seed_root(&backend).await;
        let before = stored_ids(&backend).await;
        let server = server(engine.clone());

        let plan = labelled(PatchPlan {
            ops: vec![
                create(0, "first"),
                create(1, "second"),
                PatchOp::Move {
                    block_id: EntityUri::block("ghost"),
                    parent: PRef::Root,
                    after: None,
                },
            ],
            verify: Vec::new(),
            expected: Vec::new(),
            stays: Vec::new(),
            ..PatchPlan::default()
        });

        let err = dispatch_unadmitted(&server.service(), &plan)
            .await
            .expect_err("op 3 moves a block that does not exist");

        assert!(
            err.message.contains("ROLLED BACK"),
            "a rolled-back patch must say so: {}",
            err.message
        );
        let data = err.data.expect("the report carries its rows");
        assert_eq!(data["rollback"], serde_json::json!("rolled_back"));
        assert_eq!(data["partial_apply"], serde_json::json!(false));
        assert_eq!(
            data["reverted"].as_array().expect("reverted rows").len(),
            2,
            "both dispatched creates must be named as reverted: {data}"
        );
        assert!(
            data["applied"].as_array().expect("applied rows").is_empty(),
            "nothing is applied after a rollback: {data}"
        );

        assert_eq!(
            stored_ids(&backend).await,
            before,
            "the write authority must be back at its pre-patch block set"
        );

        // The rollback is only useful if the read side follows it. The
        // projection is a pull, so drive it rather than waiting on a task.
        projection.flush().await.expect("project the rollback");
        assert_eq!(
            projected_children(&engine, "block:root").await,
            0,
            "the SQL projection must converge on the rolled-back state too"
        );
    }

    async fn seed_other(backend: &LoroBackend) {
        backend
            .create_block_with_properties(
                EntityUri::block("root"),
                BlockContent::text("other"),
                Some(EntityUri::block("other")),
                &HashMap::new(),
                &BlockEdges::default(),
            )
            .await
            .expect("seed block other");
    }

    async fn text_of(backend: &LoroBackend, id: &str) -> String {
        backend
            .get_all_blocks(Traversal::ALL)
            .await
            .expect("read the vault tree")
            .into_iter()
            .find(|b| b.id.as_str() == id)
            .unwrap_or_else(|| panic!("{id} is not in the vault tree"))
            .content_text()
            .to_string()
    }

    fn create_then_fail() -> PatchPlan {
        labelled(PatchPlan {
            ops: vec![
                create(0, "first"),
                PatchOp::Move {
                    block_id: EntityUri::block("ghost"),
                    parent: PRef::Root,
                    after: None,
                },
            ],
            verify: Vec::new(),
            expected: Vec::new(),
            stays: Vec::new(),
            ..PatchPlan::default()
        })
    }

    /// A keystroke from the editor's thread and a block another task creates,
    /// both landing while the batch's first op is in flight, are not the
    /// batch's and survive its rollback.
    #[tokio::test(flavor = "multi_thread")]
    async fn writes_that_land_while_a_batch_op_runs_survive_its_rollback() {
        let dir = tempfile::tempdir().expect("temp storage");
        let (engine, store, _projection, fired) =
            fresh_loro_engine_with_concurrent_writes(dir.path(), TypeInto::OtherBlock).await;
        let backend = backend_of(&store).await;
        seed_root(&backend).await;
        seed_other(&backend).await;
        let server = server(engine.clone());

        let err = dispatch_unadmitted(&server.service(), &create_then_fail())
            .await
            .expect_err("op 2 moves a block that does not exist");

        assert!(
            fired.load(std::sync::atomic::Ordering::SeqCst),
            "the concurrent writes never happened, so this test proves nothing"
        );
        let data = err.data.expect("the report carries its rows");
        assert_eq!(data["rollback"], serde_json::json!("rolled_back"), "{data}");
        assert_eq!(
            stored_ids(&backend).await,
            vec!["block:other", "block:root", "block:uiedit"],
            "the batch's create is undone and the other task's create survives"
        );
        assert_eq!(
            text_of(&backend, "block:other").await,
            format!("{KEYSTROKE}other")
        );
        assert!(
            data["lost_concurrent_writes"]
                .as_array()
                .expect("the report lists lost concurrent writes")
                .is_empty(),
            "{data}"
        );
    }

    /// A keystroke into a block the batch created cannot outlive the undo of
    /// that create. The report names it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_keystroke_into_a_block_the_batch_created_is_disclosed_as_lost() {
        let dir = tempfile::tempdir().expect("temp storage");
        let (engine, store, _projection, fired) =
            fresh_loro_engine_with_concurrent_writes(dir.path(), TypeInto::BatchCreatedBlock).await;
        let backend = backend_of(&store).await;
        seed_root(&backend).await;
        seed_other(&backend).await;
        let server = server(engine.clone());

        let err = dispatch_unadmitted(&server.service(), &create_then_fail())
            .await
            .expect_err("op 2 moves a block that does not exist");

        assert!(fired.load(std::sync::atomic::Ordering::SeqCst));
        let data = err.data.expect("the report carries its rows");
        assert_eq!(data["rollback"], serde_json::json!("rolled_back"), "{data}");
        let created = data["reverted"][0]["block"].clone();
        let lost: Vec<_> = data["lost_concurrent_writes"]
            .as_array()
            .expect("the report lists lost concurrent writes")
            .iter()
            .map(|w| w["block"].clone())
            .collect();
        assert_eq!(lost, vec![created], "{data}");
        assert!(
            err.message.contains("lost"),
            "the message must disclose the lost write: {}",
            err.message
        );
        assert_eq!(
            stored_ids(&backend).await,
            vec!["block:other", "block:root", "block:uiedit"]
        );
    }

    /// An op the gate admits and the engine then fails, with a peer's op
    /// imported inside the window: the undo takes back only the batch's own
    /// ops, so the peer's block survives.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_peers_write_inside_the_window_survives_the_rollback() {
        let dir = tempfile::tempdir().expect("temp storage");
        let (engine, store, _projection) = fresh_loro_engine(dir.path(), true).await;
        let backend = backend_of(&store).await;
        seed_root(&backend).await;
        backend
            .create_block_with_properties(
                EntityUri::no_parent(),
                BlockContent::text("anchor"),
                Some(EntityUri::block("anchor")),
                &HashMap::new(),
                &BlockEdges::default(),
            )
            .await
            .expect("seed the block op 2 moves");
        let server = server(engine.clone());

        let plan = labelled(PatchPlan {
            ops: vec![
                create(0, "first"),
                PatchOp::Move {
                    block_id: EntityUri::block("anchor"),
                    parent: PRef::Root,
                    after: None,
                },
            ],
            verify: Vec::new(),
            expected: Vec::new(),
            stays: Vec::new(),
            ..PatchPlan::default()
        });

        let err = apply_plan(&server.service(), None, &plan, &EntityUri::block("root"))
            .await
            .expect_err("op 2 fails after the peer's write landed");

        let data = err.data.expect("the report carries its rows");
        assert_eq!(data["rollback"], serde_json::json!("rolled_back"), "{data}");
        assert_eq!(data["partial_apply"], serde_json::json!(false));
        assert_eq!(
            stored_ids(&backend).await,
            vec!["block:anchor", "block:root", "block:theirs"],
            "our create is undone and the peer's block survives"
        );
    }
}

/// `dense_patch` is judged by the shape gate as ONE plan (Model.md invariant
/// 16): its end state must keep every tagged block in shape, its steps need
/// not.
#[cfg(test)]
mod dense_patch_shape_gate_tests {
    use std::collections::HashMap;

    use holon_api::BlockContent;
    use holon_api::BlockEdges;
    use holon_api::EntityUri;
    use holon_api::Value;
    use holon_api::repository::CoreOperations;
    use holon_loro::LoroBackend;
    use holon_loro::loro_document_store::DocScope;
    use rmcp::handler::server::wrapper::Parameters;

    use super::apply_plan;
    use super::engine_harness::fresh_loro_engine;
    use super::engine_harness::server;
    use crate::dense_patch::PatchOp;
    use crate::dense_patch::PatchPlan;
    use crate::dense_patch::Ref as PRef;
    use crate::types::DensePatchParams;
    use crate::types::DenseQueryParams;

    async fn put(
        backend: &LoroBackend,
        id: &str,
        parent: EntityUri,
        title: &str,
        props: &[(&str, &str)],
        tags: &[&str],
    ) {
        backend
            .create_block_with_properties(
                parent,
                BlockContent::text(title),
                Some(EntityUri::block(id)),
                &props
                    .iter()
                    .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
                    .collect::<HashMap<_, _>>(),
                &BlockEdges {
                    tags: tags.iter().map(|t| t.to_string()).collect(),
                    ..BlockEdges::default()
                },
            )
            .await
            .unwrap_or_else(|e| panic!("seed {id}: {e}"));
    }

    /// Two open decisions under `root`, each with ONE option: `d1` holds `a`,
    /// `d2` holds `c`. Written straight into the authority, which the gate
    /// never judges.
    async fn two_decisions(backend: &LoroBackend) {
        put(backend, "root", EntityUri::no_parent(), "root", &[], &[]).await;
        for (d, option, key) in [("d1", "o-a", "a"), ("d2", "o-c", "c")] {
            put(
                backend,
                d,
                EntityUri::block("root"),
                "Which store?",
                &[("task_state", "?"), ("task_state_category", "active")],
                &["decision"],
            )
            .await;
            put(
                backend,
                option,
                EntityUri::block(d),
                key,
                &[("option", key)],
                &[],
            )
            .await;
        }
    }

    async fn children(backend: &LoroBackend, parent: &str) -> Vec<String> {
        backend
            .list_children(EntityUri::block(parent).as_str())
            .await
            .expect("list children")
    }

    fn mv(block: &str, parent: &str, after: Option<&str>) -> PatchOp {
        PatchOp::Move {
            block_id: EntityUri::block(block),
            parent: PRef::Existing(EntityUri::block(parent)),
            after: after.map(|a| PRef::Existing(EntityUri::block(a))),
        }
    }

    /// Swapping the two options passes through `d2` with no option (DC1)
    /// after the first move; the plan's end state is legal, so it lands.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_batch_legal_only_as_a_whole_lands() {
        let dir = tempfile::tempdir().expect("temp storage");
        let (engine, store, projection) = fresh_loro_engine(dir.path(), false).await;
        let backend = LoroBackend::from_document(
            store.get_doc(DocScope::Global).await.expect("doc"),
            std::sync::Arc::new(holon_api::SystemClock),
        );
        two_decisions(&backend).await;
        projection.flush().await.expect("project the seed");
        let server = server(engine.clone());

        let plan = crate::dense_patch::labelled(PatchPlan {
            ops: vec![mv("o-c", "d1", Some("o-a")), mv("o-a", "d2", None)],
            ..PatchPlan::default()
        });
        apply_plan(&server.service(), None, &plan, &EntityUri::block("root"))
            .await
            .unwrap_or_else(|e| panic!("the swap ends legal and must land: {}", e.message));

        assert_eq!(
            children(&backend, "d1").await,
            vec!["block:o-c".to_string()]
        );
        assert_eq!(
            children(&backend, "d2").await,
            vec!["block:o-a".to_string()]
        );
    }

    /// The control: the same first move alone ends with `d2` optionless, is
    /// refused with its rule and writes nothing. Without it the swap above
    /// would also pass against a gate that judges nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_batch_that_ends_in_a_broken_decision_is_refused_and_writes_nothing() {
        let dir = tempfile::tempdir().expect("temp storage");
        let (engine, store, projection) = fresh_loro_engine(dir.path(), false).await;
        let backend = LoroBackend::from_document(
            store.get_doc(DocScope::Global).await.expect("doc"),
            std::sync::Arc::new(holon_api::SystemClock),
        );
        two_decisions(&backend).await;
        projection.flush().await.expect("project the seed");
        let server = server(engine.clone());

        let plan = crate::dense_patch::labelled(PatchPlan {
            ops: vec![mv("o-c", "d1", Some("o-a"))],
            ..PatchPlan::default()
        });
        let err = apply_plan(&server.service(), None, &plan, &EntityUri::block("root"))
            .await
            .expect_err("d2 ends with no option");
        assert!(err.message.contains("DC1"), "{}", err.message);
        assert_eq!(
            children(&backend, "d2").await,
            vec!["block:o-c".to_string()]
        );
    }

    fn text_of(result: &rmcp::model::CallToolResult) -> String {
        match &result.content[0].raw {
            rmcp::model::RawContent::Text(t) => t.text.clone(),
            other => panic!("expected a text result, got {other:?}"),
        }
    }

    /// The creation route the D231.a refusal names: the decision and its
    /// options written by one `dense_patch`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_legal_decision_is_created_by_one_dense_patch() {
        let dir = tempfile::tempdir().expect("temp storage");
        let (engine, store, projection) = fresh_loro_engine(dir.path(), false).await;
        let backend = LoroBackend::from_document(
            store.get_doc(DocScope::Global).await.expect("doc"),
            std::sync::Arc::new(holon_api::SystemClock),
        );
        // A projection renders under its roots' parent; the sentinel cannot be
        // one.
        put(&backend, "page", EntityUri::no_parent(), "page", &[], &[]).await;
        put(&backend, "root", EntityUri::block("page"), "root", &[], &[]).await;
        // The patch reads its writes back from the projection.
        let flusher = {
            let projection = projection.clone();
            tokio::spawn(async move {
                loop {
                    projection.flush().await.expect("project the store");
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
        };
        super::engine_harness::await_projected(&engine, &["block:root"]).await;
        let server = server(engine.clone());

        let queried = server
            .dense_query(Parameters(DenseQueryParams {
                query: "SELECT * FROM block WHERE id = 'block:root'".to_string(),
                language: "holon_sql".to_string(),
                params: HashMap::new(),
                context_id: None,
                context_parent_id: None,
            }))
            .await
            .expect("dense_query");
        let queried: serde_json::Value =
            serde_json::from_str(&text_of(&queried)).expect("dense_query output is JSON");
        let handle = queried["projection_handle"]
            .as_str()
            .expect("a projection handle")
            .to_string();
        let text = format!(
            "{}\n** ? Which store? :decision:\n:PROPERTIES:\n:choose: 1\n:END:\n\
             *** Loro\n:PROPERTIES:\n:option: loro\n:END:\n\
             *** Turso\n:PROPERTIES:\n:option: turso\n:END:\n",
            queried["dense_org"]
                .as_str()
                .expect("dense text")
                .trim_end()
        );
        server
            .dense_patch(Parameters(DensePatchParams {
                handle,
                text,
                delete: Vec::new(),
                dry_run: false,
            }))
            .await
            .unwrap_or_else(|e| panic!("a legal decision must land: {}", e.message));
        flusher.abort();

        let under_root = children(&backend, "root").await;
        assert_eq!(under_root.len(), 1, "{under_root:?}");
        let decision = backend
            .get_block(&under_root[0])
            .await
            .expect("the new decision");
        let options = backend
            .get_blocks(
                backend
                    .list_children(&under_root[0])
                    .await
                    .expect("options"),
            )
            .await
            .expect("the new options");
        holon_api::decision_block::parse(&decision, &options)
            .unwrap_or_else(|e| panic!("the created subtree is a decision: {e}"));
    }
}

/// `split_block`, `join_block` and `delete_subtree` read and write through the
/// structural provider's cell registry, which the shape gate's simulator does
/// not have. On a decision's options, what each authority stores must still
/// be what the simulator predicted.
#[cfg(test)]
mod shape_sim_cell_branch_tests {
    use std::collections::HashMap;

    use holon::api::BackendEngine;
    use holon_api::BlockContent;
    use holon_api::BlockEdges;
    use holon_api::EntityName;
    use holon_api::EntityUri;
    use holon_api::OpOrigin;
    use holon_api::Value;
    use holon_core::shape_gate::ShapeAudit;
    use holon_core::storage::types::StorageEntity;
    use holon_loro::LoroBackend;
    use holon_loro::loro_document_store::DocScope;
    use holon_turso::schema_module::SchemaModule;
    use holon_turso::schema_modules::BlockSchemaModule;

    use super::engine_harness::await_projected;
    use super::engine_harness::child_ids;
    use super::engine_harness::fresh_loro_engine;

    const OPTIONS: [(&str, &str, &str); 3] = [
        ("block:o-a", "alpha", "a"),
        ("block:o-b", "beta", "b"),
        ("block:o-c", "gamma", "c"),
    ];

    /// `engine_harness::fresh_engine` with the production block CRUD provider,
    /// which writes `tags` to its edge table.
    async fn sql_only_engine() -> std::sync::Arc<BackendEngine> {
        use fluxdi::Module;
        holon::di::create_backend_engine_with_extras(
            ":memory:".into(),
            holon::di::DatabaseRole::DurableStore,
            std::sync::Arc::new(holon_conditions::ConditionBus::new()),
            Default::default(),
            std::sync::Arc::new(holon_api::SystemClock),
            |injector| {
                holon_loro_wiring::EventInfraModule
                    .configure(injector)
                    .map_err(|e| anyhow::anyhow!("configure EventInfraModule: {e}"))?;
                injector.provide_into_set::<dyn holon_core::OperationProvider>(
                    fluxdi::Provider::root(|resolver| {
                        let db = resolver
                            .resolve::<dyn holon::di::DbHandleProvider>()
                            .handle();
                        std::sync::Arc::new(holon::core::SqlOperationProvider::with_edge_fields(
                            db,
                            holon::storage::BLOCK_WRITE_TABLE.to_string(),
                            "block".to_string(),
                            "block".to_string(),
                            BlockSchemaModule.edge_fields(),
                            std::sync::Arc::new(holon_api::SystemClock),
                        ))
                            as std::sync::Arc<dyn holon_core::OperationProvider>
                    }),
                );
                Ok(())
            },
            |_| async {},
        )
        .await
        .map(|(engine, _)| engine)
        .expect("SqlOnly DI graph must build")
    }

    fn s(v: &str) -> Value {
        Value::String(v.to_string())
    }

    async fn seed_sql(engine: &BackendEngine) {
        let create = |id: &str, parent: &str, content: &str, props: &[(&str, &str)]| {
            let mut p: StorageEntity = HashMap::new();
            p.insert("id".into(), s(id));
            p.insert("parent_id".into(), s(parent));
            p.insert("content".into(), s(content));
            p.insert(
                "properties".into(),
                Value::Object(props.iter().map(|(k, v)| (k.to_string(), s(v))).collect()),
            );
            p
        };
        let mut decision = create("block:d", "block:page", "Which store?", &[]);
        decision.insert("task_state".into(), s("?"));
        decision.insert("tags".into(), Value::Array(vec![s("decision")]));
        let mut rows = vec![
            create("block:page", "sentinel:no_parent", "page", &[]),
            decision,
        ];
        for (id, label, key) in OPTIONS {
            rows.push(create(id, "block:d", label, &[("option", key)]));
        }
        for params in rows {
            engine
                .execute_operation(&EntityName::new("block"), "create", params, OpOrigin::Sync)
                .await
                .unwrap_or_else(|e| panic!("seed: {e:#}"));
        }
        await_projected(
            engine,
            &[
                "block:page",
                "block:d",
                "block:o-a",
                "block:o-b",
                "block:o-c",
            ],
        )
        .await;
    }

    async fn seed_loro(backend: &LoroBackend) {
        let put =
            |id: &str, parent: EntityUri, title: &str, props: &[(&str, &str)], tags: &[&str]| {
                let props: HashMap<String, Value> =
                    props.iter().map(|(k, v)| (k.to_string(), s(v))).collect();
                let edges = BlockEdges {
                    tags: tags.iter().map(|t| t.to_string()).collect(),
                    ..BlockEdges::default()
                };
                let id = EntityUri::parse(id).expect("a schemed block id");
                let title = title.to_string();
                async move {
                    backend
                        .create_block_with_properties(
                            parent,
                            BlockContent::text(title),
                            Some(id.clone()),
                            &props,
                            &edges,
                        )
                        .await
                        .unwrap_or_else(|e| panic!("seed {id}: {e}"));
                }
            };
        put("block:page", EntityUri::no_parent(), "page", &[], &[]).await;
        put(
            "block:d",
            EntityUri::block("page"),
            "Which store?",
            &[("task_state", "?"), ("task_state_category", "active")],
            &["decision"],
        )
        .await;
        for (id, label, key) in OPTIONS {
            put(id, EntityUri::block("d"), label, &[("option", key)], &[]).await;
        }
    }

    /// Run one structural op as the user and require the shape audit to have
    /// compared it with no divergence.
    async fn judged(engine: &BackendEngine, op: &str, params: &[(&str, Value)]) {
        let audit = ShapeAudit::global();
        let before = audit.log();
        engine
            .execute_operation(
                &EntityName::new("block"),
                op,
                params
                    .iter()
                    .map(|(k, v)| ((*k).into(), v.clone()))
                    .collect(),
                OpOrigin::User,
            )
            .await
            .unwrap_or_else(|e| panic!("{op} on an option is legal: {e:#}"));
        let after = audit.log();
        assert!(
            after.compared > before.compared,
            "{op} touched the decision, so the audit must compare it"
        );
        assert_eq!(
            after.divergences[before.divergences.len()..],
            [] as [String; 0],
            "{op}: the authority stored something other than the simulator predicted"
        );
    }

    /// `projection` is the Loro engine's projection into `block_raw`, which
    /// `child_ids` reads.
    async fn split_join_delete(
        engine: &BackendEngine,
        projection: Option<&dyn holon_core::DownstreamProjection>,
    ) {
        ShapeAudit::global().enable();
        judged(
            engine,
            "split_block",
            &[("id", s("block:o-a")), ("position", Value::Integer(2))],
        )
        .await;
        if let Some(projection) = projection {
            projection.flush().await.expect("project the split");
        }
        let born: Vec<String> = child_ids(engine, "block:d")
            .await
            .into_iter()
            .filter(|id| !OPTIONS.iter().any(|(o, _, _)| o == id))
            .collect();
        let [born] = born.as_slice() else {
            panic!("the split makes exactly one new option-less child: {born:?}");
        };
        judged(
            engine,
            "join_block",
            &[("id", s(born)), ("position", Value::Integer(0))],
        )
        .await;
        judged(engine, "delete_subtree", &[("id", s("block:o-c"))]).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_simulator_predicts_the_sql_only_cell_branch() {
        let engine = sql_only_engine().await;
        seed_sql(&engine).await;
        split_join_delete(&engine, None).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_simulator_predicts_the_loro_cell_branch() {
        let dir = tempfile::tempdir().expect("temp storage");
        let (engine, store, projection) = fresh_loro_engine(dir.path(), false).await;
        let backend = LoroBackend::from_document(
            store.get_doc(DocScope::Global).await.expect("doc"),
            std::sync::Arc::new(holon_api::SystemClock),
        );
        seed_loro(&backend).await;
        projection.flush().await.expect("project the seed");
        split_join_delete(&engine, Some(projection.as_ref())).await;
    }
}

/// `dense_patch` reads its own result back: a patch the store does not show as
/// the agent wrote it is taken back and named, never reported as applied.
#[cfg(test)]
mod dense_patch_readback_tests {
    use std::collections::HashMap;

    use holon_api::BlockContent;
    use holon_api::BlockEdges;
    use holon_api::EntityUri;
    use holon_api::repository::CoreOperations;
    use holon_api::repository::Traversal;
    use holon_loro::LoroBackend;
    use holon_loro::loro_document_store::DocScope;
    use rmcp::handler::server::wrapper::Parameters;

    use super::engine_harness::await_projected;
    use super::engine_harness::fresh_loro_engine_rewriting_content;
    use super::engine_harness::server;
    use crate::types::DensePatchParams;
    use crate::types::DenseQueryParams;

    fn json_of(result: &rmcp::model::CallToolResult) -> serde_json::Value {
        let text = match &result.content[0].raw {
            rmcp::model::RawContent::Text(t) => t.text.clone(),
            other => panic!("expected a text result, got {other:?}"),
        };
        serde_json::from_str(&text).expect("tool output is JSON")
    }

    /// A move that lands among the right siblings but in the wrong place does
    /// not read back as the edited text.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_move_that_lands_in_the_wrong_position_is_rolled_back_by_name() {
        let dir = tempfile::tempdir().expect("temp storage");
        let (engine, store, projection) =
            super::engine_harness::fresh_loro_engine_dropping_move_anchors(dir.path()).await;
        let backend = LoroBackend::from_document(
            store.get_doc(DocScope::Global).await.expect("global doc"),
            std::sync::Arc::new(holon_api::SystemClock),
        );
        backend
            .create_block_with_properties(
                EntityUri::no_parent(),
                BlockContent::text("root"),
                Some(EntityUri::block("root")),
                &HashMap::new(),
                &BlockEdges::default(),
            )
            .await
            .expect("seed the root");
        for id in ["a", "b", "c"] {
            backend
                .create_block_with_properties(
                    EntityUri::block("root"),
                    BlockContent::text(id),
                    Some(EntityUri::block(id)),
                    &HashMap::new(),
                    &BlockEdges::default(),
                )
                .await
                .expect("seed a child");
        }
        let flusher = {
            let projection = projection.clone();
            tokio::spawn(async move {
                loop {
                    projection.flush().await.expect("project the store");
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
        };
        await_projected(&engine, &["block:a", "block:b", "block:c"]).await;
        let server = server(engine.clone());
        let projected = json_of(
            &server
                .dense_query(Parameters(DenseQueryParams {
                    query: "SELECT * FROM block WHERE parent_id = 'block:root' ORDER BY sort_key"
                        .to_string(),
                    language: "holon_sql".to_string(),
                    params: HashMap::new(),
                    context_id: None,
                    context_parent_id: None,
                }))
                .await
                .expect("dense_query"),
        );
        let dense = projected["dense_org"].as_str().expect("dense_org");
        let first = dense
            .lines()
            .find(|l| l.starts_with("* "))
            .expect("a first row")
            .to_string();
        let moved = format!(
            "{}\n{first}\n",
            dense.replacen(&format!("{first}\n"), "", 1).trim_end()
        );
        let err = server
            .dense_patch(Parameters(DensePatchParams {
                handle: projected["projection_handle"]
                    .as_str()
                    .expect("handle")
                    .to_string(),
                text: moved.clone(),
                delete: Vec::new(),
                dry_run: false,
            }))
            .await
            .expect_err("the moved row lands in the wrong place, so it does not read back");
        flusher.abort();
        assert!(
            err.message.contains("ROLLED BACK") && err.message.contains("{#0}"),
            "the refusal must say it rolled back and name the row: {}\n{moved}",
            err.message
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_patch_that_does_not_read_back_as_edited_is_rolled_back_by_name() {
        let dir = tempfile::tempdir().expect("temp storage");
        let (engine, store, projection) = fresh_loro_engine_rewriting_content(dir.path()).await;
        let backend = LoroBackend::from_document(
            store.get_doc(DocScope::Global).await.expect("global doc"),
            std::sync::Arc::new(holon_api::SystemClock),
        );
        for (parent, content, id) in [
            (EntityUri::no_parent(), "root", "root"),
            (EntityUri::block("root"), "Head", "kid"),
        ] {
            backend
                .create_block_with_properties(
                    parent,
                    BlockContent::text(content),
                    Some(EntityUri::block(id)),
                    &HashMap::new(),
                    &BlockEdges::default(),
                )
                .await
                .expect("seed a block");
        }
        // The harness projection is a pull; the app's sync loop pushes it.
        let flusher = {
            let projection = projection.clone();
            tokio::spawn(async move {
                loop {
                    projection.flush().await.expect("project the store");
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
        };
        await_projected(&engine, &["block:kid"]).await;
        let server = server(engine.clone());

        let projected = json_of(
            &server
                .dense_query(Parameters(DenseQueryParams {
                    query: "SELECT * FROM block WHERE parent_id = 'block:root' ORDER BY sort_key"
                        .to_string(),
                    language: "holon_sql".to_string(),
                    params: HashMap::new(),
                    context_id: None,
                    context_parent_id: None,
                }))
                .await
                .expect("dense_query"),
        );
        let dense = projected["dense_org"].as_str().expect("dense_org");
        assert!(dense.contains("* Head {#0}"), "the row is shown: {dense}");
        let started = std::time::Instant::now();
        let err = server
            .dense_patch(Parameters(DensePatchParams {
                handle: projected["projection_handle"]
                    .as_str()
                    .expect("handle")
                    .to_string(),
                text: dense.replacen("* Head {#0}", "* Renamed {#0}", 1),
                delete: Vec::new(),
                dry_run: false,
            }))
            .await
            .expect_err("the store reads back `Renamed (rewritten)`, which is not the edited row");
        let answered_after = started.elapsed();
        flusher.abort();
        holon_api::duration_budget::DurationBudget::small(
            "inexact apply answer",
            std::time::Duration::from_secs(5),
        )
        .check(answered_after)
        .expect("an inexact apply answers within the 5 s limit");

        assert!(
            err.message.contains("ROLLED BACK") && err.message.contains("{#0}"),
            "the refusal must say it rolled back and name the row: {}",
            err.message
        );
        let kid = backend
            .get_all_blocks(Traversal::ALL)
            .await
            .expect("read the vault tree")
            .into_iter()
            .find(|b| b.id == EntityUri::block("kid"))
            .expect("the row is still there");
        assert_eq!(
            kid.content, "Head",
            "the rewritten write must be taken back"
        );
    }
}

/// A row's writes are separate ops: when a later write of the row fails after
/// its state write landed, the state write is taken back and reported.
#[cfg(test)]
mod dense_patch_row_rollback_tests {
    use std::collections::HashMap;

    use holon_api::BlockContent;
    use holon_api::BlockEdges;
    use holon_api::EntityUri;
    use holon_api::repository::CoreOperations;
    use holon_api::repository::Traversal;
    use holon_api::types::TaskState;
    use holon_loro::LoroBackend;
    use holon_loro::loro_document_store::DocScope;

    use super::apply_plan;
    use super::engine_harness::fresh_loro_engine_failing_content;
    use super::engine_harness::server;
    use crate::dense_patch::PatchOp;
    use crate::dense_patch::PatchPlan;
    use crate::dense_patch::labelled;

    #[tokio::test(flavor = "multi_thread")]
    async fn a_content_write_that_fails_after_the_state_write_rolls_the_row_back() {
        let dir = tempfile::tempdir().expect("temp storage");
        let (engine, store) = fresh_loro_engine_failing_content(dir.path()).await;
        let backend = LoroBackend::from_document(
            store.get_doc(DocScope::Global).await.expect("global doc"),
            std::sync::Arc::new(holon_api::SystemClock),
        );
        for (parent, content, id) in [
            (EntityUri::no_parent(), "root", "root"),
            (EntityUri::block("root"), "Head", "kid"),
        ] {
            backend
                .create_block_with_properties(
                    parent,
                    BlockContent::text(content),
                    Some(EntityUri::block(id)),
                    &HashMap::new(),
                    &BlockEdges::default(),
                )
                .await
                .expect("seed a block");
        }
        let server = server(engine.clone());
        let kid = EntityUri::block("kid");
        let plan = labelled(PatchPlan {
            ops: vec![
                PatchOp::SetState {
                    block_id: kid.clone(),
                    task_state: Some(TaskState::active("TODO")),
                },
                PatchOp::SetContent {
                    block_id: kid.clone(),
                    content: crate::dense_patch::RowContent {
                        text: "Renamed".to_string(),
                        ..Default::default()
                    },
                },
            ],
            verify: Vec::new(),
            expected: Vec::new(),
            stays: Vec::new(),
            ..PatchPlan::default()
        });

        let err = apply_plan(&server.service(), None, &plan, &EntityUri::block("root"))
            .await
            .expect_err("the content write is refused");

        assert!(
            err.message.contains("ROLLED BACK") && err.message.contains("op 2 of 2"),
            "the report must say the row's first write was undone: {}",
            err.message
        );
        let data = err.data.expect("the report carries its rows");
        assert_eq!(data["reverted"][0]["op"], serde_json::json!("set_state"));
        assert_eq!(data["failed"]["op"], serde_json::json!("set_content"));
        let stored = backend
            .get_all_blocks(Traversal::ALL)
            .await
            .expect("read the vault tree")
            .into_iter()
            .find(|b| b.id == kid)
            .expect("the row is still there");
        assert_eq!(
            stored.properties.get("task_state"),
            None,
            "the state write must be taken back: {:?}",
            stored.properties
        );
    }
}

/// The post-apply check judges each written row as its org file holds it, and
/// a check that cannot finish takes the writes back like a mismatch.
#[cfg(test)]
mod dense_patch_file_check_tests {
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::Arc;

    use async_trait::async_trait;
    use holon_api::Block;
    use holon_api::BlockContent;
    use holon_api::BlockEdges;
    use holon_api::EntityUri;
    use holon_api::repository::CoreOperations;
    use holon_api::repository::Traversal;
    use holon_core::FileFormatParseResult;
    use holon_filesystem::BlockReader;
    use holon_filesystem::DocumentManager;
    use holon_filesystem::WritebackRenderer;
    use holon_loro::LoroBackend;
    use holon_loro::loro_document_store::DocScope;
    use holon_org_format::TaskKeywordVocabulary;
    use holon_org_format::parse_dense;

    use super::OrgFiles;
    use super::apply_plan;
    use super::engine_harness::fresh_loro_engine;
    use super::engine_harness::server;
    use super::held_mismatches;
    use crate::dense_patch::ExpectedRow;
    use crate::dense_patch::PatchOp;
    use crate::dense_patch::PatchPlan;
    use crate::dense_patch::Ref as PRef;
    use crate::dense_patch::RowView;
    use crate::dense_patch::labelled;
    use crate::dense_projection::DocVocabularies;
    use crate::dense_projection::Projection;
    use crate::dense_projection::build_projection;

    const FILE: &str = "#+ID: page\n* Plan\n:PROPERTIES:\n:ID: plan\n:END:\nold line\n";

    fn held(source: &str) -> FileFormatParseResult {
        let parsed = holon_org_format::parse_org_file(
            Path::new("/vault/page.org"),
            source,
            &EntityUri::no_parent(),
            Path::new("/vault"),
        )
        .expect("the file parses");
        FileFormatParseResult {
            document: parsed.document,
            blocks: parsed.blocks,
            blocks_needing_ids: Vec::new(),
            typed_rows: Vec::new(),
        }
    }

    #[test]
    fn a_row_its_file_holds_otherwise_than_edited_is_a_mismatch() {
        let file = held(FILE);
        let built = build_projection(
            file.blocks.clone(),
            &DocVocabularies::Uniform(TaskKeywordVocabulary::default()),
        )
        .expect("projection builds");
        let projection = Projection::new("test".into(), &built);
        let edited = built.dense_text.replacen("old line", "new line", 1);
        let plan = crate::dense_patch::plan_patch(
            &projection,
            &edited,
            &parse_dense(&edited).expect("edited text parses"),
            &[],
        )
        .expect("a body edit plans");
        let ids = vec!["block:plan".to_string()];
        let stored = HashMap::from([(ids[0].clone(), file.blocks[0].clone())]);
        let resolve = |r: &PRef| match r {
            PRef::Existing(id) => id.as_str().to_string(),
            other => panic!("no {other:?} in this plan"),
        };

        let stale =
            held_mismatches(&plan, &ids, &[0], &file, &[], &stored, &resolve).expect("projects");
        assert!(
            stale.len() == 1 && stale[0].contains("{#0}") && stale[0].contains("old line"),
            "the file still holds the old body: {stale:?}"
        );
        let written = held(&FILE.replace("old line", "new line"));
        let exact =
            held_mismatches(&plan, &ids, &[0], &written, &[], &stored, &resolve).expect("projects");
        assert!(exact.is_empty(), "the file holds the edit: {exact:?}");
        let with_loss = |kind| {
            let loss = holon_api::RenderLoss {
                block: EntityUri::block("plan"),
                field: "count".to_string(),
                value: "42".to_string(),
                kind,
            };
            held_mismatches(&plan, &ids, &[0], &written, &[loss], &stored, &resolve)
                .expect("projects")
        };
        let lossy = with_loss(holon_api::LossKind::NoHeadlineDrawerKey);
        assert!(
            lossy.len() == 1 && lossy[0].contains("count \"42\""),
            "a render loss of the row is a mismatch: {lossy:?}"
        );
        let number = with_loss(holon_api::LossKind::NotText);
        assert!(
            number.is_empty(),
            "an edit of a block with a number property goes through: {number:?}"
        );
    }

    /// The store leg checks the stored category against the row's own ring:
    /// the dense text shows only the keyword.
    #[test]
    fn a_stored_category_its_ring_does_not_give_is_a_mismatch() {
        use holon_api::TaskState;
        use holon_org_format::OrgBlockExt;

        let ring = DocVocabularies::Uniform(TaskKeywordVocabulary::new(
            vec!["TODO".to_string()],
            vec!["SHIPPED".to_string()],
        ));
        let mut block = Block::new_text(
            EntityUri::block("plan"),
            EntityUri::block("page"),
            "Plan".to_string(),
        );
        block.set_task_state(Some(TaskState::done("SHIPPED")));
        assert_eq!(super::stored_category_mismatch(&block, &ring), None);
        block.set_task_state(Some(TaskState::active("SHIPPED")));
        let why = super::stored_category_mismatch(&block, &ring).expect("a mismatch");
        assert!(why.contains("SHIPPED") && why.contains("done"), "{why}");
    }

    struct NoReads;

    #[async_trait]
    impl BlockReader for NoReads {
        async fn get_blocks(&self, _: &EntityUri) -> anyhow::Result<Vec<Block>> {
            unimplemented!("the check fails before it renders")
        }

        async fn doc_block_topology(
            &self,
            _: &EntityUri,
        ) -> anyhow::Result<Vec<(EntityUri, EntityUri)>> {
            unimplemented!("the check fails before it renders")
        }

        async fn get_block_authoritative(&self, _: &EntityUri) -> anyhow::Result<Option<Block>> {
            unimplemented!("the check fails before it renders")
        }

        async fn iter_documents_with_blocks(&self) -> anyhow::Result<Vec<(EntityUri, Vec<Block>)>> {
            unimplemented!("the check fails before it renders")
        }
    }

    #[async_trait]
    impl DocumentManager for NoReads {
        async fn find_by_parent_and_name(
            &self,
            _: &EntityUri,
            _: &str,
        ) -> anyhow::Result<Option<Block>> {
            unimplemented!("the check fails before it renders")
        }

        async fn create(&self, _: Block) -> anyhow::Result<Block> {
            unimplemented!("the check fails before it renders")
        }

        async fn get_by_id(&self, _: &EntityUri) -> anyhow::Result<Option<Block>> {
            unimplemented!("the check fails before it renders")
        }

        async fn update_metadata(&self, _: &Block) -> anyhow::Result<()> {
            unimplemented!("the check fails before it renders")
        }
    }

    /// Two pages with one title, neither with a registered alias.
    struct TwinPages;

    #[async_trait]
    impl DocumentManager for TwinPages {
        async fn find_by_parent_and_name(
            &self,
            _: &EntityUri,
            _: &str,
        ) -> anyhow::Result<Option<Block>> {
            unimplemented!("routing reads pages by id")
        }

        async fn create(&self, _: Block) -> anyhow::Result<Block> {
            unimplemented!("routing writes nothing")
        }

        async fn get_by_id(&self, id: &EntityUri) -> anyhow::Result<Option<Block>> {
            Ok(["block:twin-a", "block:twin-b"]
                .contains(&id.as_str())
                .then(|| {
                    let mut page =
                        Block::new_text(id.clone(), EntityUri::no_parent(), "Twin".to_string());
                    page.set_page(true);
                    page
                }))
        }

        async fn update_metadata(&self, _: &Block) -> anyhow::Result<()> {
            unimplemented!("routing writes nothing")
        }
    }

    /// With no alias a row's file is its page's name-chain file, as
    /// write-back routes it. Two pages with one title route to one path, but
    /// each keeps its own document: the check renders a document's own blocks,
    /// and the path only picks the format.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_page_with_no_alias_is_routed_by_its_name_chain() {
        let dir = tempfile::tempdir().expect("temp storage");
        let (engine, _store, _projection) = fresh_loro_engine(dir.path(), false).await;
        let server = server(engine);
        let files = OrgFiles {
            renderer: Arc::new(WritebackRenderer::new(
                Arc::new(NoReads),
                Arc::new(TwinPages),
                Arc::new(holon_core::FormatRegistry::new(Vec::new()).expect("no adapters")),
            )),
            documents: None,
            root: Some(dir.path().to_path_buf()),
        };
        let a = files
            .file_of(&server.service(), "block:twin-a")
            .await
            .expect("routed");
        let b = files
            .file_of(&server.service(), "block:twin-b")
            .await
            .expect("routed");
        assert_eq!(a.1, dir.path().join("Twin.org"));
        assert_eq!(a.1, b.1, "one title, one name-chain file");
        assert_eq!(
            (a.0, b.0),
            (EntityUri::block("twin-a"), EntityUri::block("twin-b")),
            "each keeps its own document"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_check_that_cannot_finish_rolls_the_writes_back() {
        let dir = tempfile::tempdir().expect("temp storage");
        let (engine, store, projection) = fresh_loro_engine(dir.path(), false).await;
        let backend = LoroBackend::from_document(
            store.get_doc(DocScope::Global).await.expect("global doc"),
            std::sync::Arc::new(holon_api::SystemClock),
        );
        backend
            .create_block_with_properties(
                EntityUri::no_parent(),
                BlockContent::text("root"),
                Some(EntityUri::block("root")),
                &HashMap::new(),
                &BlockEdges::default(),
            )
            .await
            .expect("seed the root block");
        let flusher = {
            let projection = projection.clone();
            tokio::spawn(async move {
                loop {
                    projection.flush().await.expect("project the store");
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
        };
        let server = server(engine.clone());
        let plan = labelled(PatchPlan {
            ops: vec![PatchOp::Create {
                temp: 0,
                parent: PRef::Root,
                after: None,
                content: crate::dense_patch::RowContent {
                    text: "first".to_string(),
                    ..Default::default()
                },
                task_state: None,
                attributes: Default::default(),
                carriers: Vec::new(),
            }],
            verify: Vec::new(),
            expected: vec![ExpectedRow {
                label: "new row \"first\"".to_string(),
                block: PRef::New(0),
                place: Some((PRef::Root, None)),
                view: RowView {
                    title: "first".to_string(),
                    ..RowView::default()
                },
            }],
            stays: Vec::new(),
            ..PatchPlan::default()
        });
        // No vault root: the check cannot find the file.
        let files = OrgFiles {
            renderer: Arc::new(WritebackRenderer::new(
                Arc::new(NoReads),
                Arc::new(NoReads),
                Arc::new(holon_core::FormatRegistry::new(Vec::new()).expect("no adapters")),
            )),
            documents: None,
            root: None,
        };

        let err = apply_plan(
            &server.service(),
            Some(&files),
            &plan,
            &EntityUri::block("root"),
        )
        .await
        .expect_err("an unverified write is taken back");
        flusher.abort();

        assert!(
            err.message.contains("ROLLED BACK")
                && err.message.contains("no row is verified")
                && err.message.contains("vault root"),
            "{}",
            err.message
        );
        let ids: Vec<String> = backend
            .get_all_blocks(Traversal::ALL)
            .await
            .expect("read the vault tree")
            .into_iter()
            .map(|b| b.id.to_string())
            .collect();
        assert_eq!(
            ids,
            vec!["block:root".to_string()],
            "the create is taken back"
        );
    }
}

/// The engine classifies a task keyword against the ring of the document
/// holding the block in the WRITE AUTHORITY. The harness projection is a pull,
/// so without a flush it still shows the tree as it was before a move.
#[cfg(test)]
mod task_category_authority_tests {
    use holon_api::EntityName;
    use holon_api::EntityUri;
    use holon_api::OpOrigin;
    use holon_api::TaskState;
    use holon_api::Value;
    use holon_api::repository::CoreOperations;
    use holon_loro::LoroBackend;
    use holon_loro::loro_document_store::DocScope;

    use super::engine_harness::fresh_loro_engine;

    async fn op(engine: &holon::api::BackendEngine, name: &str, params: &[(&str, Value)]) {
        let params: holon_api::StorageEntity = params
            .iter()
            .map(|(k, v)| ((*k).into(), v.clone()))
            .collect();
        engine
            .execute_operation(&EntityName::new("block"), name, params, OpOrigin::User)
            .await
            .unwrap_or_else(|e| panic!("{name}: {e:#}"));
    }

    fn text(s: &str) -> Value {
        Value::String(s.to_string())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_state_written_right_after_a_move_takes_the_new_documents_category() {
        let dir = tempfile::tempdir().expect("temp storage");
        let (engine, store, projection) = fresh_loro_engine(dir.path(), false).await;
        for (page, ring) in [
            (
                "block:closing",
                vec![TaskState::active("TODO"), TaskState::done("CANCELLED")],
            ),
            (
                "block:triage",
                vec![
                    TaskState::active("TODO"),
                    TaskState::active("CANCELLED"),
                    TaskState::done("DONE"),
                ],
            ),
        ] {
            op(
                &engine,
                "create",
                &[
                    ("id", text(page)),
                    ("parent_id", text(EntityUri::no_parent().as_str())),
                    ("content", text(page)),
                ],
            )
            .await;
            op(
                &engine,
                "set_field",
                &[
                    ("id", text(page)),
                    ("field", text("todo_keywords")),
                    (
                        "value",
                        text(&serde_json::to_string(&ring).expect("TaskState serializes")),
                    ),
                ],
            )
            .await;
            op(
                &engine,
                "add_tag",
                &[("id", text(page)), ("tag", text("Page"))],
            )
            .await;
        }
        op(
            &engine,
            "create",
            &[
                ("id", text("block:x")),
                ("parent_id", text("block:closing")),
                ("content", text("Move me")),
                ("task_state", text("CANCELLED")),
            ],
        )
        .await;
        projection.flush().await.expect("project the store");

        op(
            &engine,
            "move_block",
            &[("id", text("block:x")), ("parent_id", text("block:triage"))],
        )
        .await;
        op(
            &engine,
            "set_field",
            &[
                ("id", text("block:x")),
                ("field", text("task_state")),
                ("value", text("CANCELLED")),
            ],
        )
        .await;

        let backend = LoroBackend::from_document(
            store.get_doc(DocScope::Global).await.expect("global doc"),
            std::sync::Arc::new(holon_api::SystemClock),
        );
        let x = backend
            .get_block("block:x")
            .await
            .expect("the block is in the authority");
        assert_eq!(
            x.properties
                .get("task_state_category")
                .and_then(|v| v.as_string()),
            Some("active"),
            "CANCELLED is active in the document the block now sits in: {:?}",
            x.properties
        );
    }
}

#[cfg(test)]
mod dense_patch_sibling_work_tests {
    use std::collections::HashMap;

    use rmcp::handler::server::wrapper::Parameters;

    use super::engine_harness::await_projected;
    use super::engine_harness::fresh_engine;
    use super::engine_harness::seed_row;
    use super::engine_harness::server;
    use crate::dense_patch::MAX_SIBLING_WORK_PER_PATCH;
    use crate::types::DensePatchParams;
    use crate::types::DenseQueryParams;

    const SIBLINGS: usize = 1000;

    fn json_of(result: &rmcp::model::CallToolResult) -> serde_json::Value {
        let text = match &result.content[0].raw {
            rmcp::model::RawContent::Text(t) => t.text.clone(),
            other => panic!("expected a text result, got {other:?}"),
        };
        serde_json::from_str(&text).expect("tool output is JSON")
    }

    async fn query(server: &super::HolonMcpServer) -> (String, String) {
        let projected = json_of(
            &server
                .dense_query(Parameters(DenseQueryParams {
                    query: "SELECT * FROM block WHERE parent_id = 'block:root' ORDER BY sort_key"
                        .to_string(),
                    language: "holon_sql".to_string(),
                    params: HashMap::new(),
                    context_id: None,
                    context_parent_id: None,
                }))
                .await
                .expect("dense_query"),
        );
        (
            projected["projection_handle"]
                .as_str()
                .expect("handle")
                .to_string(),
            projected["dense_org"]
                .as_str()
                .expect("dense_org")
                .to_string(),
        )
    }

    /// `dense` with its first `count` rows in reverse order.
    fn reversed(dense: &str, count: usize) -> String {
        let lines: Vec<&str> = dense.lines().collect();
        let first = lines
            .iter()
            .position(|l| l.starts_with('*'))
            .expect("a row");
        let mut rows = lines[first..].to_vec();
        rows[..count].reverse();
        let mut text = lines[..first].to_vec();
        text.extend(rows);
        text.join("\n") + "\n"
    }

    /// Each row a patch moves costs the rows its parent holds: past
    /// `MAX_SIBLING_WORK_PER_PATCH` the patch is refused by the row crossing
    /// the bound before any write, in a session that syncs no org files.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_patch_over_the_sibling_work_bound_is_refused_by_the_row_crossing_it() {
        let engine = fresh_engine().await;
        seed_row(&engine, "block:root", "sentinel:no_parent", "root").await;
        for i in 0..SIBLINGS {
            seed_row(
                &engine,
                &format!("block:r{i}"),
                "block:root",
                &format!("r{i}"),
            )
            .await;
        }
        await_projected(
            &engine,
            &["block:root", &format!("block:r{}", SIBLINGS - 1)],
        )
        .await;
        let server = server(engine.clone());
        assert!(
            server.org_files().is_none(),
            "this session syncs no org files"
        );
        let (handle, dense) = query(&server).await;

        let err = server
            .dense_patch(Parameters(DensePatchParams {
                handle: handle.clone(),
                text: reversed(&dense, MAX_SIBLING_WORK_PER_PATCH / SIBLINGS + 2),
                delete: Vec::new(),
                dry_run: false,
            }))
            .await
            .expect_err("a patch over the sibling work bound is refused");
        assert!(
            err.message.contains("sibling") && err.message.contains("{#"),
            "the refusal names the row crossing the sibling work bound: {}",
            err.message
        );
        assert_eq!(
            query(&server).await.1,
            dense,
            "a refused patch writes nothing"
        );

        server
            .dense_patch(Parameters(DensePatchParams {
                handle,
                text: reversed(&dense, 2),
                delete: Vec::new(),
                dry_run: false,
            }))
            .await
            .unwrap_or_else(|e| panic!("a move within the bound applies: {}", e.message));
    }
}

#[cfg(test)]
mod entity_name_param_tests {
    use std::collections::HashMap;

    use rmcp::handler::server::wrapper::Parameters;
    use rmcp::model::ErrorCode;

    use super::engine_harness::fresh_engine;
    use super::engine_harness::server;
    use crate::types::CreateEntityTypeParams;
    use crate::types::ExecuteCommandParams;
    use crate::types::ExecuteOperationParams;
    use crate::types::ListOperationsParams;

    const UNNAMEABLE: &str = "a b";

    async fn schema_and_blocks(engine: &holon::api::BackendEngine) -> (String, String) {
        let count = |sql: &'static str| async move {
            format!(
                "{:?}",
                engine
                    .db_handle()
                    .query(sql, HashMap::new())
                    .await
                    .expect(sql)
            )
        };
        (
            count("SELECT COUNT(*) AS n FROM sqlite_schema").await,
            count("SELECT COUNT(*) AS n FROM block").await,
        )
    }

    fn assert_refused(what: &str, result: Result<rmcp::model::CallToolResult, rmcp::ErrorData>) {
        let err = result.expect_err(what);
        assert_eq!(
            err.code,
            ErrorCode::INVALID_PARAMS,
            "{what}: {}",
            err.message
        );
        assert!(
            err.message.contains("is not a valid entity name"),
            "{what}: {}",
            err.message
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unnameable_entity_name_is_refused_before_any_write() {
        let engine = fresh_engine().await;
        let server = server(engine.clone());
        let before = schema_and_blocks(&engine).await;
        let block_params = || {
            HashMap::from([
                ("id".to_string(), serde_json::json!("block:refused")),
                ("parent_id".to_string(), serde_json::json!("block:root")),
                ("content".to_string(), serde_json::json!("x")),
            ])
        };

        assert_refused(
            "execute_operation",
            server
                .execute_operation(Parameters(ExecuteOperationParams {
                    entity_name: UNNAMEABLE.to_string(),
                    operation: "create".to_string(),
                    params: block_params(),
                }))
                .await,
        );
        assert_refused(
            "execute_command",
            server
                .execute_command(Parameters(ExecuteCommandParams {
                    block_id: "block:refused".to_string(),
                    command_name: "create".to_string(),
                    entity_name: UNNAMEABLE.to_string(),
                    params: block_params(),
                }))
                .await,
        );
        assert_refused(
            "list_operations",
            server
                .list_operations(Parameters(ListOperationsParams {
                    entity_name: UNNAMEABLE.to_string(),
                }))
                .await,
        );
        let err = server
            .create_entity_type(Parameters(CreateEntityTypeParams {
                type_definition: serde_json::json!({
                    "name": "t\" (id TEXT); DROP TABLE block; --",
                    "fields": [{"name": "id", "sql_type": "TEXT", "primary_key": true}],
                }),
            }))
            .await
            .expect_err("a type name that holds a quote");
        assert_eq!(err.code, ErrorCode::INVALID_PARAMS, "{}", err.message);
        assert!(
            err.message.contains("is not a valid entity name"),
            "{}",
            err.message
        );

        assert_eq!(
            schema_and_blocks(&engine).await,
            before,
            "a refusal writes nothing"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_wildcard_entity_runs_a_broadcast_operation() {
        server(fresh_engine().await)
            .execute_operation(Parameters(ExecuteOperationParams {
                entity_name: "*".to_string(),
                operation: "rebuild_views".to_string(),
                params: HashMap::new(),
            }))
            .await
            .unwrap_or_else(|e| panic!("`*` rebuild_views: {}", e.message));
    }
}
