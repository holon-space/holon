//! Phase 2: FileSyncController-level mutation PBTs.
//!
//! Two property-based tests that exercise the full sync loop:
//! - `test_sync_block_change_to_file`: in-memory mutation → on_block_changed →
//!   file → parse → assert
//! - `test_sync_file_change_to_blocks`: org text mutation → on_file_changed →
//!   store → assert
//!
//! Requires the `di` feature (file_sync_controller is only compiled with it).

#![cfg(feature = "di")]
//!
//! Uses mock implementations of BlockReader, OperationProvider, and
//! DocumentManager.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::RwLock;

use anyhow::Result;
use async_trait::async_trait;
use holon_api::Value;
use holon_api::block::Block;
use holon_api::entity_uri::EntityUri;
use holon_api::types::ContentType;
use holon_api::types::Priority;
use holon_api::types::Tags;
use holon_api::types::TaskState;
use holon_api::types::Timestamp;
use holon_core::block_ordering::BlockOrdering;
use holon_core::consolidator::Seen;
use holon_core::traits::Result as BlockOrderingResult;
use holon_filesystem::BlockReader;
use holon_filesystem::DocumentManager;
use holon_filesystem::FileSyncController;
use holon_orgmode::file_sync_controller::new_org_sync_controller;
use holon_orgmode::models::DEFAULT_ACTIVE_KEYWORDS;
use holon_orgmode::models::DEFAULT_DONE_KEYWORDS;
use holon_orgmode::models::OrgBlockExt;
use holon_orgmode::models::OrgDocumentExt;
use holon_orgmode::org_renderer::OrgRenderer;
use holon_orgmode::parser::parse_org_file;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;
use tracing::field::Field;
use tracing::field::Visit;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::layer::SubscriberExt;
use uuid::Uuid;

// ============================================================================
// WARN-level tracing capture
// ============================================================================

/// Collects WARN events so a test can assert on a disclosure the SUT emits.
/// Same shape as `name_chain_error_propagation`'s ERROR capture — a disclosure
/// nothing asserts on is a disclosure that can be deleted by accident.
#[derive(Clone, Default)]
struct WarnCapture(Arc<Mutex<Vec<String>>>);

impl WarnCapture {
    /// The one capture for this whole test binary, installed as the GLOBAL
    /// subscriber on first use.
    ///
    /// A per-test `set_default` cannot work here: it is thread-local while
    /// tracing's callsite state is process-global, so whichever of the 20-odd
    /// sibling tests reaches a callsite first decides whether this thread ever
    /// sees it — the capture came up empty in roughly half of all parallel
    /// runs. Sharing one global buffer costs only unrelated WARNs landing in
    /// it, which no assertion here is sensitive to (each looks for its own
    /// substring).
    fn global() -> Self {
        static CAP: std::sync::OnceLock<WarnCapture> = std::sync::OnceLock::new();
        CAP.get_or_init(|| {
            let cap = WarnCapture::default();
            tracing::subscriber::set_global_default(
                tracing_subscriber::registry().with(cap.clone()),
            )
            .expect("no other global tracing subscriber may be installed in this test binary");
            cap
        })
        .clone()
    }

    fn warns(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }

    fn clear(&self) {
        self.0.lock().unwrap().clear();
    }
}

struct WarnVisitor<'a>(&'a mut String);
impl Visit for WarnVisitor<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write;
        let _ = write!(self.0, "{}={:?} ", field.name(), value);
    }
}

impl<S: tracing::Subscriber> Layer<S> for WarnCapture {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        if *event.metadata().level() == tracing::Level::WARN {
            let mut buf = String::new();
            event.record(&mut WarnVisitor(&mut buf));
            self.0.lock().unwrap().push(buf);
        }
    }
}

// ============================================================================
// Mock infrastructure
// ============================================================================

struct InMemoryBlockStore {
    blocks: RwLock<HashMap<String, Vec<Block>>>,
    /// Count of `delete_in_tree`/`apply_delete` removals — lets a test assert a
    /// cascade-delete did (or did NOT) run, independent of any later re-ingest
    /// that could restore a block's id from the org file bytes.
    delete_count: std::sync::atomic::AtomicUsize,
}

impl InMemoryBlockStore {
    fn new() -> Self {
        Self {
            blocks: RwLock::new(HashMap::new()),
            delete_count: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn delete_count(&self) -> usize {
        self.delete_count.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn seed_blocks(&self, doc_id: &str, blocks: Vec<Block>) {
        self.blocks
            .write()
            .unwrap()
            .insert(doc_id.to_string(), blocks);
    }

    fn get_all_blocks(&self, doc_id: &str) -> Vec<Block> {
        self.blocks
            .read()
            .unwrap()
            .get(doc_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Direct children of `parent_id` — like the real
    /// `SqlBlockOperations::children`, which filters the authority by
    /// `parent_id` regardless of which document the block belongs to.
    /// `on_file_changed`'s post-create wait loop polls this for NESTED
    /// parents too, so a doc-bucket read is not enough.
    fn children_of(&self, parent_id: &EntityUri) -> Vec<EntityUri> {
        self.blocks
            .read()
            .unwrap()
            .values()
            .flat_map(|v| v.iter())
            .filter(|b| b.parent_id == *parent_id)
            .map(|b| b.id.clone())
            .collect()
    }

    fn apply_create(&self, block: Block) {
        let mut store = self.blocks.write().unwrap();
        // Find the document this block belongs to by checking if parent_id
        // matches a doc key or if any existing block in a doc has this block's
        // parent_id.
        let doc_id = store
            .keys()
            .find(|k| {
                k.as_str() == block.parent_id.as_str()
                    || store[*k].iter().any(|b| b.id == block.parent_id)
            })
            .cloned()
            .unwrap_or_else(|| block.parent_id.to_string());
        store.entry(doc_id).or_default().push(block);
    }

    fn apply_update(&self, block: Block) {
        let mut store = self.blocks.write().unwrap();
        let Some(cur_key) = store
            .iter()
            .find(|(_, v)| v.iter().any(|b| b.id == block.id))
            .map(|(k, _)| k.clone())
        else {
            return;
        };
        // Prod SQL derives doc membership from the parent chain (recursive
        // CTE), so an update whose parent now lives under a different doc key
        // must follow it — an in-place replace would strand the block under a
        // stale doc bucket. Same target-key derivation as `apply_create`.
        let target_key = store
            .keys()
            .find(|k| {
                k.as_str() == block.parent_id.as_str()
                    || store[*k].iter().any(|b| b.id == block.parent_id)
            })
            .cloned()
            .unwrap_or_else(|| block.parent_id.to_string());
        if cur_key == target_key {
            // Same bucket: replace in place, preserving sibling order.
            let blocks = store.get_mut(&cur_key).expect("cur_key just found");
            let existing = blocks
                .iter_mut()
                .find(|b| b.id == block.id)
                .expect("block just found under cur_key");
            *existing = block;
        } else {
            store
                .get_mut(&cur_key)
                .expect("cur_key just found")
                .retain(|b| b.id != block.id);
            store.entry(target_key).or_default().push(block);
        }
    }

    fn apply_delete(&self, block_id: &str) {
        let mut store = self.blocks.write().unwrap();
        let mut removed = 0usize;
        for blocks in store.values_mut() {
            let before = blocks.len();
            blocks.retain(|b| b.id.as_str() != block_id);
            removed += before - blocks.len();
        }
        self.delete_count
            .fetch_add(removed, std::sync::atomic::Ordering::SeqCst);
    }

    /// Create-or-update: replace the block in place if it already exists under
    /// any document, otherwise create it. Mirrors the SqlOnly `update_in_tree`
    /// upsert the production `BlockOrdering` performs (the org write seam picks
    /// create vs update by prior presence).
    fn apply_upsert(&self, block: Block) {
        let exists = {
            let store = self.blocks.read().unwrap();
            store.values().any(|v| v.iter().any(|b| b.id == block.id))
        };
        if exists {
            self.apply_update(block);
        } else {
            self.apply_create(block);
        }
    }

    /// The stored block, or a new one, with `params` written to it.
    fn merged(&self, params: &holon_api::StorageEntity) -> Block {
        let id = params
            .get("id")
            .and_then(|v| v.as_string())
            .expect("an upsert names its block");
        let existing = self
            .blocks
            .read()
            .unwrap()
            .values()
            .flatten()
            .find(|b| b.id.as_str() == id)
            .cloned();
        let mut block = existing.unwrap_or_else(|| Block {
            // ALLOW(entity_uri_from_raw): params carry full URIs
            id: EntityUri::from_raw(id),
            ..Block::default()
        });
        write_params(&mut block, params);
        block
    }

    fn upsert_from_params(&self, params: &holon_api::StorageEntity) {
        self.apply_upsert(self.merged(params));
    }
}

#[async_trait]
impl BlockReader for InMemoryBlockStore {
    async fn get_blocks(&self, doc_id: &EntityUri) -> Result<Vec<Block>> {
        Ok(self.get_all_blocks(doc_id.as_str()))
    }

    /// Same membership source as `get_blocks`, shape only — the two can never
    /// disagree about who belongs to the document.
    async fn doc_block_topology(&self, doc_id: &EntityUri) -> Result<Vec<(EntityUri, EntityUri)>> {
        Ok(self
            .get_all_blocks(doc_id.as_str())
            .into_iter()
            .map(|b| (b.id, b.parent_id))
            .collect())
    }

    async fn get_block_authoritative(&self, id: &EntityUri) -> Result<Option<Block>> {
        let store = self.blocks.read().unwrap();
        Ok(store
            .values()
            .flat_map(|v| v.iter())
            .find(|b| b.id == *id)
            .cloned())
    }

    async fn iter_documents_with_blocks(&self) -> anyhow::Result<Vec<(EntityUri, Vec<Block>)>> {
        Ok(self
            .blocks
            .read()
            .unwrap()
            .iter()
            .map(|(k, v)| {
                (
                    EntityUri::parse(k).expect("stored key must be valid URI"),
                    v.clone(),
                )
            })
            .collect())
    }
}

/// Writes `params` to `block` as the production writers do: a named field is
/// written and every other field stays. `Null` clears a column and
/// `Value::REMOVED` a property; a property set to `Null` holds a null.
fn write_params(block: &mut Block, params: &holon_api::StorageEntity) {
    for (key, value) in params {
        let text = || {
            value
                .as_string()
                .unwrap_or_else(|| panic!("{key} must be a string, got {value:?}"))
        };
        let int = || {
            value
                .as_i64()
                .unwrap_or_else(|| panic!("{key} must be an integer, got {value:?}"))
        };
        let flag = || {
            value
                .as_bool()
                .unwrap_or_else(|| panic!("{key} must be a boolean, got {value:?}"))
        };
        let list = || -> Vec<String> {
            let Value::Array(items) = value else {
                panic!("{key} must be an array, got {value:?}");
            };
            items
                .iter()
                .map(|v| v.as_string().expect("a list holds strings").to_string())
                .collect()
        };
        // ALLOW(entity_uri_from_raw): params carry full URIs
        let uris = || list().iter().map(|s| EntityUri::from_raw(s)).collect();
        match key.as_ref() {
            // The identity, the place and the route are no fields of the block.
            "id" | "after_block_id" | holon_api::ROUTING_DOC_URI_KEY => {}
            // ALLOW(entity_uri_from_raw): params carry full URIs
            "parent_id" => block.parent_id = EntityUri::from_raw(text()),
            "content" => block.content = text().to_string(),
            "content_type" => block.content_type = text().parse().expect("a content type"),
            "source_language" => {
                block.source_language =
                    (*value != Value::Null).then(|| text().parse().expect("a source language"))
            }
            "source_name" => {
                block.source_name = (*value != Value::Null).then(|| text().to_string())
            }
            "source_header_args" => {
                block
                    .properties
                    .insert("_source_header_args".to_string(), value.clone());
            }
            "marks" => {
                block.marks = match value {
                    Value::Null => None,
                    _ => Some(holon_api::marks_from_json(text()).expect("a list of marks")),
                }
            }
            "collapsed" => block.collapsed = flag(),
            "widget_only" => block.widget_only = flag(),
            "created_at" => block.created_at = int(),
            "updated_at" => block.updated_at = int(),
            "tags" => block.tags = Tags::from(list()),
            "requires" => block.requires = uris(),
            "advice_suppressed" => block.advice_suppressed = uris(),
            "contributes_to" => block.contributes_to = uris(),
            property if *value == Value::REMOVED => {
                block.properties.remove(property);
            }
            property => {
                block.properties.insert(property.to_string(), value.clone());
            }
        }
    }
}

struct MockDocumentManager {
    documents: RwLock<Vec<Block>>,
}

impl MockDocumentManager {
    fn new() -> Self {
        let mut root = Block::new_text(EntityUri::no_parent(), EntityUri::no_parent(), "");
        root.set_page(true);
        Self {
            documents: RwLock::new(vec![root]),
        }
    }

    fn add_document(&self, doc: Block) {
        self.documents.write().unwrap().push(doc);
    }
}

#[async_trait]
impl DocumentManager for MockDocumentManager {
    async fn find_by_parent_and_name(
        &self,
        parent_id: &EntityUri,
        title: &str,
    ) -> Result<Option<Block>> {
        holon_filesystem::page_at_position(self.documents.read().unwrap().iter(), parent_id, title)
    }

    async fn create(&self, doc: Block) -> Result<Block> {
        self.documents.write().unwrap().push(doc.clone());
        Ok(doc)
    }

    async fn get_by_id(&self, id: &EntityUri) -> Result<Option<Block>> {
        let docs = self.documents.read().unwrap();
        Ok(docs.iter().find(|d| d.id == *id).cloned())
    }

    async fn update_metadata(&self, doc: &Block) -> Result<()> {
        // Simulate the production SQL round-trip: build_block_params packs
        // doc-level metadata (todo_keywords, etc.) into flat params; the
        // SqlOperationProvider partitions known columns vs `properties` JSON;
        // a subsequent read deserializes that row via Block::try_from. The
        // previous stub stored the `Block` struct directly, which preserved
        // every field by reference identity and masked any field that
        // build_block_params silently drops on the way to SQL. The new flow
        // round-trips through (params → SQL-shaped row → Block::try_from)
        // so a dropped param surfaces as a missing field on read-back.
        let params =
            holon_orgmode::block_params::build_block_params(doc, &doc.parent_id, &doc.id, None);
        let row = simulate_sql_round_trip(doc, params);
        let reconstructed = Block::try_from(row)
            .map_err(|e| anyhow::anyhow!("simulated SQL round-trip failed: {e}"))?;
        let mut docs = self.documents.write().unwrap();
        if let Some(existing) = docs.iter_mut().find(|d| d.id == doc.id) {
            *existing = reconstructed;
        }
        Ok(())
    }
}

/// Mirror `SqlOperationProvider::partition_params` + `prepare_update`:
/// flat params split into known columns (top-level) vs extras (merged
/// into the `properties` JSON column). Any param key that
/// `build_block_params` emits but is not a known column flows into the
/// JSON blob; on read, `Block::try_from` only sees those keys via
/// `block.properties`. This is the exact serialization seam where the
/// `inv-org-render-fixed-point` flake's missing `todo_keywords` lives.
fn simulate_sql_round_trip(
    doc: &Block,
    params: holon_api::StorageEntity,
) -> holon_api::StorageEntity {
    // Both partitions come from the ONE schema declaration, the same source
    // `SqlOperationProvider::blocks_known_columns` and the junction registry
    // derive from — so this mirror cannot drift from the provider it models.
    let known_columns = holon_api::schema::BLOCK.columns();
    let edge_fields = holon_api::schema::BLOCK.edge_sets();

    let mut row = holon_api::StorageEntity::new();
    let mut extras: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();
    // Seed extras with the doc's existing properties (mirrors the
    // existing-properties merge in prepare_update). Without this, a single
    // update would clobber keys set by an earlier write.
    for (k, v) in &doc.properties {
        extras.insert(k.clone(), value_to_serde_json(v));
    }

    for (key, value) in params.into_iter() {
        if key.as_ref() == "properties" {
            // Real provider merges; here we just take the param JSON as the
            // existing-properties seed (params rarely contain a properties
            // key).
            continue;
        }
        if key.as_ref() == POSITION_AFTER_BLOCK_ID_PARAM
            || key.starts_with("_routing_")
            || key.starts_with("_expected_")
        {
            continue;
        }
        if known_columns.contains(&key.as_ref()) || edge_fields.contains(&key.as_ref()) {
            row.insert(key, value);
        } else {
            extras.insert(key.to_string(), value_to_serde_json(&value));
        }
    }

    // The build params never carry `block_type` (a metadata write does not
    // retype), but a stored row always has the column: NULL when untyped.
    row.entry("block_type".into()).or_insert_with(|| {
        doc.block_type
            .as_ref()
            .map_or(Value::Null, |t| Value::String(t.to_string()))
    });

    // Emit the merged properties JSON as a string Value — Block::try_from
    // accepts both Value::String and Value::Json for the properties column.
    let props_json = serde_json::to_string(&extras).expect("properties must serialize");
    row.insert("properties".into(), Value::String(props_json));
    row
}

fn value_to_serde_json(v: &Value) -> serde_json::Value {
    match v {
        Value::String(s) => serde_json::Value::String(s.clone()),
        Value::Integer(i) => serde_json::Value::Number((*i).into()),
        Value::Float(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        Value::Boolean(b) => serde_json::Value::Bool(*b),
        Value::Null => serde_json::Value::Null,
        Value::Removed(_) => panic!("value_to_serde_json: the removal sentinel is not a value"),
        Value::DateTime(s) => serde_json::Value::String(s.clone()),
        Value::Quantity(cell) => {
            panic!("value_to_serde_json: no org block holds a quantity cell: {cell:?}")
        }
        Value::Json(s) => serde_json::from_str(s).unwrap_or(serde_json::Value::Null),
        Value::Array(arr) => {
            serde_json::Value::Array(arr.iter().map(value_to_serde_json).collect())
        }
        Value::Object(map) => serde_json::Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), value_to_serde_json(v)))
                .collect(),
        ),
    }
}

// Mirror of the prod constant (holon-api/src/entity.rs) — a stale
// "_after_block_id" copy here let the positional param leak into simulated rows
// undetected.
const POSITION_AFTER_BLOCK_ID_PARAM: &str = holon_api::entity::POSITION_AFTER_BLOCK_ID_PARAM;

// ============================================================================
// Stub BlockOrdering for tests
// ============================================================================

/// Records `place()` calls for assertions. All other methods panic because
/// the existing PBT paths don't exercise positional reads.
struct StubBlockOrdering {
    pub calls: Mutex<Vec<(EntityUri, String, Option<String>)>>,
    /// Writes route here — the controller's only block sink now that the
    /// command bus is gone. The test asserts against this same store.
    store: Arc<InMemoryBlockStore>,
}

impl StubBlockOrdering {
    fn new(store: Arc<InMemoryBlockStore>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            store,
        }
    }
}

#[async_trait]
impl BlockOrdering for StubBlockOrdering {
    async fn place(
        &self,
        uri: &EntityUri,
        parent_id: &EntityUri,
        after_id: Option<&EntityUri>,
    ) -> BlockOrderingResult<()> {
        self.calls.lock().unwrap().push((
            uri.clone(),
            parent_id.as_str().to_string(),
            after_id.map(|u| u.as_str().to_string()),
        ));
        Ok(())
    }

    async fn prev_sibling(&self, _: &EntityUri) -> BlockOrderingResult<Option<EntityUri>> {
        // Return None so the misalignment check in on_file_changed treats every
        // block as first-child — safe for tests that don't assert order.
        Ok(None)
    }

    async fn next_sibling(&self, _: &EntityUri) -> BlockOrderingResult<Option<EntityUri>> {
        unimplemented!("stub BlockOrdering: only place() is exercised by this test")
    }

    async fn first_child(&self, _: &EntityUri) -> BlockOrderingResult<Option<EntityUri>> {
        unimplemented!("stub BlockOrdering: only place() is exercised by this test")
    }

    async fn last_child(&self, _: &EntityUri) -> BlockOrderingResult<Option<EntityUri>> {
        unimplemented!("stub BlockOrdering: only place() is exercised by this test")
    }

    async fn children(&self, parent_id: &EntityUri) -> BlockOrderingResult<Vec<EntityUri>> {
        // Authority-backed like the real `SqlBlockOperations::children`:
        // `on_file_changed`'s post-create wait loop polls this until every
        // created block is visible, then hands the total order to `place_all`.
        Ok(self.store.children_of(parent_id))
    }

    async fn update_in_tree(&self, params: holon_api::StorageEntity) -> BlockOrderingResult<()> {
        self.store.upsert_from_params(&params);
        Ok(())
    }

    async fn delete_in_tree(&self, params: holon_api::StorageEntity) -> BlockOrderingResult<()> {
        let id = params
            .get("id")
            .and_then(|v| v.as_string())
            .expect("delete_in_tree: missing id");
        self.store.apply_delete(id);
        Ok(())
    }
}

// ============================================================================
// Normalized comparison
// ============================================================================

/// Normalized block for comparison.
///
/// `level` is excluded: the renderer computes it from tree depth, and
/// `build_block_params` doesn't include it — so store blocks lack level
/// while parsed blocks have it. Comparing them would always mismatch.
#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedBlock {
    id: EntityUri,
    content_type: ContentType,
    title: String,
    task_state: Option<TaskState>,
    priority: Option<Priority>,
    tags: BTreeSet<String>,
    scheduled: Option<String>,
    deadline: Option<String>,
    source_language: Option<String>,
    source_name: Option<String>,
    header_args: BTreeMap<String, String>,
    drawer_properties: BTreeMap<String, String>,
}

impl NormalizedBlock {
    fn from_block(block: &Block) -> Self {
        let title = block.org_title().trim().to_string();
        let tags: BTreeSet<String> = block.tags().to_set();
        let header_args: BTreeMap<String, String> = block
            .get_source_header_args()
            .into_iter()
            .filter(|(k, _)| k != "id")
            .map(|(k, v)| (k, v.as_string().unwrap_or_default().to_string()))
            .collect();
        let drawer_properties: BTreeMap<String, String> =
            block.drawer_properties().into_iter().collect();

        NormalizedBlock {
            id: block.id.clone(),
            content_type: block.content_type,
            title,
            task_state: block.task_state(),
            priority: block.priority(),
            tags,
            scheduled: block.scheduled().map(|t| t.to_string()),
            deadline: block.deadline().map(|t| t.to_string()),
            source_language: block.source_language.as_ref().map(|l| l.to_string()),
            source_name: block.source_name.clone(),
            header_args,
            drawer_properties,
        }
    }
}

fn normalize_blocks(blocks: &[Block]) -> BTreeMap<String, NormalizedBlock> {
    blocks
        .iter()
        .map(|b| (b.id.as_str().to_string(), NormalizedBlock::from_block(b)))
        .collect()
}

fn assert_blocks_equivalent(expected: &[Block], actual: &[Block], context: &str) {
    let exp = normalize_blocks(expected);
    let act = normalize_blocks(actual);

    assert_eq!(
        exp.len(),
        act.len(),
        "[{context}] Block count mismatch.\nExpected IDs: {:?}\nActual IDs: {:?}",
        exp.keys().collect::<Vec<_>>(),
        act.keys().collect::<Vec<_>>(),
    );

    for (id, exp_block) in &exp {
        let act_block = act.get(id).unwrap_or_else(|| {
            panic!(
                "[{context}] Block '{id}' missing from actual. Actual IDs: {:?}",
                act.keys().collect::<Vec<_>>()
            )
        });

        assert_eq!(
            exp_block, act_block,
            "[{context}] Block '{id}' differs.\nExpected: {exp_block:#?}\nActual: {act_block:#?}"
        );
    }
}

// ============================================================================
// Test fixture
// ============================================================================

/// Drive one block edit the way production does: the holder is seeded from the
/// authority (production seeds it from the block feed's initial snapshot), then
/// the edit is applied at the position the authority already gives the block.
async fn write_back(fixture: &mut TestFixture, doc: &EntityUri, block: &Block) -> Result<bool> {
    fixture.controller.seed_holder_from_authority(doc).await?;
    upsert(fixture, doc, block).await
}

/// Deliver one block the store already holds, the way the feed does. Does NOT
/// re-seed, for the reason [`retract`] gives.
async fn upsert(fixture: &mut TestFixture, doc: &EntityUri, block: &Block) -> Result<bool> {
    let authoritative = fixture.store.get_blocks(doc).await?;
    let prev = authoritative
        .iter()
        .take_while(|b| b.id != block.id)
        .filter(|b| b.parent_id == block.parent_id)
        .last()
        .map(|b| b.id.clone());
    fixture
        .controller
        .on_block_changed(
            doc,
            &holon_filesystem::BlockDelta::Upsert {
                block: block.clone(),
                prev,
            },
        )
        .await
}

/// Deliver the RETRACTION half of a re-home, the way the feed does.
///
/// `home_by` fans one `Remove`@old-doc + one `Upsert`@new-doc per moved member,
/// so the old document's file is written by its retractions — not by a stale
/// edit that happens to still be routed there. Deliberately does NOT re-seed:
/// the holder must carry over from the previous call, or the retraction has
/// nothing to retract from.
async fn retract(fixture: &mut TestFixture, doc: &EntityUri, id: &EntityUri) -> Result<bool> {
    fixture
        .controller
        .on_block_changed(doc, &holon_filesystem::BlockDelta::Remove(id.clone()))
        .await
}

struct TestFixture {
    store: Arc<InMemoryBlockStore>,
    controller: FileSyncController,
    root_dir: PathBuf,
    doc_id: EntityUri,
    /// Path segments from `root_dir` to the file (excluding the `.org`
    /// extension). Length 1 = flat `root_dir/<seg>.org`; length N =
    /// `root_dir/<seg0>/.../<segN-1>.org`.
    doc_path_segments: Vec<String>,
    doc_manager: Arc<MockDocumentManager>,
}

impl TestFixture {
    fn new(temp_dir: &std::path::Path) -> Self {
        Self::new_with(temp_dir, vec!["test".to_string()], true)
    }

    /// Generalized constructor. `path_segments` are the directory chain and
    /// filename stem; `pre_seed_doc` controls whether the leaf doc is inserted
    /// into `doc_manager` before any `on_file_changed` call (when false, the
    /// controller's new-doc creation path is exercised — including the
    /// directory chain → parent_id mapping).
    fn new_with(
        temp_dir: &std::path::Path,
        path_segments: Vec<String>,
        pre_seed_doc: bool,
    ) -> Self {
        assert!(
            !path_segments.is_empty(),
            "path_segments must contain at least one segment"
        );
        let store = Arc::new(InMemoryBlockStore::new());
        let doc_manager = Arc::new(MockDocumentManager::new());

        // Canonicalize so fixture-built paths match what FileSyncController
        // stores internally (macOS: /var → /private/var symlink resolution).
        let root_dir = temp_dir
            .canonicalize()
            .unwrap_or_else(|_| temp_dir.to_path_buf());
        let ordering = Arc::new(StubBlockOrdering::new(store.clone()));
        let controller = new_org_sync_controller(
            store.clone(),
            doc_manager.clone(),
            root_dir.clone(),
            ordering,
            Arc::new(holon_filesystem::RealFileSystem),
            std::sync::Arc::new(holon_api::SystemClock),
        );

        let doc_id = EntityUri::block_random();

        if pre_seed_doc {
            // Pre-seed the full directory chain — intermediate Pages with
            // fresh IDs and the leaf at `doc_id`. Reflects the production
            // invariant that a doc only enters `doc_manager` via a prior
            // ingest, which always honors the path → parent chain. Seeding
            // just the leaf with `parent=no_parent` would set up an
            // inconsistent fixture and mask whether on_file_changed
            // preserves the invariant.
            let mut current_parent = EntityUri::no_parent();
            let n = path_segments.len();
            for (idx, seg) in path_segments.iter().enumerate() {
                let id = if idx == n - 1 {
                    doc_id.clone()
                } else {
                    EntityUri::block_random()
                };
                let mut doc = Block::new_text(id.clone(), current_parent.clone(), seg.clone());
                doc.set_page(true);
                doc_manager.add_document(doc);
                current_parent = id;
            }
        }

        TestFixture {
            store,
            controller,
            root_dir,
            doc_id,
            doc_path_segments: path_segments,
            doc_manager,
        }
    }

    fn file_path(&self) -> PathBuf {
        let mut p = self.root_dir.clone();
        let n = self.doc_path_segments.len();
        for seg in &self.doc_path_segments[..n - 1] {
            p = p.join(seg);
        }
        p.join(format!("{}.org", self.doc_path_segments[n - 1]))
    }

    /// Create parent directories on disk so a write to `file_path()` succeeds
    /// even for nested-path fixtures.
    async fn ensure_parent_dirs(&self) {
        if let Some(parent) = self.file_path().parent() {
            tokio::fs::create_dir_all(parent).await.unwrap();
        }
    }

    fn seed_blocks(&self, blocks: &[Block]) {
        self.store
            .seed_blocks(self.doc_id.as_str(), blocks.to_vec());
    }

    /// Store a document's `#+ID:` root as a Page row — the row the AUTHORITY
    /// walk reads (`resolve_authoritative_doc` → the nearest `Page` ancestor).
    ///
    /// A fixture doc otherwise lives in `MockDocumentManager` alone, so its
    /// root never reaches the block store, the walk leaves the store at the
    /// slug's first ancestor (`PageAncestor::Broken(ChainLeftTheStore)`)
    /// and the authority reads as UNKNOWN. The integration harness reaches
    /// the other leg with its real `DocumentManager`.
    ///
    /// The slug's row moves under that root, so the walk ends at it.
    fn route_slug_to(&self, slug: &str, doc_id: &str) {
        let slug = EntityUri::block(slug);
        let mut buckets = self.store.blocks.write().unwrap();
        let mut row = buckets
            .values()
            .flat_map(|rows| rows.iter())
            .find(|b| b.id == slug)
            .unwrap_or_else(|| panic!("premise: {slug} must be stored before it is routed"))
            .clone();
        for rows in buckets.values_mut() {
            rows.retain(|b| b.id != slug);
        }
        let mut root = Block::new_text(EntityUri::block(doc_id), EntityUri::no_parent(), doc_id);
        root.set_page(true);
        row.parent_id = root.id.clone();
        buckets.insert(root.id.to_string(), vec![root, row]);
    }
}

// ============================================================================
// Strategies (reused from Phase 1 round_trip_pbt.rs concepts)
// ============================================================================

fn valid_title() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9][a-zA-Z0-9 ]{0,48}[a-zA-Z0-9]"
}

fn valid_body() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9 .,!?\n]{10,200}"
}

fn valid_tag() -> impl Strategy<Value = String> {
    "[a-zA-Z][a-zA-Z0-9_]{0,14}"
}

fn valid_property_value() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9_-]{1,30}"
}

fn valid_timestamp() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("<2024-01-15 Mon>".to_string()),
        Just("<2024-06-20 Thu 14:00>".to_string()),
        Just("<2024-12-31 Tue 09:30>".to_string()),
    ]
}

/// Filename- and Page-title-safe path segment. Used as both the directory name
/// and the matching Page title (which `path_to_name_chain` derives from the
/// path).
///
/// Spaces and non-ASCII letters are generated deliberately: real vaults have
/// folders like `Agentic DPL`, and a space is what turned a path-shaped id into
/// an invalid RFC 3986 URI (the boot panic that motivated deleting the
/// `Directory` entity). The alphabet excludes `/` and guarantees a
/// non-whitespace first and last char, so segments stay filename-safe and
/// round-trip through `path_to_name_chain` as Page titles unchanged.
fn path_segment() -> impl Strategy<Value = String> {
    prop_oneof![
        "[a-zA-Z][a-zA-Z0-9 ]{0,14}[a-zA-Z0-9]",
        "[a-zA-Zäöüéñ][a-zA-Z0-9äöüéñ ]{0,14}[a-zA-Z0-9äöüéñ]",
    ]
}

/// 1..=3 segment directory chain ending at the `.org` file stem. Segments
/// within a chain are made unique so a single `(parent, title)` lookup in
/// `MockDocumentManager` is unambiguous when walking the chain — the
/// production code handles dupes per-parent, but distinct names keep the
/// invariant check readable in shrunk counterexamples.
fn path_chain_strategy() -> impl Strategy<Value = Vec<String>> {
    prop::collection::vec(path_segment(), 1..=3).prop_filter(
        "path segments within a chain must be distinct",
        |segs| {
            let unique: BTreeSet<&String> = segs.iter().collect();
            unique.len() == segs.len()
        },
    )
}

// -- BlockMutation: applied to blocks before on_block_changed ----------------

#[derive(Debug, Clone)]
enum BlockMutation {
    SetTitle(String),
    SetBody(Option<String>),
    SetTaskState(Option<TaskState>),
    SetPriority(Option<Priority>),
    SetTags(Tags),
    AddTag(String),
    RemoveAllTags,
    SetScheduled(Option<Timestamp>),
    SetDeadline(Option<Timestamp>),
    SetDrawerProperty { key: String, value: String },
}

fn block_mutation_strategy() -> impl Strategy<Value = BlockMutation> {
    prop_oneof![
        valid_title().prop_map(BlockMutation::SetTitle),
        prop::option::of(valid_body()).prop_map(BlockMutation::SetBody),
        prop::option::of(prop_oneof![
            Just(TaskState::active("TODO")),
            Just(TaskState::done("DONE")),
            Just(TaskState::active("DOING")),
            Just(TaskState::done("CANCELLED")),
            Just(TaskState::done("CLOSED")),
        ])
        .prop_map(BlockMutation::SetTaskState),
        prop::option::of(prop_oneof![
            Just(Priority::C),
            Just(Priority::B),
            Just(Priority::A),
        ])
        .prop_map(BlockMutation::SetPriority),
        prop::collection::vec(valid_tag(), 0..=3)
            .prop_map(|v| BlockMutation::SetTags(Tags::from(v))),
        valid_tag().prop_map(BlockMutation::AddTag),
        Just(BlockMutation::RemoveAllTags),
        valid_timestamp().prop_map(|s| BlockMutation::SetScheduled(Timestamp::parse(&s).ok())),
        valid_timestamp().prop_map(|s| BlockMutation::SetDeadline(Timestamp::parse(&s).ok())),
        (
            prop_oneof![
                Just("VIEW".to_string()),
                Just("REGION".to_string()),
                Just("CUSTOM".to_string()),
                Just("column-order".to_string()),
            ],
            valid_property_value(),
        )
            .prop_map(|(key, value)| BlockMutation::SetDrawerProperty { key, value }),
    ]
}

fn apply_block_mutation(block: &mut Block, mutation: &BlockMutation) {
    match mutation {
        BlockMutation::SetTitle(new_title) => {
            let body = block.body();
            block.set_title_and_body(new_title.clone(), body);
        }
        BlockMutation::SetBody(new_body) => {
            let title = block.org_title().to_string();
            block.set_title_and_body(title, new_body.clone());
        }
        BlockMutation::SetTaskState(state) => {
            block.set_task_state(state.clone());
        }
        BlockMutation::SetPriority(priority) => {
            block.set_priority(*priority);
        }
        BlockMutation::SetTags(tags) => {
            block.set_tags(tags.clone());
        }
        BlockMutation::AddTag(tag) => {
            let mut current = block.tags().to_vec();
            current.push(tag.clone());
            block.set_tags(Tags::from(current));
        }
        BlockMutation::RemoveAllTags => {
            block.set_tags(Tags::default());
        }
        BlockMutation::SetScheduled(ts) => {
            block.set_scheduled(ts.clone());
        }
        BlockMutation::SetDeadline(ts) => {
            block.set_deadline(ts.clone());
        }
        BlockMutation::SetDrawerProperty { key, value } => {
            block.set_property(key, Value::String(value.clone()));
            let mut drawer = block.drawer_properties();
            drawer.insert(key.clone(), value.clone());
            let mut org_map = serde_json::Map::new();
            let id_val = block
                .get_property("ID")
                .and_then(|v| v.as_string().map(|s| s.to_string()));
            if let Some(id_str) = id_val {
                org_map.insert("ID".to_string(), serde_json::Value::String(id_str));
            }
            for (k, v) in &drawer {
                org_map.insert(k.clone(), serde_json::Value::String(v.clone()));
            }
            block.set_org_properties(Some(serde_json::to_string(&org_map).unwrap()));
        }
    }
}

// -- TextMutation: applied to org text before on_file_changed ----------------

#[derive(Debug, Clone)]
enum TextMutation {
    ReplaceTitle {
        headline_idx: usize,
        new_title: String,
    },
    AddTodoKeyword {
        headline_idx: usize,
        keyword: String,
    },
    RemoveTodoKeyword {
        headline_idx: usize,
    },
    AddTag {
        headline_idx: usize,
        tag: String,
    },
    SetPriority {
        headline_idx: usize,
        letter: char,
    },
    RemovePriority {
        headline_idx: usize,
    },
    AddNewHeadline {
        id: String,
        title: String,
    },
    DeleteHeadline {
        headline_idx: usize,
    },
}

fn text_mutation_strategy() -> impl Strategy<Value = TextMutation> {
    prop_oneof![
        // Index capped later via modulo
        (0..10usize, valid_title()).prop_map(|(i, t)| TextMutation::ReplaceTitle {
            headline_idx: i,
            new_title: t
        }),
        (
            0..10usize,
            prop_oneof![
                Just("TODO".to_string()),
                Just("DOING".to_string()),
                Just("DONE".to_string()),
            ]
        )
            .prop_map(|(i, kw)| TextMutation::AddTodoKeyword {
                headline_idx: i,
                keyword: kw
            }),
        (0..10usize).prop_map(|i| TextMutation::RemoveTodoKeyword { headline_idx: i }),
        (0..10usize, valid_tag()).prop_map(|(i, t)| TextMutation::AddTag {
            headline_idx: i,
            tag: t
        }),
        (0..10usize, prop_oneof![Just('A'), Just('B'), Just('C')]).prop_map(|(i, l)| {
            TextMutation::SetPriority {
                headline_idx: i,
                letter: l,
            }
        }),
        (0..10usize).prop_map(|i| TextMutation::RemovePriority { headline_idx: i }),
        valid_title().prop_map(|title| TextMutation::AddNewHeadline {
            id: Uuid::new_v4().to_string(),
            title,
        }),
        (0..10usize).prop_map(|i| TextMutation::DeleteHeadline { headline_idx: i }),
    ]
}

struct HeadlineInfo {
    line_idx: usize,
    level: usize,
}

fn find_headlines(org_text: &str) -> Vec<HeadlineInfo> {
    org_text
        .lines()
        .enumerate()
        .filter_map(|(i, line)| {
            if line.starts_with('*') {
                let level = line.chars().take_while(|c| *c == '*').count();
                if level > 0 && line.chars().nth(level) == Some(' ') {
                    return Some(HeadlineInfo { line_idx: i, level });
                }
            }
            None
        })
        .collect()
}

fn apply_text_mutation(org_text: &str, mutation: &TextMutation) -> Option<String> {
    let mut lines: Vec<String> = org_text.lines().map(|l| l.to_string()).collect();
    let headlines = find_headlines(org_text);
    if headlines.is_empty() {
        return None;
    }

    match mutation {
        TextMutation::ReplaceTitle {
            headline_idx,
            new_title,
        } => {
            let hl = headlines.get(*headline_idx % headlines.len())?;
            let line = &lines[hl.line_idx];
            lines[hl.line_idx] = replace_title_in_headline(line, hl.level, new_title);
        }
        TextMutation::AddTodoKeyword {
            headline_idx,
            keyword,
        } => {
            let hl = headlines.get(*headline_idx % headlines.len())?;
            let line = &lines[hl.line_idx];
            let after_stars = line[hl.level..].trim_start();
            // Skip if already has a TODO keyword
            let has_todo = DEFAULT_ACTIVE_KEYWORDS
                .iter()
                .chain(DEFAULT_DONE_KEYWORDS.iter())
                .any(|kw| after_stars.starts_with(kw) && after_stars[kw.len()..].starts_with(' '));
            if has_todo {
                return None;
            }
            let stars = "*".repeat(hl.level);
            let rest = after_stars;
            lines[hl.line_idx] = format!("{} {} {}", stars, keyword, rest);
        }
        TextMutation::RemoveTodoKeyword { headline_idx } => {
            let hl = headlines.get(*headline_idx % headlines.len())?;
            let line = &lines[hl.line_idx];
            let after_stars = line[hl.level..].trim_start();
            let removed = DEFAULT_ACTIVE_KEYWORDS
                .iter()
                .chain(DEFAULT_DONE_KEYWORDS.iter())
                .find(|kw| {
                    after_stars.starts_with(*kw) && after_stars[kw.len()..].starts_with(' ')
                });
            {
                let kw = removed?;
                let stars = "*".repeat(hl.level);
                let rest = after_stars[kw.len()..].trim_start();
                lines[hl.line_idx] = format!("{} {}", stars, rest);
            }
        }
        TextMutation::AddTag { headline_idx, tag } => {
            let hl = headlines.get(*headline_idx % headlines.len())?;
            let line = &lines[hl.line_idx];
            let trimmed = line.trim_end();
            if trimmed.ends_with(':') {
                // Has existing tags — append before final colon
                lines[hl.line_idx] = format!("{}{}:", trimmed, tag);
            } else {
                lines[hl.line_idx] = format!("{} :{}:", trimmed, tag);
            }
        }
        TextMutation::SetPriority {
            headline_idx,
            letter,
        } => {
            let hl = headlines.get(*headline_idx % headlines.len())?;
            let line = &lines[hl.line_idx];
            lines[hl.line_idx] = set_priority_in_headline(line, hl.level, *letter);
        }
        TextMutation::RemovePriority { headline_idx } => {
            let hl = headlines.get(*headline_idx % headlines.len())?;
            let line = &lines[hl.line_idx];
            lines[hl.line_idx] = remove_priority_in_headline(line, hl.level);
        }
        TextMutation::AddNewHeadline { id, title } => {
            lines.push(format!("* {}", title));
            lines.push(":PROPERTIES:".to_string());
            lines.push(format!(":ID: {}", id));
            lines.push(":END:".to_string());
        }
        TextMutation::DeleteHeadline { headline_idx } => {
            if headlines.len() <= 1 {
                return None; // Don't delete the last headline
            }
            let hl = headlines.get(*headline_idx % headlines.len())?;
            let start = hl.line_idx;
            // Find the end of this headline's section (next headline at same or
            // higher level)
            let end = headlines
                .iter()
                .find(|h| h.line_idx > start && h.level <= hl.level)
                .map(|h| h.line_idx)
                .unwrap_or(lines.len());
            lines.drain(start..end);
        }
    }

    let mut result = lines.join("\n");
    if org_text.ends_with('\n') && !result.ends_with('\n') {
        result.push('\n');
    }
    Some(result)
}

fn replace_title_in_headline(line: &str, level: usize, new_title: &str) -> String {
    let after_stars = line[level..].trim_start();
    let stars = "*".repeat(level);
    let mut prefix_parts = Vec::new();
    let mut rest = after_stars;

    // Preserve TODO keyword
    let all_keywords: Vec<&&str> = DEFAULT_ACTIVE_KEYWORDS
        .iter()
        .chain(DEFAULT_DONE_KEYWORDS.iter())
        .collect();
    for kw in &all_keywords {
        if rest.starts_with(**kw) && rest[kw.len()..].starts_with(' ') {
            prefix_parts.push(kw.to_string());
            rest = rest[kw.len()..].trim_start();
            break;
        }
    }

    // Preserve priority
    if rest.starts_with("[#") && rest.len() >= 4 && rest.as_bytes()[3] == b']' {
        prefix_parts.push(rest[..4].to_string());
        rest = rest[4..].trim_start();
    }

    // Preserve tags at end
    let tags_suffix = extract_trailing_tags(rest).unwrap_or("");

    let prefix = prefix_parts.join(" ");
    let mut result = stars;
    result.push(' ');
    if !prefix.is_empty() {
        result.push_str(&prefix);
        result.push(' ');
    }
    result.push_str(new_title);
    if !tags_suffix.is_empty() {
        result.push(' ');
        result.push_str(tags_suffix);
    }
    result
}

fn extract_trailing_tags(text: &str) -> Option<&str> {
    let trimmed = text.trim_end();
    if trimmed.ends_with(':') {
        if let Some(pos) = trimmed.rfind(' ') {
            let candidate = &trimmed[pos + 1..];
            if candidate.starts_with(':') && candidate.ends_with(':') && candidate.len() > 2 {
                return Some(candidate);
            }
        }
    }
    None
}

fn set_priority_in_headline(line: &str, level: usize, letter: char) -> String {
    let after_stars = line[level..].trim_start();
    let stars = "*".repeat(level);
    let mut rest = after_stars;
    let mut todo = None;

    let all_keywords: Vec<&&str> = DEFAULT_ACTIVE_KEYWORDS
        .iter()
        .chain(DEFAULT_DONE_KEYWORDS.iter())
        .collect();
    for kw in &all_keywords {
        if rest.starts_with(**kw) && rest[kw.len()..].starts_with(' ') {
            todo = Some(kw.to_string());
            rest = rest[kw.len()..].trim_start();
            break;
        }
    }

    if rest.starts_with("[#") && rest.len() >= 4 && rest.as_bytes()[3] == b']' {
        rest = rest[4..].trim_start();
    }

    let mut result = stars;
    result.push(' ');
    if let Some(kw) = todo {
        result.push_str(&kw);
        result.push(' ');
    }
    result.push_str(&format!("[#{}] {}", letter, rest));
    result
}

fn remove_priority_in_headline(line: &str, level: usize) -> String {
    let after_stars = line[level..].trim_start();
    let stars = "*".repeat(level);
    let mut rest = after_stars;
    let mut todo = None;

    let all_keywords: Vec<&&str> = DEFAULT_ACTIVE_KEYWORDS
        .iter()
        .chain(DEFAULT_DONE_KEYWORDS.iter())
        .collect();
    for kw in &all_keywords {
        if rest.starts_with(**kw) && rest[kw.len()..].starts_with(' ') {
            todo = Some(kw.to_string());
            rest = rest[kw.len()..].trim_start();
            break;
        }
    }

    if rest.starts_with("[#") && rest.len() >= 4 && rest.as_bytes()[3] == b']' {
        rest = rest[4..].trim_start();
    }

    let mut result = stars;
    result.push(' ');
    if let Some(kw) = todo {
        result.push_str(&kw);
        result.push(' ');
    }
    result.push_str(rest);
    result
}

// ============================================================================
// Block generation: render → parse round-trip to get stable baseline blocks
// ============================================================================

fn generate_baseline_blocks(doc_id: &EntityUri, variant: u8) -> Vec<Block> {
    let doc_uri = doc_id.clone();

    match variant % 3 {
        // Two flat siblings
        0 => {
            let id1 = EntityUri::block(&Uuid::new_v4().to_string());
            let id2 = EntityUri::block(&Uuid::new_v4().to_string());
            let mut b1 = Block::new_text(id1.clone(), doc_uri.clone(), "Alpha");
            b1.set_level(1);
            b1.set_sequence(0);
            b1.set_property("ID", Value::String(id1.id().to_string()));
            let mut b2 = Block::new_text(id2.clone(), doc_uri.clone(), "Beta");
            b2.set_level(1);
            b2.set_sequence(1);
            b2.set_property("ID", Value::String(id2.id().to_string()));
            vec![b1, b2]
        }
        // Parent with two children, one has TODO+priority+tags
        1 => {
            let p = EntityUri::block(&Uuid::new_v4().to_string());
            let c1 = EntityUri::block(&Uuid::new_v4().to_string());
            let c2 = EntityUri::block(&Uuid::new_v4().to_string());

            let mut bp = Block::new_text(p.clone(), doc_uri.clone(), "Parent");
            bp.set_level(1);
            bp.set_sequence(0);
            bp.set_property("ID", Value::String(p.id().to_string()));

            let mut bc1 = Block::new_text(c1.clone(), p.clone(), "Child one");
            bc1.set_level(2);
            bc1.set_sequence(1);
            bc1.set_task_state(Some(TaskState::active("TODO")));
            bc1.set_property("ID", Value::String(c1.id().to_string()));

            let mut bc2 = Block::new_text(c2.clone(), p.clone(), "Child two");
            bc2.set_level(2);
            bc2.set_sequence(2);
            bc2.set_task_state(Some(TaskState::active("TODO")));
            bc2.set_priority(Some(Priority::A));
            bc2.set_tags(Tags::from(vec!["work".to_string()]));
            bc2.set_property("ID", Value::String(c2.id().to_string()));

            vec![bp, bc1, bc2]
        }
        // Three flat siblings with varied properties
        _ => {
            let ids: Vec<EntityUri> = (0..3)
                .map(|_| EntityUri::block(&Uuid::new_v4().to_string()))
                .collect();

            let mut b0 = Block::new_text(ids[0].clone(), doc_uri.clone(), "Inbox");
            b0.set_level(1);
            b0.set_sequence(0);
            b0.set_property("ID", Value::String(ids[0].id().to_string()));

            let mut b1 = Block::new_text(ids[1].clone(), doc_uri.clone(), "Projects");
            b1.set_level(1);
            b1.set_sequence(1);
            b1.set_task_state(Some(TaskState::active("DOING")));
            b1.set_scheduled(Timestamp::parse("<2024-06-20 Thu 14:00>").ok());
            b1.set_property("ID", Value::String(ids[1].id().to_string()));

            let mut b2 = Block::new_text(ids[2].clone(), doc_uri.clone(), "Archive");
            b2.set_level(1);
            b2.set_sequence(2);
            b2.set_tags(Tags::from(vec!["archive".to_string(), "old".to_string()]));
            b2.set_deadline(Timestamp::parse("<2024-12-31 Tue 09:30>").ok());
            b2.set_property("ID", Value::String(ids[2].id().to_string()));

            vec![b0, b1, b2]
        }
    }
}

/// Render blocks → parse to get a stable round-tripped baseline.
///
/// The parse carries an injected `#+ID: <doc_id>` directive: without it the
/// parser derives a path-based `file:test.org` document identity and parents
/// every top-level headline to THAT, so the returned baseline would no longer
/// be renderable against `doc_id` (the WP-F dangling-parent projection
/// assertion in `OrgRenderer::render_entitys` fails loud on the mismatch).
/// Prod vault files carry `#+ID:` — the writeback path even force-persists it
/// (`needs_id_writeback`) — so the directive is the faithful fixture shape.
fn stabilize_blocks(
    blocks: &[Block],
    doc_id: &EntityUri,
    root_dir: &std::path::Path,
) -> Vec<Block> {
    let file_path = root_dir.join("test.org");
    let org_text = OrgRenderer::render_entitys(blocks, &file_path, doc_id)
        .expect("org render")
        .text;
    let org_text = format!("#+ID: {}\n{}", doc_id.id(), org_text);
    let parse_result = parse_org_file(&file_path, &org_text, &EntityUri::no_parent(), root_dir)
        .expect("stabilize: parse must succeed");
    parse_result.blocks
}

// ============================================================================
// PBT: test_sync_block_change_to_file
// ============================================================================

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 100,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn test_sync_block_change_to_file(
        variant in 0..3u8,
        mutation in block_mutation_strategy(),
        target_idx in any::<prop::sample::Index>(),
    ) {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let temp_dir = tempfile::tempdir().unwrap();
            let mut fixture = TestFixture::new(temp_dir.path());

            // Generate + stabilize baseline
            let raw_blocks = generate_baseline_blocks(&fixture.doc_id, variant);
            let baseline = stabilize_blocks(&raw_blocks, &fixture.doc_id, &fixture.root_dir);
            prop_assume!(!baseline.is_empty());

            let text_indices: Vec<usize> = baseline
                .iter()
                .enumerate()
                .filter(|(_, b)| b.content_type == ContentType::Text)
                .map(|(i, _)| i)
                .collect();
            prop_assume!(!text_indices.is_empty());

            // Seed store + initialize controller + write initial file
            fixture.seed_blocks(&baseline);
            fixture.controller.initialize().await.expect("initialize must succeed");

            let initial_org =
                OrgRenderer::render_entitys(&baseline, &fixture.file_path(), &fixture.doc_id).expect("org render").text;
            tokio::fs::write(&fixture.file_path(), &initial_org)
                .await
                .unwrap();
            // The watcher reports the new file before any edit renders over it.
            assert_eq!(
                fixture
                    .controller
                    .on_file_changed(&fixture.file_path())
                    .await
                    .unwrap(),
                holon_filesystem::IngestOutcome::Ingested
            );

            // Apply mutation to a clone and seed into store
            let mut mutated = baseline.clone();
            let idx = target_idx.index(text_indices.len());
            let block_idx = text_indices[idx];
            apply_block_mutation(&mut mutated[block_idx], &mutation);
            fixture.seed_blocks(&mutated);

            // on_block_changed → file write
            let doc_id = fixture.doc_id.clone();
            let changed = mutated[block_idx].clone();
            write_back(&mut fixture, &doc_id, &changed).await.unwrap();

            // Parse written file
            let file_content = tokio::fs::read_to_string(&fixture.file_path())
                .await
                .unwrap();
            let parsed = parse_org_file(
                &fixture.file_path(),
                &file_content,
                &EntityUri::no_parent(),
                &fixture.root_dir,
            )
            .unwrap();

            assert_blocks_equivalent(&mutated, &parsed.blocks, "block_change_to_file");

            Ok::<(), TestCaseError>(())
        })?;
    }
}

// ============================================================================
// PBT: test_sync_file_change_to_blocks
// ============================================================================

/// One file, one edit of it outside, and what the store holds afterwards.
#[derive(Debug, Clone)]
struct FileChange {
    variant: u8,
    mutation: TextMutation,
    path_segments: Vec<String>,
    inject_id_directive: bool,
    pre_seed_doc: bool,
}

fn file_change_strategy() -> impl Strategy<Value = FileChange> {
    (
        0..3u8,
        text_mutation_strategy(),
        path_chain_strategy(),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(variant, mutation, path_segments, inject_id_directive, pre_seed_doc)| FileChange {
                variant,
                mutation,
                path_segments,
                inject_id_directive,
                pre_seed_doc,
            },
        )
}

fn file_change_reaches_the_store(change: FileChange) -> Result<(), TestCaseError> {
    let FileChange {
        variant,
        mutation,
        path_segments,
        inject_id_directive,
        pre_seed_doc,
    } = change;
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut fixture =
            TestFixture::new_with(temp_dir.path(), path_segments.clone(), pre_seed_doc);
        fixture.ensure_parent_dirs().await;

        // Generate + stabilize baseline
        let raw_blocks = generate_baseline_blocks(&fixture.doc_id, variant);
        let baseline = stabilize_blocks(&raw_blocks, &fixture.doc_id, &fixture.root_dir);
        prop_assume!(!baseline.is_empty());

        // Seed store + initialize + write + establish last_projection
        fixture.seed_blocks(&baseline);
        fixture
            .controller
            .initialize()
            .await
            .expect("initialize must succeed");

        // OrgRenderer doesn't emit `#+ID:` at the file head, so we splice it
        // in when the generator picks `inject_id_directive`. Combined with
        // `pre_seed_doc == false`, this exercises the on_file_changed
        // branch that creates a new Page from a bare `#+ID:` — the one
        // that must honor the directory chain for `parent_id`.
        let mut initial_org =
            OrgRenderer::render_entitys(&baseline, &fixture.file_path(), &fixture.doc_id)
                .expect("org render")
                .text;
        if inject_id_directive {
            initial_org = format!("#+ID: {}\n{}", fixture.doc_id.id(), initial_org);
        }
        tokio::fs::write(&fixture.file_path(), &initial_org)
            .await
            .unwrap();

        let _ = fixture
            .controller
            .on_file_changed(&fixture.file_path())
            .await
            .unwrap();

        // After first ingest, every directory segment in the path chain
        // must exist as a Page block with the expected parent. This holds
        // regardless of which branch (`Some(Some)`, `Some(None)`, `None`)
        // the controller took — the directory layout dictates the Page
        // tree, not the presence of `#+ID:` or a pre-seed.
        let chain: Vec<&str> = path_segments.iter().map(String::as_str).collect();
        let mut expected_parent = EntityUri::no_parent();
        for (depth, seg) in chain.iter().enumerate() {
            let found = fixture
                .doc_manager
                .find_by_parent_and_name(&expected_parent, seg)
                .await
                .unwrap();
            prop_assert!(
                found.is_some(),
                "Page chain broken at depth {}: no Page named {:?} under parent {:?} \
                 (segments={:?}, inject_id_directive={}, pre_seed_doc={})",
                depth,
                seg,
                expected_parent,
                path_segments,
                inject_id_directive,
                pre_seed_doc
            );
            let doc = found.unwrap();
            prop_assert!(
                doc.is_page(),
                "doc {:?} at depth {} must carry the Page tag",
                seg,
                depth
            );
            prop_assert_eq!(
                &doc.parent_id,
                &expected_parent,
                "parent_id mismatch for {:?} at depth {} \
                 (segments={:?}, inject_id_directive={}, pre_seed_doc={})",
                seg,
                depth,
                path_segments,
                inject_id_directive,
                pre_seed_doc
            );
            expected_parent = doc.id.clone();
        }

        // Skip mutation phase if the baseline has no headlines (every
        // mutation variant in `text_mutation_strategy` targets a headline
        // via `headlines[idx % headlines.len()]`, which panics on empty).
        // The page-chain assertions above have already exercised the
        // ingest path, which is what these new generator dimensions test.
        if find_headlines(&initial_org).is_empty() {
            return Ok::<(), TestCaseError>(());
        }

        let ingested_org = tokio::fs::read_to_string(&fixture.file_path())
            .await
            .unwrap();

        // Apply text mutation to org file
        let mutated_org = match apply_text_mutation(&initial_org, &mutation) {
            Some(text) => text,
            None => return Ok::<(), TestCaseError>(()),
        };

        tokio::fs::write(&fixture.file_path(), &mutated_org)
            .await
            .unwrap();

        // on_file_changed → store update (also re-renders + rewrites the file)
        let _ = fixture
            .controller
            .on_file_changed(&fixture.file_path())
            .await
            .unwrap();

        // Read back the final file (on_file_changed may have re-rendered it)
        let final_org = tokio::fs::read_to_string(&fixture.file_path())
            .await
            .unwrap();
        // A whitespace-only file is refused until the user accepts the
        // removal, so the store keeps what it ingested before.
        let expected_org = if final_org.trim().is_empty() {
            &ingested_org
        } else {
            &final_org
        };
        let expected_parse = parse_org_file(
            &fixture.file_path(),
            expected_org,
            &EntityUri::no_parent(),
            &fixture.root_dir,
        )
        .unwrap();

        // The store should match what the final file on disk parses to.
        // Read under the RESOLVED leaf doc id (the page-chain walk above
        // ends with `expected_parent` = leaf): when `pre_seed_doc == false`
        // and the file carries no `#+ID:`, the controller mints its own
        // document id — `fixture.doc_id` never appears in the store.
        let stored = fixture.store.get_all_blocks(expected_parent.as_str());
        assert_blocks_equivalent(&expected_parse.blocks, &stored, "file_change_to_blocks");

        Ok::<(), TestCaseError>(())
    })
}

#[test]
fn test_sync_file_change_to_blocks() {
    // One change of each kind. Line 0 has no state, line 1 a state, and line 2
    // a state, a priority and a tag.
    let static_examples = [
        TextMutation::ReplaceTitle {
            headline_idx: 1,
            new_title: "Another title".to_string(),
        },
        TextMutation::AddTodoKeyword {
            headline_idx: 0,
            keyword: "DOING".to_string(),
        },
        TextMutation::RemoveTodoKeyword { headline_idx: 2 },
        TextMutation::AddTag {
            headline_idx: 1,
            tag: "a".to_string(),
        },
        TextMutation::SetPriority {
            headline_idx: 1,
            letter: 'B',
        },
        TextMutation::RemovePriority { headline_idx: 2 },
        TextMutation::AddNewHeadline {
            id: "00000000-0000-4000-8000-000000000001".to_string(),
            title: "One more".to_string(),
        },
        TextMutation::DeleteHeadline { headline_idx: 1 },
    ]
    .map(|mutation| FileChange {
        variant: 1,
        mutation,
        path_segments: vec!["aA".to_string()],
        inject_id_directive: true,
        pre_seed_doc: false,
    });
    for example in static_examples {
        file_change_reaches_the_store(example.clone())
            .unwrap_or_else(|e| panic!("static example {example:?}: {e}"));
    }
    TestRunner::new(ProptestConfig {
        cases: 100,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&file_change_strategy(), file_change_reaches_the_store)
    .unwrap_or_else(|e| panic!("{e}"));
}

// ============================================================================
// PBT: test_sync_todo_keywords_round_trip
// ============================================================================
//
// Targets the `inv-org-render-fixed-point` flake surfaced by the wide
// `general_e2e_pbt`: an org file with a `#+TODO:` header is ingested by
// `on_file_changed`, but `block_raw.properties.todo_keywords` ends up
// missing on the doc row — so a subsequent `OrgRenderer::render_document`
// from SQL drops the `#+TODO:` line, the renderer's output differs from
// the disk file, and the next `re_render_all_tracked` pass rewrites the
// file (echo-suppression loop risk).
//
// Detection path here:
//   1. Generate a varying TodoKeywordSet.
//   2. Build a minimal org file: `#+ID: <doc_id>\n#+TODO: <active> |
//      <done>\n…`.
//   3. Run `on_file_changed`. Per the controller, this calls
//      `doc_manager.update_metadata(doc_with_kws)`.
//   4. The hardened mock routes the metadata write through `build_block_params`
//      → simulate_sql_round_trip → `Block::try_from`, mirroring the real SQL
//      serialization seam. Any field dropped by that seam surfaces as a missing
//      key on read-back.
//   5. Read the doc back from the mock store via `get_by_id` and assert
//      `todo_keywords()` returns the same set we generated.

fn arb_keyword() -> impl Strategy<Value = String> {
    prop::sample::select(vec![
        "TODO",
        "DOING",
        "NEXT",
        "WAITING",
        "DONE",
        "CANCELLED",
        "CLOSED",
    ])
    .prop_map(String::from)
}

fn arb_keyword_set() -> impl Strategy<Value = Vec<TaskState>> {
    (
        prop::collection::vec(arb_keyword(), 1..=3),
        prop::collection::vec(arb_keyword(), 1..=2),
    )
        .prop_map(|(active, done)| {
            let mut states = Vec::new();
            for k in active {
                states.push(TaskState::active(&k));
            }
            for k in done {
                states.push(TaskState::done(&k));
            }
            states
        })
}

fn format_todo_line(states: &[TaskState]) -> String {
    let active: Vec<&str> = states
        .iter()
        .filter(|s| s.is_active())
        .map(|s| s.keyword.as_str())
        .collect();
    let done: Vec<&str> = states
        .iter()
        .filter(|s| s.is_done())
        .map(|s| s.keyword.as_str())
        .collect();
    let mut out = String::from("#+TODO:");
    if !active.is_empty() {
        out.push_str(&format!(" {}", active.join(" ")));
    }
    if !done.is_empty() {
        out.push_str(&format!(" | {}", done.join(" ")));
    }
    out
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 50,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// `#+TODO:` keyword set survives `on_file_changed` → metadata store
    /// round-trip. Fails if `build_block_params` (or any intermediate
    /// in the simulated SQL serialization) drops `todo_keywords` on the
    /// way to `block_raw.properties`.
    #[test]
    fn test_sync_todo_keywords_round_trip(kws in arb_keyword_set()) {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let temp_dir = tempfile::tempdir().unwrap();
            // pre_seed_doc=true: the leaf doc is already in MockDocumentManager,
            // so the doc-metadata path is exercised without the StubBlockOrdering
            // misalignment-check timing out on a separate ordering bug
            // (pre-existing infra issue in the ordering_replay tests).
            let mut fixture = TestFixture::new_with(
                temp_dir.path(),
                vec!["todo_round_trip".to_string()],
                true,
            );
            fixture.ensure_parent_dirs().await;
            fixture.controller.initialize().await.expect("initialize must succeed");

            let todo_line = format_todo_line(&kws);
            // Header-only org file: no headlines. The doc-metadata branch in
            // `on_file_changed` (compare parsed_kws vs existing_kws → call
            // update_metadata) fires regardless, and we skip the ordering
            // replay entirely.
            let org = format!("#+ID: {}\n{}\n", fixture.doc_id.id(), todo_line);
            tokio::fs::write(&fixture.file_path(), &org).await.unwrap();

            let _ = fixture
                .controller
                .on_file_changed(&fixture.file_path())
                .await
                .unwrap();

            let stored_doc = fixture
                .doc_manager
                .get_by_id(&fixture.doc_id)
                .await
                .unwrap()
                .expect("doc must exist in MockDocumentManager after on_file_changed");

            let actual_kws = stored_doc.todo_keywords();
            prop_assert!(
                actual_kws.is_some(),
                "stored doc lost todo_keywords after on_file_changed → metadata round-trip.\n\
                 Generated #+TODO line: {todo_line}\n\
                 Stored doc.properties: {:?}",
                stored_doc.properties,
            );
            let actual = actual_kws.unwrap();
            // Compare as canonical-JSON to ignore Vec ordering jitter from
            // parser internals (parser collects active then done; we generate
            // the same shape so direct equality on (active_set, done_set) is
            // also valid).
            let to_pair = |v: &[TaskState]| {
                let mut a: Vec<String> =
                    v.iter().filter(|s| s.is_active()).map(|s| s.keyword.clone()).collect();
                let mut d: Vec<String> =
                    v.iter().filter(|s| s.is_done()).map(|s| s.keyword.clone()).collect();
                a.sort();
                d.sort();
                (a, d)
            };
            prop_assert_eq!(
                to_pair(&actual),
                to_pair(&kws),
                "stored doc todo_keywords differ from generated set",
            );

            Ok::<(), TestCaseError>(())
        })?;
    }
}

// ============================================================================
// find_foreign_blocks regression tests
// ============================================================================

#[cfg(test)]
mod find_foreign_blocks_tests {
    use super::*;

    fn make_block(id: &str, parent_id: &str) -> Block {
        Block::new_text(EntityUri::from_raw(id), EntityUri::from_raw(parent_id), "")
    }

    /// `doc_id`'s page row followed by `blocks`: a block's document is its
    /// nearest page ancestor, so the page must be a row the store holds.
    fn with_page(doc_id: &str, blocks: Vec<Block>) -> Vec<Block> {
        let mut page = make_block(doc_id, "sentinel:no_parent");
        page.set_page(true);
        std::iter::once(page).chain(blocks).collect()
    }

    #[tokio::test]
    async fn nested_blocks_not_flagged_as_foreign() {
        // Simulate ClaudeCode.org's structure:
        //   doc:claude (document, parent=sentinel:no_parent)
        //     block:root (parent=doc:claude)
        //       block:child-a (parent=block:root)
        //       block:child-b (parent=block:root)
        //         block:grandchild (parent=block:child-b)
        let store = Arc::new(InMemoryBlockStore::new());

        store.seed_blocks(
            "block:doc-claude",
            with_page(
                "block:doc-claude",
                vec![
                    make_block("block:root", "block:doc-claude"),
                    make_block("block:child-a", "block:root"),
                    make_block("block:child-b", "block:root"),
                    make_block("block:grandchild", "block:child-b"),
                ],
            ),
        );

        let doc_uri = EntityUri::from_raw("block:doc-claude");

        // All these blocks belong to doc:claude — none should be flagged as
        // foreign
        let query_ids: Vec<EntityUri> = vec![
            EntityUri::from_raw("block:root"),
            EntityUri::from_raw("block:child-a"),
            EntityUri::from_raw("block:child-b"),
            EntityUri::from_raw("block:grandchild"),
        ];

        let conflicts = holon_filesystem::find_foreign_blocks(store.as_ref(), &query_ids, &doc_uri)
            .await
            .unwrap();
        assert!(
            conflicts.is_empty(),
            "Nested blocks should not be flagged as foreign, got: {:?}",
            conflicts,
        );
    }

    #[tokio::test]
    async fn blocks_from_other_document_flagged_correctly() {
        let store = Arc::new(InMemoryBlockStore::new());

        // Doc A owns block:x
        store.seed_blocks(
            "block:doc-a",
            with_page("block:doc-a", vec![make_block("block:x", "block:doc-a")]),
        );
        // Doc B is separate
        store.seed_blocks(
            "block:doc-b",
            with_page("block:doc-b", vec![make_block("block:y", "block:doc-b")]),
        );

        let doc_b_uri = EntityUri::from_raw("block:doc-b");

        // Ask if block:x is foreign to doc-b — it should be
        let query_ids = vec![EntityUri::from_raw("block:x")];
        let conflicts =
            holon_filesystem::find_foreign_blocks(store.as_ref(), &query_ids, &doc_b_uri)
                .await
                .unwrap();
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].0.id, EntityUri::from_raw("block:x"));
    }

    #[tokio::test]
    async fn deeply_nested_foreign_block_detected() {
        let store = Arc::new(InMemoryBlockStore::new());

        // Doc A has block:deep nested 3 levels deep
        store.seed_blocks(
            "block:doc-a",
            with_page(
                "block:doc-a",
                vec![
                    make_block("block:l1", "block:doc-a"),
                    make_block("block:l2", "block:l1"),
                    make_block("block:deep", "block:l2"),
                ],
            ),
        );
        store.seed_blocks(
            "block:doc-b",
            with_page(
                "block:doc-b",
                vec![make_block("block:other", "block:doc-b")],
            ),
        );

        let doc_b_uri = EntityUri::from_raw("block:doc-b");

        // block:deep belongs to doc-a, should be foreign to doc-b
        let query_ids = vec![EntityUri::from_raw("block:deep")];
        let conflicts =
            holon_filesystem::find_foreign_blocks(store.as_ref(), &query_ids, &doc_b_uri)
                .await
                .unwrap();
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].1, EntityUri::from_raw("block:doc-a"));
    }

    #[tokio::test]
    async fn empty_query_returns_empty() {
        let store = Arc::new(InMemoryBlockStore::new());
        store.seed_blocks(
            "block:doc-a",
            with_page("block:doc-a", vec![make_block("block:x", "block:doc-a")]),
        );
        let conflicts = holon_filesystem::find_foreign_blocks(
            store.as_ref(),
            &[],
            &EntityUri::from_raw("block:doc-a"),
        )
        .await
        .unwrap();
        assert!(conflicts.is_empty());
    }
}

// ============================================================================
// Test 7: FileSyncController::on_file_changed ordering replay
// ============================================================================

#[cfg(test)]
mod ordering_replay_tests {
    use super::*;

    /// Ordering stub whose `children()` reads the shared block store — like the
    /// real `SqlBlockOperations::children`, which reads the authority directly
    /// so `on_file_changed`'s post-create wait loop sees freshly-created blocks
    /// (a static children list makes that loop time out and bail loud). Records
    /// every `place_all()` call for assertion. SqlOnly (no upstream
    /// consolidator) → the controller routes order intent through `place_all`.
    struct RecordingOrderingStub {
        /// (parent, ordered_ids) per `place_all` call.
        pub place_all_calls: Mutex<Vec<(EntityUri, Vec<EntityUri>)>>,
        /// Block sink — the controller's only write target now the command bus
        /// is gone; tests assert against this same store.
        store: Arc<InMemoryBlockStore>,
    }

    impl RecordingOrderingStub {
        fn new(store: Arc<InMemoryBlockStore>) -> Self {
            Self {
                place_all_calls: Mutex::new(Vec::new()),
                store,
            }
        }
    }

    #[async_trait]
    impl BlockOrdering for RecordingOrderingStub {
        async fn place(
            &self,
            _: &EntityUri,
            _: &EntityUri,
            _: Option<&EntityUri>,
        ) -> BlockOrderingResult<()> {
            unimplemented!("RecordingOrderingStub: SqlOnly ingest routes order through place_all")
        }

        async fn place_all(
            &self,
            parent_id: &EntityUri,
            ordered_ids: &[EntityUri],
        ) -> BlockOrderingResult<()> {
            self.place_all_calls
                .lock()
                .unwrap()
                .push((parent_id.clone(), ordered_ids.to_vec()));
            Ok(())
        }

        async fn prev_sibling(&self, _: &EntityUri) -> BlockOrderingResult<Option<EntityUri>> {
            Ok(None)
        }

        async fn next_sibling(&self, _: &EntityUri) -> BlockOrderingResult<Option<EntityUri>> {
            unimplemented!("RecordingOrderingStub: only place_all() and children() are used")
        }

        async fn first_child(&self, _: &EntityUri) -> BlockOrderingResult<Option<EntityUri>> {
            unimplemented!("RecordingOrderingStub: only place_all() and children() are used")
        }

        async fn last_child(&self, _: &EntityUri) -> BlockOrderingResult<Option<EntityUri>> {
            unimplemented!("RecordingOrderingStub: only place_all() and children() are used")
        }

        async fn children(&self, parent_id: &EntityUri) -> BlockOrderingResult<Vec<EntityUri>> {
            Ok(self.store.children_of(parent_id))
        }

        async fn update_in_tree(
            &self,
            params: holon_api::StorageEntity,
        ) -> BlockOrderingResult<()> {
            self.store.upsert_from_params(&params);
            Ok(())
        }

        async fn delete_in_tree(
            &self,
            params: holon_api::StorageEntity,
        ) -> BlockOrderingResult<()> {
            let id = params
                .get("id")
                .and_then(|v| v.as_string())
                .expect("delete_in_tree: missing id");
            self.store.apply_delete(id);
            Ok(())
        }
    }

    fn build_recording_controller(
        temp_dir: &std::path::Path,
        doc_id: EntityUri,
    ) -> (
        Arc<InMemoryBlockStore>,
        FileSyncController,
        Arc<RecordingOrderingStub>,
        PathBuf,
    ) {
        let store = Arc::new(InMemoryBlockStore::new());
        let doc_manager = Arc::new(MockDocumentManager::new());

        // The ordering stub is the controller's only block sink (no command
        // bus). Share the store so the dispatched create/update/delete intents
        // land where the test asserts.
        let ordering = Arc::new(RecordingOrderingStub::new(store.clone()));

        let root_dir = temp_dir.to_path_buf();
        let controller = new_org_sync_controller(
            store.clone(),
            doc_manager.clone(),
            root_dir.clone(),
            ordering.clone(),
            Arc::new(holon_filesystem::RealFileSystem),
            std::sync::Arc::new(holon_api::SystemClock),
        );

        let doc_name = "order-test".to_string();

        let mut doc = Block::new_text(doc_id.clone(), EntityUri::no_parent(), doc_name.clone());
        doc.set_page(true);
        doc_manager.add_document(doc);

        let file_path = root_dir.join(format!("{doc_name}.org"));
        (store, controller, ordering, file_path)
    }

    /// Test 7a: without an upstream consolidator the ingest hands the order
    /// owner the file's TOTAL sibling order through one `place_all` on the
    /// first pass and after each change of the order. A file with the order of
    /// the store hands over nothing: an order that nobody asked for would look
    /// like a move in Holon.
    ///
    /// Two passes over one stub, so not a PBT: the orders themselves are drawn
    /// in `the_place_step_gives_the_store_the_wanted_order`.
    #[tokio::test]
    async fn ordering_replay_hands_owner_total_order_only_when_it_changed() {
        let temp_dir = tempfile::tempdir().unwrap();
        let doc_id = EntityUri::block_random();
        let names = [(); 3].map(|()| uuid::Uuid::new_v4().to_string());
        let file = |order: [usize; 3]| {
            let lines =
                order.map(|i| format!("* line {i}\n:PROPERTIES:\n:ID: {}\n:END:\n", names[i]));
            lines.concat()
        };
        let ids = |order: [usize; 3]| order.map(|i| EntityUri::block(&names[i])).to_vec();
        let pass = async |stored: Vec<Block>, text: String| {
            let (store, mut controller, ordering, path) =
                build_recording_controller(temp_dir.path(), doc_id.clone());
            store.seed_blocks(doc_id.as_str(), stored);
            controller.initialize().await.expect("initialize");
            tokio::fs::write(&path, text).await.unwrap();
            // macOS: /var is a link to /private/var.
            let path = path.canonicalize().expect("canonicalize the file path");
            let _ = controller
                .on_file_changed(&path)
                .await
                .expect("on_file_changed");
            let calls = ordering.place_all_calls.lock().unwrap().clone();
            (store.get_all_blocks(doc_id.as_str()), calls)
        };

        let (stored, first) = pass(Vec::new(), file([0, 1, 2])).await;
        assert_eq!(stored.len(), 3, "the first pass creates the lines");
        assert_eq!(first, vec![(doc_id.clone(), ids([0, 1, 2]))], "first pass");

        let (_, unchanged) = pass(stored.clone(), file([0, 1, 2])).await;
        assert_eq!(unchanged, vec![], "an unchanged file writes no order");

        let (_, changed) = pass(stored, file([2, 0, 1])).await;
        assert_eq!(
            changed,
            vec![(doc_id.clone(), ids([2, 0, 1]))],
            "a changed order is handed over whole"
        );
    }

    /// Test 7b: a freshly-created block reaches the order owner in document
    /// order — one `place_all` for its parent containing it.
    #[tokio::test]
    async fn ordering_replay_calls_place_for_misaligned_block() {
        let temp_dir = tempfile::tempdir().unwrap();

        let single_block_org = "\
* the block
";
        let doc_id = EntityUri::block_random();
        let (store, mut controller, ordering, file_path) =
            build_recording_controller(temp_dir.path(), doc_id.clone());

        controller.initialize().await.expect("initialize");
        tokio::fs::write(&file_path, single_block_org)
            .await
            .unwrap();
        // Canonicalize after writing (macOS: /var → /private/var symlink).
        let canonical_path = file_path.canonicalize().expect("canonicalize file_path");
        let _ = controller
            .on_file_changed(&canonical_path)
            .await
            .expect("on_file_changed");

        let stored_blocks = store.get_all_blocks(doc_id.as_str());
        assert_eq!(stored_blocks.len(), 1, "one block ingested");
        let place_all_calls = ordering.place_all_calls.lock().unwrap().clone();
        assert_eq!(
            place_all_calls,
            vec![(doc_id, vec![stored_blocks[0].id.clone()])],
            "exactly one total-order hand-off expected for the new block"
        );
    }
}

// ============================================================================
// Test 8: cold-boot fast-path must be Loro-aware (WP-D / I2)
//
// Regression guard for the 2026-07-06 reset hole: on cold boot the fast path
// skipped org ingest whenever the on-disk hash equalled the SQL-persisted
// `file.content_hash` — a SQL-ONLY check. After a reset (fresh empty `.loro`
// but SQL kept the matching hash) it wrongly decided "already ingested" and
// skipped, leaving the Loro tree empty and SQL/Loro silently diverged.
//
// The fix requires the content present in EVERY active store: skip only when
// the SQL hash matches AND (when Loro is active) the doc's root block is in the
// Loro tree. These tests inject the Loro-presence signal through
// `BlockOrdering::in_tree` (the exact seam the fix consults) and assert the
// skip decision flips on it.
// ============================================================================
#[cfg(test)]
mod fast_path_loro_presence_tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering as AtomicOrdering;

    use super::*;

    /// BlockReader that round-trips `file.content_hash` across a simulated
    /// reboot: `persist_file_hash` captures into a shared map,
    /// `load_file_projections` serves it back — so a second controller's
    /// `initialize()` arms the fast path with the hash the first boot
    /// stamped (no hand-computed hash, no coupling to the renderer version
    /// or consolidator tag).
    struct HashCapturingReader {
        inner: Arc<InMemoryBlockStore>,
        hashes: Arc<Mutex<HashMap<String, holon_filesystem::FileProjection>>>,
    }

    #[async_trait]
    impl BlockReader for HashCapturingReader {
        async fn get_blocks(&self, doc_id: &EntityUri) -> Result<Vec<Block>> {
            self.inner.get_blocks(doc_id).await
        }
        async fn doc_block_topology(
            &self,
            doc_id: &EntityUri,
        ) -> Result<Vec<(EntityUri, EntityUri)>> {
            self.inner.doc_block_topology(doc_id).await
        }
        async fn get_block_authoritative(&self, id: &EntityUri) -> Result<Option<Block>> {
            self.inner.get_block_authoritative(id).await
        }
        async fn iter_documents_with_blocks(&self) -> Result<Vec<(EntityUri, Vec<Block>)>> {
            self.inner.iter_documents_with_blocks().await
        }
        async fn load_file_projections(
            &self,
        ) -> Result<Vec<(EntityUri, holon_filesystem::FileProjection)>> {
            Ok(self
                .hashes
                .lock()
                .unwrap()
                .iter()
                .map(|(k, projection)| {
                    (
                        EntityUri::parse(k).expect("stored file uri"),
                        projection.clone(),
                    )
                })
                .collect())
        }
        async fn persist_file_projection(
            &self,
            uri: &EntityUri,
            _: &str,
            _: &str,
            projection: &holon_filesystem::FileProjection,
        ) -> Result<()> {
            let mut rows = self.hashes.lock().unwrap();
            projection.take_page_from(rows.values_mut());
            rows.insert(uri.as_str().to_string(), projection.clone());
            Ok(())
        }
    }

    /// Ordering stub whose `in_tree` answer is injectable, and which counts
    /// every mutating call. A non-zero count means `on_file_changed` did NOT
    /// take the fast-path skip — it ran the ingest. `create_in_tree` keeps the
    /// default (`Ok(false)` → SqlOnly) so content-block creates route through
    /// `update_in_tree` (no downstream projection needed).
    struct PresenceOrdering {
        store: Arc<InMemoryBlockStore>,
        root_in_tree: AtomicBool,
        mutations: AtomicUsize,
        /// parent uri → child ids in insertion order. Populated by
        /// `update_in_tree` so the ingest's post-create `children()` wait loop
        /// (which polls until every just-created block is visible to the
        /// ordering layer) observes the blocks this ingest wrote.
        child_order: Mutex<HashMap<String, Vec<String>>>,
    }

    impl PresenceOrdering {
        fn new(store: Arc<InMemoryBlockStore>, root_in_tree: bool) -> Self {
            Self {
                store,
                root_in_tree: AtomicBool::new(root_in_tree),
                mutations: AtomicUsize::new(0),
                child_order: Mutex::new(HashMap::new()),
            }
        }
        fn bump(&self) {
            self.mutations.fetch_add(1, AtomicOrdering::SeqCst);
        }
        fn mutation_count(&self) -> usize {
            self.mutations.load(AtomicOrdering::SeqCst)
        }
    }

    #[async_trait]
    impl BlockOrdering for PresenceOrdering {
        async fn place(
            &self,
            _: &EntityUri,
            _: &EntityUri,
            _: Option<&EntityUri>,
        ) -> BlockOrderingResult<()> {
            self.bump();
            Ok(())
        }
        async fn prev_sibling(&self, _: &EntityUri) -> BlockOrderingResult<Option<EntityUri>> {
            Ok(None)
        }
        async fn next_sibling(&self, _: &EntityUri) -> BlockOrderingResult<Option<EntityUri>> {
            Ok(None)
        }
        async fn first_child(&self, _: &EntityUri) -> BlockOrderingResult<Option<EntityUri>> {
            Ok(None)
        }
        async fn last_child(&self, _: &EntityUri) -> BlockOrderingResult<Option<EntityUri>> {
            Ok(None)
        }
        async fn children(&self, parent_id: &EntityUri) -> BlockOrderingResult<Vec<EntityUri>> {
            Ok(self
                .child_order
                .lock()
                .unwrap()
                .get(parent_id.as_str())
                .map(|ids| ids.iter().map(|s| EntityUri::from_raw(s)).collect())
                .unwrap_or_default())
        }
        async fn ever_seen(&self, _: &EntityUri) -> BlockOrderingResult<Seen> {
            Ok(if self.root_in_tree.load(AtomicOrdering::SeqCst) {
                Seen::Live
            } else {
                Seen::Never
            })
        }
        async fn update_in_tree(
            &self,
            params: holon_api::StorageEntity,
        ) -> BlockOrderingResult<()> {
            self.bump();
            let block = self.store.merged(&params);
            {
                let mut order = self.child_order.lock().unwrap();
                let siblings = order
                    .entry(block.parent_id.as_str().to_string())
                    .or_default();
                let child = block.id.as_str().to_string();
                if !siblings.contains(&child) {
                    siblings.push(child);
                }
            }
            self.store.apply_upsert(block);
            Ok(())
        }
        async fn delete_in_tree(
            &self,
            params: holon_api::StorageEntity,
        ) -> BlockOrderingResult<()> {
            self.bump();
            let id = params
                .get("id")
                .and_then(|v| v.as_string())
                .expect("delete_in_tree: missing id");
            self.store.apply_delete(id);
            Ok(())
        }
    }

    /// Boot 1: fresh vault, empty hash cache → full ingest, stamps the hash.
    /// Returns the shared hash map, the shared doc manager, and the canonical
    /// on-disk (now renderer-canonical) file path.
    async fn boot_once_and_stamp_hash(
        root_dir: &std::path::Path,
    ) -> (
        Arc<Mutex<HashMap<String, holon_filesystem::FileProjection>>>,
        Arc<MockDocumentManager>,
        PathBuf,
        EntityUri,
    ) {
        let hashes = Arc::new(Mutex::new(HashMap::new()));
        let store = Arc::new(InMemoryBlockStore::new());
        let reader = Arc::new(HashCapturingReader {
            inner: store.clone(),
            hashes: hashes.clone(),
        });
        let doc_manager = Arc::new(MockDocumentManager::new());
        let ordering = Arc::new(PresenceOrdering::new(store.clone(), true));

        let doc_id = EntityUri::block_random();
        let mut doc = Block::new_text(
            doc_id.clone(),
            EntityUri::no_parent(),
            "reset-doc".to_string(),
        );
        doc.set_page(true);
        doc_manager.add_document(doc);

        let mut controller = new_org_sync_controller(
            reader,
            doc_manager.clone(),
            root_dir.to_path_buf(),
            ordering.clone(),
            Arc::new(holon_filesystem::RealFileSystem),
            std::sync::Arc::new(holon_api::SystemClock),
        );

        let stable_block_uuid = uuid::Uuid::new_v4().to_string();
        let file_path = root_dir.join("reset-doc.org");
        let initial_org = format!("* only block\n:PROPERTIES:\n:ID: {stable_block_uuid}\n:END:\n");
        tokio::fs::write(&file_path, &initial_org).await.unwrap();
        let canonical = file_path.canonicalize().expect("canonicalize");

        controller.initialize().await.expect("initialize boot 1");
        let _ = controller
            .on_file_changed(&canonical)
            .await
            .expect("boot 1 on_file_changed");

        assert!(
            !hashes.lock().unwrap().is_empty(),
            "boot 1 must stamp file.content_hash so the fast path can arm on boot 2"
        );
        (hashes, doc_manager, canonical, doc_id)
    }

    /// Boot 2: reuse the stamped hash so the fast path is armed, then vary only
    /// the Loro presence signal. Returns how many block mutations the ingest
    /// performed (0 = fast path skipped).
    async fn boot_again_with_loro_presence(
        root_dir: &std::path::Path,
        hashes: Arc<Mutex<HashMap<String, holon_filesystem::FileProjection>>>,
        doc_manager: Arc<MockDocumentManager>,
        canonical: &std::path::Path,
        loro_has_root: bool,
    ) -> usize {
        let store = Arc::new(InMemoryBlockStore::new());
        let reader = Arc::new(HashCapturingReader {
            inner: store.clone(),
            hashes,
        });
        let ordering = Arc::new(PresenceOrdering::new(store.clone(), loro_has_root));
        let mut controller = new_org_sync_controller(
            reader,
            doc_manager,
            root_dir.to_path_buf(),
            ordering.clone(),
            Arc::new(holon_filesystem::RealFileSystem),
            std::sync::Arc::new(holon_api::SystemClock),
        );

        controller.initialize().await.expect("initialize boot 2");
        let _ = controller
            .on_file_changed(canonical)
            .await
            .expect("boot 2 on_file_changed");
        ordering.mutation_count()
    }

    /// The bug: SQL hash matches but the Loro tree is empty (reset) → the fast
    /// path MUST NOT skip; ingest must run to repopulate Loro.
    #[tokio::test]
    async fn fast_path_reingests_when_loro_tree_empty() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (hashes, doc_manager, canonical, _doc_id) =
            boot_once_and_stamp_hash(temp_dir.path()).await;

        let mutations = boot_again_with_loro_presence(
            temp_dir.path(),
            hashes,
            doc_manager,
            &canonical,
            /* loro_has_root = */ false,
        )
        .await;

        assert!(
            mutations > 0,
            "fast path skipped ingest despite an empty Loro tree — SQL and Loro would stay \
             silently diverged (the WP-D / I2 regression)"
        );
    }

    /// Control: SQL hash matches AND the Loro tree holds the doc root → the
    /// fast path is still allowed to skip (no cold-boot perf regression).
    #[tokio::test]
    async fn fast_path_still_skips_when_content_present_in_all_stores() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (hashes, doc_manager, canonical, _doc_id) =
            boot_once_and_stamp_hash(temp_dir.path()).await;

        let mutations = boot_again_with_loro_presence(
            temp_dir.path(),
            hashes,
            doc_manager,
            &canonical,
            /* loro_has_root = */ true,
        )
        .await;

        assert_eq!(
            mutations, 0,
            "fast path should skip when content is present in every active store"
        );
    }
}

// ============================================================================
// Test 8: initial-scan batched feed barrier (boot ingest latency, Options 0+1)
// ============================================================================

#[cfg(test)]
mod initial_scan_batched_barrier_tests {
    use std::path::Path;

    use super::*;

    /// Ordering stub whose `children()` reads the shared block store (like the
    /// real `SqlBlockOperations::children`, which reads the authority directly
    /// so the scan's `place` loop sees freshly-created blocks) — so wait B
    /// resolves immediately instead of hanging. SqlOnly by default (no
    /// upstream consolidator), so creates flow through `update_in_tree`
    /// into the store.
    struct ScanOrderingStub {
        store: Arc<InMemoryBlockStore>,
    }

    #[async_trait]
    impl BlockOrdering for ScanOrderingStub {
        async fn place(
            &self,
            _: &EntityUri,
            _: &EntityUri,
            _: Option<&EntityUri>,
        ) -> BlockOrderingResult<()> {
            Ok(())
        }

        async fn place_all(&self, _: &EntityUri, _: &[EntityUri]) -> BlockOrderingResult<()> {
            Ok(())
        }

        async fn prev_sibling(&self, _: &EntityUri) -> BlockOrderingResult<Option<EntityUri>> {
            Ok(None)
        }
        async fn next_sibling(&self, _: &EntityUri) -> BlockOrderingResult<Option<EntityUri>> {
            Ok(None)
        }
        async fn first_child(&self, _: &EntityUri) -> BlockOrderingResult<Option<EntityUri>> {
            Ok(None)
        }
        async fn last_child(&self, _: &EntityUri) -> BlockOrderingResult<Option<EntityUri>> {
            Ok(None)
        }

        async fn children(&self, parent_id: &EntityUri) -> BlockOrderingResult<Vec<EntityUri>> {
            Ok(self.store.children_of(parent_id))
        }

        async fn update_in_tree(
            &self,
            params: holon_api::StorageEntity,
        ) -> BlockOrderingResult<()> {
            self.store.upsert_from_params(&params);
            Ok(())
        }

        async fn delete_in_tree(
            &self,
            params: holon_api::StorageEntity,
        ) -> BlockOrderingResult<()> {
            let id = params
                .get("id")
                .and_then(|v| v.as_string())
                .expect("delete_in_tree: missing id");
            self.store.apply_delete(id);
            Ok(())
        }
    }

    /// A BlockReader that delegates reads to the shared store but whose feed
    /// NEVER converges — models a stalled projection/CDC. Drives the
    /// `finish_initial_scan` fail-loud path. `blocks_in_feed_count` reports 0
    /// (no progress ever) so the progress-grounded barrier declares a stall
    /// after ONE no-progress window.
    struct StallingReader {
        store: Arc<InMemoryBlockStore>,
    }

    #[async_trait]
    impl BlockReader for StallingReader {
        async fn get_blocks(&self, doc_id: &EntityUri) -> Result<Vec<Block>> {
            self.store.get_blocks(doc_id).await
        }
        async fn doc_block_topology(
            &self,
            doc_id: &EntityUri,
        ) -> Result<Vec<(EntityUri, EntityUri)>> {
            self.store.doc_block_topology(doc_id).await
        }
        async fn get_block_authoritative(&self, id: &EntityUri) -> Result<Option<Block>> {
            self.store.get_block_authoritative(id).await
        }
        async fn iter_documents_with_blocks(&self) -> Result<Vec<(EntityUri, Vec<Block>)>> {
            self.store.iter_documents_with_blocks().await
        }
        async fn wait_for_blocks_in_feed(&self, _: &[String], _: u64) -> bool {
            false // feed never converges
        }
        async fn blocks_in_feed_count(&self, _: &[String]) -> usize {
            0 // and never makes progress
        }
    }

    /// A BlockReader whose feed converges SLOWLY: every
    /// `wait_for_blocks_in_feed` slice "times out" (returns false) but
    /// releases another chunk of ids, so `blocks_in_feed_count` keeps
    /// rising. Models a healthy projection under cold-boot load — exactly
    /// the condition where the old fixed wall-clock budget expired early
    /// (real vault 2026-07-12). The progress-grounded barrier must keep
    /// waiting to completion; the pre-fix single fixed-budget wait fails on
    /// the first slice. Deterministic: progress is per-CALL, not
    /// per-elapsed-time, so the test is not tuned to timing.
    struct SlowFeedReader {
        store: Arc<InMemoryBlockStore>,
        released: std::sync::atomic::AtomicUsize,
        chunk: usize,
    }

    #[async_trait]
    impl BlockReader for SlowFeedReader {
        async fn get_blocks(&self, doc_id: &EntityUri) -> Result<Vec<Block>> {
            self.store.get_blocks(doc_id).await
        }
        async fn doc_block_topology(
            &self,
            doc_id: &EntityUri,
        ) -> Result<Vec<(EntityUri, EntityUri)>> {
            self.store.doc_block_topology(doc_id).await
        }
        async fn get_block_authoritative(&self, id: &EntityUri) -> Result<Option<Block>> {
            self.store.get_block_authoritative(id).await
        }
        async fn iter_documents_with_blocks(&self) -> Result<Vec<(EntityUri, Vec<Block>)>> {
            self.store.iter_documents_with_blocks().await
        }
        async fn wait_for_blocks_in_feed(&self, ids: &[String], _: u64) -> bool {
            let now = self
                .released
                .fetch_add(self.chunk, std::sync::atomic::Ordering::SeqCst)
                + self.chunk;
            now >= ids.len()
        }
        async fn blocks_in_feed_count(&self, ids: &[String]) -> usize {
            self.released
                .load(std::sync::atomic::Ordering::SeqCst)
                .min(ids.len())
        }
    }

    fn build_scan_controller(
        root: &Path,
        reader: Arc<dyn BlockReader>,
        store: Arc<InMemoryBlockStore>,
    ) -> FileSyncController {
        build_scan_controller_with_docs(root, reader, store, Arc::new(MockDocumentManager::new()))
    }

    fn build_scan_controller_with_docs(
        root: &Path,
        reader: Arc<dyn BlockReader>,
        store: Arc<InMemoryBlockStore>,
        doc_manager: Arc<MockDocumentManager>,
    ) -> FileSyncController {
        let ordering = Arc::new(ScanOrderingStub { store });
        new_org_sync_controller(
            reader,
            doc_manager,
            root.to_path_buf(),
            ordering,
            Arc::new(holon_filesystem::RealFileSystem),
            std::sync::Arc::new(holon_api::SystemClock),
        )
    }

    fn org_file(idx: usize, blocks: usize) -> String {
        let mut s = format!("#+ID: file-{idx}\n\n");
        for j in 0..blocks {
            s.push_str(&format!(
                "* Block {idx}-{j}\n:PROPERTIES:\n:ID: p{idx}_{j}\n:END:\nBody {idx}-{j}.\n\n"
            ));
        }
        s
    }

    /// Batched barrier ingests every file's blocks correctly and `place_all`
    /// order is preserved — the end-of-scan convergence wait succeeds and the
    /// scan flag is cleared. Proves the batched path does not drop blocks.
    #[tokio::test]
    async fn initial_scan_batched_barrier_ingests_all_files() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store = Arc::new(InMemoryBlockStore::new());
        let mut controller = build_scan_controller(temp_dir.path(), store.clone(), store.clone());
        controller.initialize().await.expect("initialize");

        const FILES: usize = 12;
        const BLOCKS: usize = 5;
        let mut paths = Vec::new();
        for i in 0..FILES {
            let p = temp_dir.path().join(format!("page-{i}.org"));
            tokio::fs::write(&p, org_file(i, BLOCKS)).await.unwrap();
            paths.push(p.canonicalize().expect("canonicalize"));
        }

        // Drive the initial scan exactly as `run_file_sync_controller` does.
        controller.begin_initial_scan();
        assert!(controller.in_initial_scan(), "flag on during scan");
        for p in &paths {
            let _ = controller
                .on_file_changed(p)
                .await
                .unwrap_or_else(|e| panic!("on_file_changed {}: {e:#}", p.display()));
        }
        controller
            .finish_initial_scan(30_000)
            .await
            .expect("finish_initial_scan should converge (in-memory feed = true)");

        // Steady-state guard: flag cleared after finish.
        assert!(
            !controller.in_initial_scan(),
            "scan flag must be off after finish_initial_scan"
        );

        // Every file's every block landed in block_raw (the store).
        for i in 0..FILES {
            let doc_blocks = store.get_all_blocks(&format!("block:file-{i}"));
            let ids: BTreeSet<String> = doc_blocks.iter().map(|b| b.id.id().to_string()).collect();
            for j in 0..BLOCKS {
                assert!(
                    ids.contains(&format!("p{i}_{j}")),
                    "file {i}: block p{i}_{j} missing after batched scan; got {ids:?}"
                );
            }
        }
    }

    /// A stalled feed makes the SINGLE end-of-scan convergence wait fail loud —
    /// never a silent continue. The per-file ingest still succeeds (block_raw
    /// is synchronous; the count-check passes), so the failure surfaces
    /// only at `finish_initial_scan`, which is where
    /// `run_file_sync_controller` routes it into `signal_error`.
    #[tokio::test]
    async fn initial_scan_feed_stall_fails_loud() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store = Arc::new(InMemoryBlockStore::new());
        let reader = Arc::new(StallingReader {
            store: store.clone(),
        });
        let mut controller = build_scan_controller(temp_dir.path(), reader, store.clone());
        controller.initialize().await.expect("initialize");

        let p = temp_dir.path().join("page-0.org");
        tokio::fs::write(&p, org_file(0, 3)).await.unwrap();
        let p = p.canonicalize().expect("canonicalize");

        controller.begin_initial_scan();
        let _ = controller
            .on_file_changed(&p)
            .await
            .expect("per-file ingest succeeds (block_raw synchronous)");

        let err = controller
            .finish_initial_scan(200)
            .await
            .expect_err("finish_initial_scan must bail loud when the feed never converges");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("did not converge"),
            "expected a fail-loud convergence error, got: {msg}"
        );
        // Even on failure the flag is cleared (take()), so no leak into
        // runtime.
        assert!(!controller.in_initial_scan());
    }

    /// The scan flag never leaks into steady-state: it is on between begin and
    /// finish and off afterwards, even with an empty vault.
    #[tokio::test]
    async fn scan_flag_off_after_finish() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store = Arc::new(InMemoryBlockStore::new());
        let mut controller = build_scan_controller(temp_dir.path(), store.clone(), store.clone());
        controller.initialize().await.expect("initialize");

        assert!(!controller.in_initial_scan(), "off before begin");
        controller.begin_initial_scan();
        assert!(controller.in_initial_scan(), "on after begin");
        controller
            .finish_initial_scan(30_000)
            .await
            .expect("empty scan converges trivially");
        assert!(!controller.in_initial_scan(), "off after finish");
    }

    /// Real-vault cold-boot escape (2026-07-12, Martin's vault): a
    /// folder-companion file (`Journals.org`, `#+ID: journals`) inlines OTHER
    /// page-files' doc-roots as headings TOGETHER WITH their child blocks. The
    /// pre-fix ingest (a) re-parented/updated those children into the
    /// companion's document — stealing them from the owning page-file — and
    /// (b) counted the whole inlined subtree in the post-ingest `get_blocks`
    /// gate, which the Page-boundary doc walk can structurally NEVER return
    /// ("expected 22 blocks, cache has 5"), so the file failed ingest forever,
    /// was quarantined from write-back, and every retry flooded the log.
    ///
    /// With file-authority extended to the whole inlined subtree: ingest
    /// succeeds, the owner's blocks are untouched (stale companion copies do
    /// NOT clobber them), the companion doc holds exactly its own blocks, and
    /// the file on disk is left byte-identical (write-back deferred, no
    /// de-inline from this path).
    #[tokio::test]
    async fn companion_inlining_foreign_page_subtree_ingests_clean() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store = Arc::new(InMemoryBlockStore::new());
        let doc_manager = Arc::new(MockDocumentManager::new());

        // Pre-existing page-file document `block:d1` (as the scan would have
        // created from `Journals/2026-07-10.org`) with two children.
        let d1 = EntityUri::from_raw("block:d1");
        let mut page = Block::new_text(d1.clone(), EntityUri::no_parent(), "2026-07-10");
        page.set_page(true);
        doc_manager.add_document(page);
        let c1 = Block::new_text(EntityUri::from_raw("block:c1"), d1.clone(), "entry one");
        let c2 = Block::new_text(EntityUri::from_raw("block:c2"), d1.clone(), "entry two");
        store.seed_blocks("block:d1", vec![c1, c2]);

        let mut controller = build_scan_controller_with_docs(
            temp_dir.path(),
            store.clone(),
            store.clone(),
            doc_manager,
        );
        controller.initialize().await.expect("initialize");

        // Companion file: two own blocks + the foreign page root inlined as a
        // heading with STALE copies of its children.
        let companion = "#+ID: journals\n\n* Own block A\n:PROPERTIES:\n:ID: own-a\n:END:\n\n* \
                         2026-07-10\n:PROPERTIES:\n:ID: d1\n:END:\n\n** entry one \
                         STALE\n:PROPERTIES:\n:ID: c1\n:END:\n\n** entry two \
                         STALE\n:PROPERTIES:\n:ID: c2\n:END:\n\n* Own block B\n:PROPERTIES:\n:ID: \
                         own-b\n:END:\n";
        let p = temp_dir.path().join("Journals.org");
        tokio::fs::write(&p, companion).await.unwrap();
        let p = p.canonicalize().expect("canonicalize");

        controller.begin_initial_scan();
        let _ = controller
            .on_file_changed(&p)
            .await
            .expect("companion ingest must succeed — the inlined foreign subtree is skipped");
        controller
            .finish_initial_scan(30_000)
            .await
            .expect("scan converges");

        // Owner authoritative: the page-file's blocks are untouched — the
        // companion's stale copies did not clobber content or re-parent.
        let owner_blocks = store.get_all_blocks("block:d1");
        let contents: BTreeSet<String> = owner_blocks.iter().map(|b| b.content.clone()).collect();
        assert!(
            contents.contains("entry one") && contents.contains("entry two"),
            "owner page-file blocks must survive un-clobbered, got {contents:?}"
        );

        // Companion doc holds exactly its own blocks.
        let journal_blocks = store.get_all_blocks("block:journals");
        let ids: BTreeSet<String> = journal_blocks
            .iter()
            .map(|b| b.id.id().to_string())
            .collect();
        assert!(
            ids.contains("own-a") && ids.contains("own-b"),
            "companion's own blocks must land, got {ids:?}"
        );
        assert!(
            !ids.contains("c1") && !ids.contains("c2") && !ids.contains("d1"),
            "foreign page subtree must NOT be stolen into the companion doc, got {ids:?}"
        );

        // Disk byte-identical: this ingest never de-inlines the user's file.
        let disk_after = tokio::fs::read_to_string(&p).await.unwrap();
        assert_eq!(disk_after, companion, "companion file must be left as-is");

        // No quarantine: a subsequent external change ingests fine too.
        let _ = controller
            .on_file_changed(&p)
            .await
            .expect("re-ingest of the unchanged companion stays clean");
    }

    /// Scaled cold boot: hundreds of files (thousands of blocks) over a feed
    /// that is HEALTHY but SLOW — every wait slice "times out" while ids keep
    /// landing. The old fixed wall-clock budget (`wait_for_blocks_in_feed(ids,
    /// budget)` once) fails on the first slice; the progress-grounded barrier
    /// must ride the progress to completion. Progress is per-call, not
    /// per-elapsed-time, so the test is deterministic and the fix cannot be
    /// "tuned" to its timing.
    #[tokio::test]
    async fn scaled_cold_boot_slow_feed_converges_via_progress() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store = Arc::new(InMemoryBlockStore::new());
        let reader = Arc::new(SlowFeedReader {
            store: store.clone(),
            released: std::sync::atomic::AtomicUsize::new(0),
            chunk: 37, // ids released per wait slice; many slices needed
        });
        let mut controller = build_scan_controller(temp_dir.path(), reader, store.clone());
        controller.initialize().await.expect("initialize");

        const FILES: usize = 250;
        const BLOCKS: usize = 5;
        let mut paths = Vec::new();
        for i in 0..FILES {
            let p = temp_dir.path().join(format!("page-{i}.org"));
            tokio::fs::write(&p, org_file(i, BLOCKS)).await.unwrap();
            paths.push(p.canonicalize().expect("canonicalize"));
        }

        controller.begin_initial_scan();
        for p in &paths {
            let _ = controller
                .on_file_changed(p)
                .await
                .unwrap_or_else(|e| panic!("on_file_changed {}: {e:#}", p.display()));
        }
        // Small stall window: irrelevant to a feed that keeps progressing.
        controller
            .finish_initial_scan(50)
            .await
            .expect("a slow-but-progressing feed must converge, not time out");

        for i in 0..FILES {
            let doc_blocks = store.get_all_blocks(&format!("block:file-{i}"));
            assert_eq!(
                doc_blocks.len(),
                BLOCKS,
                "file {i}: all blocks must land at scale"
            );
        }
    }
}

// ============================================================================
// Atomic file-rename port (Rename lane, 2026-07-27)
// ============================================================================
//
// A user `mv A.org B.org` inside the vault. The pre-atomic pipeline saw this as
// Remove(A) + Create(B): the Remove half (or a poll tick that finds A gone)
// routes to `on_file_deleted`, whose D3 guard CANNOT tell a rename from a
// delete when the page title has not yet followed the file (its authoritative
// title-chain still points at A), so it cascade-deletes the very doc the move
// re-homed. The atomic `on_file_renamed(from, to)` carries BOTH paths in one
// call and re-homes the doc WITHOUT any delete window.
//
// Driven at the `FileSyncController` boundary (real controller, in-memory store
// + doc manager, real on-disk files) — the level the parked keystone.jsonl case
// could not reach without the atomic port. The doc-root Page lives in the mock
// `DocumentManager` (as it lives in `block_raw` in prod); child blocks land in
// the store. The cascade's observable here is the CHILD deletion; the atomic
// path's observables are child survival + the doc-root retitled in the store.
mod atomic_rename_tests {
    use super::*;

    /// Write `test.org` (`#+ID:` + one child) and ingest it so the store +
    /// `last_projection` are established.
    async fn seed_and_ingest(fx: &mut TestFixture, child: &Block) {
        fx.ensure_parent_dirs().await;
        let baseline = vec![child.clone()];
        fx.seed_blocks(&baseline);
        let org_children = OrgRenderer::render_entitys(&baseline, &fx.file_path(), &fx.doc_id)
            .expect("org render")
            .text;
        let org = format!("#+ID: {}\n{}", fx.doc_id.id(), org_children);
        tokio::fs::write(&fx.file_path(), org.as_bytes())
            .await
            .expect("write test.org");
        let _ = fx
            .controller
            .on_file_changed(&fx.file_path())
            .await
            .expect("initial ingest of test.org");
    }

    /// The POLL-backstop path is safety-netted too. When the destination is
    /// ingested (Create half) and the source's disappearance is discovered by
    /// `poll_tracked_files` (rather than an explicit Remove event), the
    /// resulting `on_file_deleted` for the source must NOT cascade-delete the
    /// re-homed doc — the id-based reunification finds the doc alive at the new
    /// path and re-homes instead. (Before the refutation fix this poll path
    /// cascade-deleted the live doc.)
    #[tokio::test]
    async fn nonatomic_rename_via_poll_is_rescued_by_reunification() {
        let temp = tempfile::tempdir().unwrap();
        let mut fx = TestFixture::new(temp.path());
        let child = Block::new_text(
            EntityUri::block_random(),
            fx.doc_id.clone(),
            "child body".to_string(),
        );
        seed_and_ingest(&mut fx, &child).await;

        assert!(
            BlockReader::get_block_authoritative(&*fx.store, &child.id)
                .await
                .unwrap()
                .is_some(),
            "precondition: child block ingested into the store"
        );

        let old = fx.file_path();
        let moved = fx.root_dir.join("moved.org");
        tokio::fs::rename(&old, &moved).await.unwrap();

        // Create(B) half, then a poll tick discovers A gone →
        // on_file_deleted(A).
        let _ = fx.controller.on_file_changed(&moved).await.unwrap();
        fx.controller.poll_tracked_files().await.unwrap();

        assert_eq!(
            fx.store.delete_count(),
            0,
            "the poll-discovered disappearance of the renamed-away source must be rescued by \
             id-based reunification — NOT cascade-deleted"
        );
        assert!(
            BlockReader::get_block_authoritative(&*fx.store, &child.id)
                .await
                .unwrap()
                .is_some(),
            "child block survives a poll-discovered rename"
        );
    }

    /// The atomic port: the SAME `mv`, one `on_file_renamed` call, keeps the
    /// child intact (NO cascade), and retitles the doc-root to the new file
    /// stem (file-move spec D2). A poll tick after the rename must NOT
    /// cascade-delete.
    #[tokio::test]
    async fn atomic_rename_keeps_blocks_alive_and_retitles() {
        let temp = tempfile::tempdir().unwrap();
        let mut fx = TestFixture::new(temp.path());
        let child = Block::new_text(
            EntityUri::block_random(),
            fx.doc_id.clone(),
            "child body".to_string(),
        );
        seed_and_ingest(&mut fx, &child).await;
        let doc_id = fx.doc_id.clone();

        let old = fx.file_path();
        let moved = fx.root_dir.join("moved.org");
        tokio::fs::rename(&old, &moved).await.unwrap();

        // Atomic path — one call carrying both sides, no delete window.
        fx.controller.on_file_renamed(&old, &moved).await.unwrap();
        // A poll tick must be a no-op: the old path was re-homed, not left
        // dangling in the tracked set.
        fx.controller.poll_tracked_files().await.unwrap();

        // Child survives — the anti-cascade property, the core fix.
        assert!(
            BlockReader::get_block_authoritative(&*fx.store, &child.id)
                .await
                .unwrap()
                .is_some(),
            "child block must survive an atomic rename (no cascade window)"
        );

        // Doc-root retitled to the new file stem — the file-move spec (D2). The
        // retitle went through the same org->block write seam prod uses; the
        // Page-tag preservation is prod's `update_in_tree` (minimal params)
        // contract, exercised by `idonly_title_heal.rs` — not re-asserted here
        // where the doc-root lives in the mock DocumentManager, not the store.
        let doc_after = BlockReader::get_block_authoritative(&*fx.store, &doc_id)
            .await
            .unwrap()
            .expect("atomic rename must materialize the retitled doc-root (id stable, no re-mint)");
        assert_eq!(
            doc_after.content, "moved",
            "page title must follow the new file name (file-move spec D2)"
        );
    }

    /// REFUTATION RED (verifier 2026-07-27): the atomic port's fallback. When
    /// the watcher's pairing degrades to a bare `Remove` + `Create` (a
    /// byte-syncer / lock-file interposed between the two rename halves, or the
    /// pair timed out), the stray `Remove` reaches `on_file_deleted` for a path
    /// whose `#+ID` NOW LIVES at the moved file. The title-based D3 guard
    /// cannot fire (the title has not followed the rename), so today the
    /// live doc is cascade-deleted. The id-based reunification safety net
    /// must re-home instead: NO cascade (delete_count == 0), child + doc
    /// survive, retitled.
    #[tokio::test]
    async fn rename_fallback_remove_does_not_cascade_a_live_doc() {
        let temp = tempfile::tempdir().unwrap();
        let mut fx = TestFixture::new(temp.path());
        let child = Block::new_text(
            EntityUri::block_random(),
            fx.doc_id.clone(),
            "child body".to_string(),
        );
        seed_and_ingest(&mut fx, &child).await;
        let doc_id = fx.doc_id.clone();

        let old = fx.file_path();
        let moved = fx.root_dir.join("moved.org");
        tokio::fs::rename(&old, &moved).await.unwrap();

        // Fallback ordering: the moved file's `Create` is processed first (so
        // its `#+ID` is now tracked at `moved`), THEN the stray `Remove` of the
        // old path arrives — the exact sequence a flush-then-create fallback
        // hands the controller.
        let _ = fx.controller.on_file_changed(&moved).await.unwrap();
        let _ = fx.controller.on_file_changed(&old).await.unwrap();

        assert_eq!(
            fx.store.delete_count(),
            0,
            "a stray Remove of a renamed-away file must NOT cascade-delete a doc whose #+ID now              lives at another tracked path — the id-based reunification safety net must re-home"
        );
        assert!(
            BlockReader::get_block_authoritative(&*fx.store, &child.id)
                .await
                .unwrap()
                .is_some(),
            "child block must survive the rename fallback"
        );
        let doc_after = BlockReader::get_block_authoritative(&*fx.store, &doc_id)
            .await
            .unwrap()
            .expect("doc-root must stay alive through the rename fallback");
        assert_eq!(
            doc_after.content, "moved",
            "reunification re-homes AND retitles to the new file stem"
        );
    }

    /// ENVIRONMENT-PARITY RUNG (BugFunnel 2026-07-27). The composed keystone
    /// enters BELOW `NotifyWatcher` (on `InMemoryFileSystem`), so
    /// `RenamePairing` and the bridge's kind->`FileEvent` routing are
    /// structurally UNTRAVERSED — the prod-only layer where the adversarial
    /// verifier found the cascade-delete-on-interposition defect. This rung
    /// closes that parity gap: it drives SYNTHETIC notify-shaped signals
    /// through the REAL `RenamePairing::classify` -> the REAL bridge
    /// routing (`classify_change_to_event`, the same fn the production
    /// `OrgFileWatcher` uses) -> `FileEvent` -> the controller. Sequence:
    /// From -> interposing byte-syncer write -> To. With the relevance-gate
    /// + timeout-only flush the interposer does not disturb the pending, so
    /// the pair collapses to a SINGLE atomic `Rename` — no `Remove`, no
    /// cascade. (Full composed-keystone integration of a notify-shaped
    /// source remains open parity work.)
    #[tokio::test]
    async fn notify_shaped_interposed_rename_traverses_pairing_and_routing_no_cascade() {
        use std::path::Path;
        use std::time::Instant;

        use holon_filesystem::FileChange;
        use holon_filesystem::RawFsSignal;
        use holon_filesystem::RenamePairing;
        use holon_orgmode::FileEvent;
        use holon_orgmode::classify_change_to_event;

        let temp = tempfile::tempdir().unwrap();
        let mut fx = TestFixture::new(temp.path());
        let child = Block::new_text(
            EntityUri::block_random(),
            fx.doc_id.clone(),
            "child body".to_string(),
        );
        seed_and_ingest(&mut fx, &child).await;
        let doc_id = fx.doc_id.clone();

        let old = fx.file_path();
        let moved = fx.root_dir.join("moved.org");
        tokio::fs::rename(&old, &moved).await.unwrap();

        // (1) REAL pairing state machine over synthetic notify-shaped signals.
        let mut pairing = RenamePairing::new();
        let now = Instant::now();
        let rel = |p: &Path| p.extension().is_some_and(|e| e == "org");
        let mut emissions = Vec::new();
        emissions.extend(pairing.classify(&RawFsSignal::RenameFrom(old.clone()), now, &rel));
        emissions.extend(pairing.classify(
            &RawFsSignal::Create(fx.root_dir.join(".syncthing.tmp")),
            now,
            &rel,
        ));
        emissions.extend(pairing.classify(&RawFsSignal::RenameTo(moved.clone()), now, &rel));

        // (2) REAL bridge routing (classify_change_to_event) -> FileEvent, then
        // (3) the sync-loop dispatch onto the controller.
        for (seq, (path, kind)) in emissions.into_iter().enumerate() {
            let change = FileChange {
                path,
                kind,
                seq: seq as u64,
            };
            match classify_change_to_event(change, &rel) {
                Some(FileEvent::Renamed { from, to }) => {
                    fx.controller.on_file_renamed(&from, &to).await.unwrap()
                }
                Some(FileEvent::Changed(p)) => {
                    let _ = fx.controller.on_file_changed(&p).await.unwrap();
                }
                None => {}
            }
        }

        assert_eq!(
            fx.store.delete_count(),
            0,
            "an interposed rename must pair into a single atomic Rename through the REAL pairing \
             + routing — no cascade reaches the controller"
        );
        assert!(
            BlockReader::get_block_authoritative(&*fx.store, &child.id)
                .await
                .unwrap()
                .is_some(),
            "child survives the interposed rename"
        );
        let doc_after = BlockReader::get_block_authoritative(&*fx.store, &doc_id)
            .await
            .unwrap()
            .expect("doc-root alive");
        assert_eq!(doc_after.content, "moved", "retitled to the new file stem");
    }
}

// ============================================================================
// Residual write-back hole: an INTERMEDIATE-ancestor convert re-homes a DEEP
// descendant whose own parent_id/tags never change, so the block-driven
// write-back cheap path (file_sync_controller.rs render_with_cache:3855 gate +
// :3872 authority re-check) cannot see that the descendant left this document.
//
// Documented at ~/.claude/plans/stale-delta-redesign-options-2026-08-04.md
// §2.3. The gate and the authority re-check both compare the block's OWN
// parent_id / tags against the doc's cached copy — neither verifies the block
// still BELONGS to `doc_id`. When an intermediate ancestor (not X's direct
// parent) gains the `Page` tag via `convert_block_to_page`, X re-homes to the
// new page's document while X.parent_id and X.tags stay identical. A queued
// delta for X, routed to the OLD document before the convert (T1), drains at T2
// on the cheap path and re-renders X into the OLD file — an edit meant for the
// new page lands in the wrong file. reseeded=false, so the removal veto is
// skipped and last_projection is stamped over the divergence.
//
// Topology: P_a (page, file `test.org`) owns  A > M > N > X  (M is an
// INTERMEDIATE, non-leaf ancestor of X; N sits between them). `convert_block_to
// _page` on M mints page P_m under P_a, re-homes M's direct child N under P_m,
// and X follows as N's child WITHOUT its own parent_id changing.
mod intermediate_ancestor_writeback_hole {
    use super::*;

    fn text_block(id: &str, parent: &EntityUri, content: &str, level: i64, seq: i64) -> Block {
        let uri = EntityUri::block(id);
        let mut b = Block::new_text(uri.clone(), parent.clone(), content);
        b.set_level(level);
        b.set_sequence(seq);
        b.set_property("ID", Value::String(id.to_string()));
        b
    }

    /// Build `P_a { A > M > N > X }`, warm the controller's per-doc cache so X
    /// is cached under `P_a`, then apply the `convert_block_to_page(M)`
    /// EFFECT to the authority: N and X move into P_m's bucket (N.parent =
    /// P_m, X.parent = N UNCHANGED), P_m becomes a page in both the block
    /// authority and the doc manager, and P_m's file is materialized on
    /// disk. Returns the ids and the EDITED X block whose (stale,
    /// routed-to-P_a) delta the caller then drains.
    async fn build_and_convert(fixture: &mut TestFixture) -> (EntityUri, EntityUri, Block) {
        let p_a = fixture.doc_id.clone(); // fixture pre-seeds "test" page at doc_id
        let a = text_block("la-a", &p_a, "la-a-outer", 1, 0);
        let m = text_block("la-m", &a.id, "la-m-middle", 2, 0);
        let n = text_block("la-n", &m.id, "la-n-inner", 3, 0);
        let x = text_block("la-x", &n.id, "la-x-leaf", 4, 0);

        fixture.seed_blocks(&[a.clone(), m.clone(), n.clone(), x.clone()]);
        fixture
            .controller
            .initialize()
            .await
            .expect("initialize must succeed");

        // WARM: a first block delta for X reseeds P_a's cache to {A,M,N,X} and
        // writes `test.org` = A>M>N>X (X legitimately belongs to P_a here).
        write_back(fixture, &p_a, &x)
            .await
            .expect("warm write must succeed");

        // --- convert_block_to_page(M) EFFECT on the AUTHORITATIVE store ---
        // P_a bucket keeps A and M (M becomes a link to P_m, modeled as a plain
        // block that stays put — the point is N and X LEAVE). P_m bucket gains
        // a Page block, N (re-parented to P_m), and X (parent UNCHANGED = N).
        let p_m = EntityUri::block("la-pm");
        let mut pm_page = Block::new_text(p_m.clone(), p_a.clone(), "Pm");
        pm_page.set_page(true);
        pm_page.set_property("ID", Value::String("la-pm".to_string()));

        let n_moved = text_block("la-n", &p_m, "la-n-inner", 1, 0); // parent M -> P_m
        // X's OWN parent_id (N) and tags are IDENTICAL to the cached copy; only
        // the content carries the queued edit. This is the crux of the hole.
        let x_edited = text_block("la-x", &n.id, "la-x-EDITED-after-rehome", 2, 0);

        fixture
            .store
            .seed_blocks(p_a.as_str(), vec![a.clone(), m.clone()]);
        fixture.store.seed_blocks(
            p_m.as_str(),
            vec![pm_page.clone(), n_moved.clone(), x_edited.clone()],
        );
        fixture.doc_manager.add_document(pm_page);

        // Materialize P_m's identity file on disk (prod's convert does this).
        let pm_path = fixture.root_dir.join("test").join("Pm.org");
        tokio::fs::create_dir_all(pm_path.parent().unwrap())
            .await
            .unwrap();
        let pm_body = OrgRenderer::render_entitys(&[n_moved, x_edited.clone()], &pm_path, &p_m)
            .expect("org render")
            .text;
        tokio::fs::write(&pm_path, format!("#+ID: la-pm\n{pm_body}"))
            .await
            .unwrap();

        (p_a, p_m, x_edited)
    }

    /// RED: after the convert, draining X's stale (routed-to-P_a) edit delta
    /// takes the cheap path and re-renders X's EDITED content into
    /// `test.org` — the OLD document's file — even though X now belongs to
    /// P_m. The file that P_a owns must not carry X's subtree after the
    /// re-home; it does → the hole is real.
    #[tokio::test]
    async fn convert_leaks_deep_descendant_edit_into_old_doc() {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut fixture = TestFixture::new(temp_dir.path());
        let (p_a, p_m, x_edited) = build_and_convert(&mut fixture).await;

        // Drain X's queued delta, routed to the OLD doc P_a (stale T1 routing).
        write_back(&mut fixture, &p_a, &x_edited)
            .await
            .expect("stale delta drain returned an unexpected error");

        // …then the retractions the same re-home fans at P_a. These are what
        // legitimately rewrite the old file; the stale edit above is gate-
        // skipped because the holder it would render disagrees with the
        // authority about who still belongs to P_a.
        let _ = p_m;
        retract(&mut fixture, &p_a, &EntityUri::block("la-n"))
            .await
            .expect("retraction of N at the old doc");
        retract(&mut fixture, &p_a, &EntityUri::block("la-x"))
            .await
            .expect("retraction of X at the old doc");

        let test_org = tokio::fs::read_to_string(fixture.file_path())
            .await
            .unwrap();

        assert!(
            !test_org.contains("la-x"),
            "WRITE-BACK HOLE: P_a's file `test.org` still renders re-homed descendant \
             `la-x` (it belongs to P_m now). An edit routed to the OLD document leaked \
             into the OLD file via the cheap path (reseed skipped). On-disk `test.org`:\n{test_org}"
        );
    }

    /// The §2.3 property itself: X lives in EXACTLY ONE file, and the old
    /// document's file never carries it at ANY observed point.
    ///
    /// This used to assert the bug first — drain the stale delta, require the
    /// leak to be present, then watch a later reseed heal it. The holder
    /// removes the leak entirely, so "observe it, then heal it" no longer
    /// describes anything the system does. What survives is the property that
    /// mattered all along, now checked after EVERY step rather than only at
    /// the end: a transient leak is still data in the wrong file, so a window
    /// in which `test.org` carries X would fail here even if the final state
    /// were correct.
    #[tokio::test]
    async fn rehomed_descendant_lives_in_exactly_one_file_throughout() {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut fixture = TestFixture::new(temp_dir.path());
        let (p_a, p_m, x_edited) = build_and_convert(&mut fixture).await;
        let pm_path = fixture.root_dir.join("test").join("Pm.org");

        let warm = tokio::fs::read_to_string(fixture.file_path())
            .await
            .unwrap();

        // 1. The stale X edit — routed to the OLD document — drains. The gate
        //    skips it (holder ≠ authority), so no write happens at all, which
        //    is a STRONGER outcome than the old "render without X": the wrong
        //    file is never even opened.
        write_back(&mut fixture, &p_a, &x_edited)
            .await
            .expect("stale delta drain must succeed");
        assert_eq!(
            tokio::fs::read_to_string(fixture.file_path())
                .await
                .unwrap(),
            warm,
            "a stale edit routed to the OLD document must not write it AT ALL — the holder it \
             would render disagrees with the authority, and rendering that disagreement is the \
             defect. Byte-equality with the pre-drain file is the check: 'the render happened to \
             omit X' would also satisfy a weaker contains-assertion."
        );

        // 2. The retractions the re-home fans at the OLD document. After the
        //    last one the holder agrees with the authority and the file is
        //    written exactly once.
        retract(&mut fixture, &p_a, &EntityUri::block("la-n"))
            .await
            .expect("retraction of N at the old doc");
        retract(&mut fixture, &p_a, &EntityUri::block("la-x"))
            .await
            .expect("retraction of X at the old doc (grounded as a move, not vetoed)");
        let _ = p_m;

        // 3. At quiescence: exactly one file owns X, and it is P_m's.
        let test_org = tokio::fs::read_to_string(fixture.file_path())
            .await
            .unwrap();
        let pm_file = tokio::fs::read_to_string(&pm_path).await.unwrap();
        assert!(
            !test_org.contains("la-x"),
            "at quiescence the old document's file must not own X. test.org:\n{test_org}"
        );
        assert!(
            pm_file.contains("la-x"),
            "at quiescence X must live in P_m's file. Pm.org:\n{pm_file}"
        );
        // The blocks that DID stay behind must still be there — "X is gone"
        // must not be satisfied by an empty file.
        assert!(
            test_org.contains("la-a") && test_org.contains("la-m"),
            "the old document must keep the blocks that never left it. test.org:\n{test_org}"
        );
    }

    // ── The seam the holder and the renderer share ──────────────────────
    //
    // `DocOrder::document_order` EXCLUDES a member the document root cannot
    // reach, and `OrgRenderer::render_walk` PANICS on a slice containing one.
    // Each side was pinned by its own test and nothing crossed between them,
    // which is how the two contracts came to contradict each other. These two
    // tests are that crossing: real holder → real renderer → real removal
    // guard → real disk, in both arms the exclusion can land in.

    /// Arm 1 — the orphan genuinely re-homed. The render omits it and the
    /// unconditional veto grounds its absence against the AUTHORITY as a move,
    /// so the old file is written correctly and immediately.
    #[tokio::test]
    async fn an_excluded_orphan_that_moved_is_grounded_and_the_write_lands() {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut fixture = TestFixture::new(temp_dir.path());
        let (p_a, _p_m, x_edited) = build_and_convert(&mut fixture).await;

        let before = tokio::fs::read_to_string(fixture.file_path())
            .await
            .unwrap();
        assert!(
            before.contains("la-n") && before.contains("la-x"),
            "precondition: the warm write put N and X on disk. test.org:\n{before}"
        );

        let _ = x_edited;
        // The re-home's retractions at the OLD document. After them the holder
        // equals the authority, so the gate passes and the guard — not the
        // gate — is what judges the two absences.
        retract(&mut fixture, &p_a, &EntityUri::block("la-n"))
            .await
            .expect("retraction of N at the old doc");
        let wrote = retract(&mut fixture, &p_a, &EntityUri::block("la-x"))
            .await
            .expect("a grounded move must not veto the write");
        assert!(wrote, "the write must actually land, not report 'no file'");

        let after = tokio::fs::read_to_string(fixture.file_path())
            .await
            .unwrap();
        assert!(
            !after.contains("la-n") && !after.contains("la-x"),
            "both departed blocks must be gone from the old file — their absence grounds as a \
             move against the authority. test.org:\n{after}"
        );
        assert!(
            after.contains("la-a") && after.contains("la-m"),
            "the blocks that stayed must survive the write. test.org:\n{after}"
        );
    }

    /// Arm 2 — the teeth. The holder AGREES with the authority (so the
    /// fold-completeness gate passes and hands the decision to the guard), yet
    /// a block still on disk is in NEITHER: nothing can prove where it went, so
    /// the write is REFUSED and disk keeps its last good content.
    ///
    /// This is the division of labour the gate introduced, and it is why the
    /// two must be tested apart: a holder that merely LAGS its authority is a
    /// transient the gate absorbs, while an authority that has lost a block
    /// disk still holds is loss — and only the guard may judge that. Without
    /// this arm, "the render omitted a block" would be indistinguishable from
    /// silent deletion.
    #[tokio::test]
    async fn an_excluded_orphan_the_authority_still_owns_blocks_the_write() {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut fixture = TestFixture::new(temp_dir.path());
        let (p_a, _p_m, x_edited) = build_and_convert(&mut fixture).await;
        let _ = x_edited;

        // The ONLY difference from arm 1: X is nowhere in the authority. In arm
        // 1 the authority placed X under P_m, and THAT verdict is what grounded
        // its absence as a move. Here nothing can prove where it went — while
        // it is still on disk.
        let p_m = EntityUri::block("la-pm");
        let mut pm_page = Block::new_text(p_m.clone(), p_a.clone(), "Pm");
        pm_page.set_page(true);
        pm_page.set_property("ID", Value::String("la-pm".to_string()));
        let n_moved = text_block("la-n", &p_m, "la-n-inner", 1, 0);
        fixture
            .store
            .seed_blocks(p_m.as_str(), vec![pm_page, n_moved]);

        let last_good = tokio::fs::read_to_string(fixture.file_path())
            .await
            .unwrap();

        // Holder := the authority's own view of P_a ({A, M}) — so the gate
        // PASSES and cannot be what refuses this write. Then N's retraction
        // drains, which is sanctioned. X's never does: X is simply gone from
        // the authority while disk still carries it.
        fixture
            .controller
            .seed_holder_from_authority(&p_a)
            .await
            .expect("seed the holder from the authority");
        let result = retract(&mut fixture, &p_a, &EntityUri::block("la-n")).await;
        assert!(
            result.is_err(),
            "an ungrounded drop must REFUSE the write (ADR 0025), not silently delete. \
             Got: {result:?}"
        );
        let err = format!("{:#}", result.unwrap_err());
        assert!(
            err.contains("UNGROUNDED WRITE-BACK REMOVAL"),
            "the refusal must name the removal guard, so the reader is not sent hunting a \
             render bug. Error was: {err}"
        );

        let after = tokio::fs::read_to_string(fixture.file_path())
            .await
            .unwrap();
        assert_eq!(
            after, last_good,
            "a refused write must leave disk byte-identical to its last good content"
        );
        assert!(
            after.contains("la-x"),
            "the block the guard protected must still be on disk. test.org:\n{after}"
        );
    }

    /// The exclusion must be AUDIBLE. A holder silently dropping members is
    /// the failure mode the whole guard exists to make impossible, so the WARN
    /// naming the orphans is part of the contract, not decoration.
    ///
    /// Reaching the exclusion now takes a deliberately awkward fixture, and
    /// that is worth stating: the fold-completeness gate only renders when the
    /// holder equals the authority's membership, and a real store derives that
    /// membership by walking DOWN the parent chain — so every member it reports
    /// is root-reachable and no orphan can survive into a render. The exclusion
    /// is therefore a backstop against a store that disagrees, which is exactly
    /// what this in-memory double (bucket-based membership, no parent walk) is.
    /// If it ever stops being reachable here too, the honest move is to delete
    /// it and let the renderer's dangling-parent panic stand alone — not to
    /// keep an untested branch.
    #[tokio::test]
    async fn excluding_an_orphan_warns_and_names_it() {
        let cap = WarnCapture::global();

        let temp_dir = tempfile::tempdir().unwrap();
        let mut fixture = TestFixture::new(temp_dir.path());
        let (p_a, _p_m, _x_edited) = build_and_convert(&mut fixture).await;

        // P_a's bucket claims X while N — X's parent — has left for P_m. The
        // holder seeds to exactly that set, so the gate passes and the renderer
        // is handed a slice it cannot nest.
        let a = text_block("la-a", &p_a, "la-a-outer", 1, 0);
        let m = text_block("la-m", &a.id, "la-m-middle", 2, 0);
        let orphan_x = text_block("la-x", &EntityUri::block("la-n"), "la-x-leaf", 4, 0);
        fixture
            .store
            .seed_blocks(p_a.as_str(), vec![a, m, orphan_x]);
        fixture
            .controller
            .seed_holder_from_authority(&p_a)
            .await
            .expect("seed the holder from the authority");
        cap.clear();

        let m_touched = text_block("la-m", &EntityUri::block("la-a"), "la-m-EDITED", 2, 0);
        write_back(&mut fixture, &p_a, &m_touched)
            .await
            .expect("edit drain");

        // Scoped to THIS document's id. The capture is process-global, and the
        // sibling tests in this module run the same topology under their own
        // freshly-minted document roots — an unscoped match would let their
        // WARN satisfy this assertion.
        let warns: Vec<String> = cap
            .warns()
            .into_iter()
            .filter(|w| w.contains(p_a.as_str()))
            .collect();
        assert!(
            warns
                .iter()
                .any(|w| w.contains("unreachable from the document root")),
            "excluding a holder member must WARN — a silent exclusion is indistinguishable \
             from the data loss the removal guard exists to catch. Captured: {warns:?}"
        );
        assert!(
            warns
                .iter()
                .any(|w| w.contains("unreachable from the document root") && w.contains("la-x")),
            "the WARN must NAME the excluded member, or it cannot be acted on. \
             Captured: {warns:?}"
        );
    }

    // ── The fold-completeness gate ──────────────────────────────────────
    //
    // The holder folds a lagging feed one member at a time, so a render
    // triggered by the first diff of a burst sees a PARTIAL document. Rendering
    // it projected an empty file over a populated one, the guard vetoed, and
    // the veto quarantined the file permanently — one transient fold killed a
    // document's write-back for the session. The gate renders only when the
    // holder's membership equals the authority's.

    /// A partially-folded holder must not be rendered. This is the measured
    /// defect in miniature: only the page root has folded, so the render would
    /// be empty.
    #[tokio::test]
    async fn a_partial_fold_is_skipped_not_rendered() {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut fixture = TestFixture::new(temp_dir.path());
        let (p_a, _p_m, _x) = build_and_convert(&mut fixture).await;
        let before = tokio::fs::read_to_string(fixture.file_path())
            .await
            .unwrap();

        // Reset, then fold ONE of P_a's two members — the state every burst
        // passes through.
        fixture.controller.reset_holder();
        let a = text_block("la-a", &p_a, "la-a-outer", 1, 0);
        fixture
            .controller
            .on_block_changed(
                &p_a,
                &holon_filesystem::BlockDelta::Upsert {
                    block: a,
                    prev: None,
                },
            )
            .await
            .expect("a partial fold must not error — it must simply not write");

        assert_eq!(
            tokio::fs::read_to_string(fixture.file_path())
                .await
                .unwrap(),
            before,
            "a holder holding 1 of 2 members must leave disk untouched. Byte-equality, not a \
             contains-check: the failure this pins wrote a SHORTER file, which any \
             'still has la-a' assertion would have passed."
        );
    }

    /// The other direction of the equality. The holder still holds a block the
    /// authority has dropped; rendering it would put the deleted block BACK on
    /// disk (the resurrection flicker).
    #[tokio::test]
    async fn a_stale_superset_holder_is_skipped_so_a_deleted_block_is_not_resurrected() {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut fixture = TestFixture::new(temp_dir.path());
        let (p_a, _p_m, _x) = build_and_convert(&mut fixture).await;

        // Authority: P_a keeps only A. Holder: still A and M.
        let a = text_block("la-a", &p_a, "la-a-outer", 1, 0);
        fixture.store.seed_blocks(p_a.as_str(), vec![a.clone()]);
        fixture
            .controller
            .seed_holder_from_authority(&p_a)
            .await
            .expect("seed");
        let m_stale = text_block("la-m", &a.id, "la-m-middle", 2, 0);
        fixture.controller.apply_block_delta(
            &p_a,
            &holon_filesystem::BlockDelta::Upsert {
                block: m_stale,
                prev: None,
            },
        );

        fixture
            .controller
            .on_block_changed(
                &p_a,
                &holon_filesystem::BlockDelta::Upsert {
                    block: a,
                    prev: None,
                },
            )
            .await
            .expect("a stale superset must not error");

        let on_disk = tokio::fs::read_to_string(fixture.file_path())
            .await
            .unwrap();
        assert!(
            !on_disk.contains("la-m-middle") || on_disk.contains("la-n"),
            "a holder holding a block the authority dropped must not be rendered — doing so \
             writes the deleted block back to disk. test.org:\n{on_disk}"
        );
    }

    /// ∅ == ∅ is equality. A page that genuinely has no children must still
    /// render its header-only file — the gate must not read "nothing to
    /// render" as "not ready yet".
    #[tokio::test]
    async fn a_childless_document_is_complete_and_renders() {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut fixture = TestFixture::new(temp_dir.path());
        let p_a = fixture.doc_id.clone();
        let only = text_block("la-only", &p_a, "la-only-child", 1, 0);
        fixture.seed_blocks(std::slice::from_ref(&only));
        fixture.controller.initialize().await.expect("initialize");
        write_back(&mut fixture, &p_a, &only)
            .await
            .expect("warm write");

        // The child leaves: the authority reports an empty document.
        fixture.store.seed_blocks(p_a.as_str(), vec![]);
        fixture
            .controller
            .seed_holder_from_authority(&p_a)
            .await
            .expect("seed");
        let wrote = retract(&mut fixture, &p_a, &only.id)
            .await
            .expect("an emptied document is complete, not incomplete");

        assert!(wrote, "a childless document must still be written");
        let on_disk = tokio::fs::read_to_string(fixture.file_path())
            .await
            .unwrap();
        assert!(
            !on_disk.contains("la-only"),
            "the departed child must be gone — its retraction sanctioned the removal. \
             test.org:\n{on_disk}"
        );
    }

    /// A veto-caused quarantine must LIFT once a later render passes the guard
    /// fully grounded. Before the reorder this was unreachable:
    /// `is_quarantined` returned before the guard ran, so a file
    /// quarantined by one transient render never got to prove itself again.
    #[tokio::test]
    async fn a_veto_caused_quarantine_clears_on_the_next_grounded_render() {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut fixture = TestFixture::new(temp_dir.path());
        let (p_a, _p_m, _x) = build_and_convert(&mut fixture).await;

        // 1. Provoke the veto: X is gone from the authority but still on disk.
        let p_m = EntityUri::block("la-pm");
        let mut pm_page = Block::new_text(p_m.clone(), p_a.clone(), "Pm");
        pm_page.set_page(true);
        pm_page.set_property("ID", Value::String("la-pm".to_string()));
        fixture.store.seed_blocks(
            p_m.as_str(),
            vec![pm_page, text_block("la-n", &p_m, "n", 1, 0)],
        );
        fixture
            .controller
            .seed_holder_from_authority(&p_a)
            .await
            .expect("seed");
        retract(&mut fixture, &p_a, &EntityUri::block("la-n"))
            .await
            .expect_err("the ungrounded drop of X must veto and quarantine");

        // 2. X comes back to the authority under P_a — the drop that vetoed is
        //    no longer a drop at all, so the very next render is grounded.
        let a = text_block("la-a", &p_a, "la-a-outer", 1, 0);
        let m = text_block("la-m", &a.id, "la-m-middle", 2, 0);
        let n = text_block("la-n", &m.id, "la-n-inner", 3, 0);
        let x = text_block("la-x", &n.id, "la-x-leaf", 4, 0);
        fixture
            .store
            .seed_blocks(p_a.as_str(), vec![a, m, n, x.clone()]);
        fixture
            .controller
            .seed_holder_from_authority(&p_a)
            .await
            .expect("seed");

        let wrote = write_back(&mut fixture, &p_a, &x)
            .await
            .expect("a fully-grounded render must lift the quarantine, not be skipped by it");
        assert!(wrote, "the write must land once the quarantine is lifted");
        let on_disk = tokio::fs::read_to_string(fixture.file_path())
            .await
            .unwrap();
        assert!(
            on_disk.contains("la-x"),
            "the lifted quarantine must let the render actually reach disk. test.org:\n{on_disk}"
        );
    }

    /// A holder that has permanently stopped converging must ESCALATE, not idle
    /// silently. `LiveData::apply_changes` drops unparseable CDC rows to keep
    /// the feed alive, so a member can be missing forever — and a gate that
    /// skipped forever without saying so would be exactly the silent
    /// degradation the fail-loud rule forbids.
    #[tokio::test]
    async fn a_permanently_incomplete_holder_escalates_to_degraded() {
        #[derive(Default)]
        struct Recorder(std::sync::Mutex<Vec<String>>);
        impl holon_filesystem::WritebackDisclosure for Recorder {
            fn writeback_degraded(&self, _: &str) {}
            fn writeback_stalled(&self, path: &std::path::Path, detail: &str) {
                self.0
                    .lock()
                    .unwrap()
                    .push(format!("{}|{detail}", path.display()));
            }
            fn writeback_resumed(&self, _: &std::path::Path) {}
            fn ingest_refused(&self, _: &std::path::Path, _: &str, _: &str) {}
            fn ingest_recovered(&self, _: &std::path::Path) {}
            fn vault_file_emptied(&self, _: &std::path::Path, _: &str) {}
            fn writeback_lossy(&self, _: &std::path::Path, _: &str) {}
            fn writeback_faithful(&self, _: &std::path::Path) {}
            fn block_in_two_files(
                &self,
                _: &holon_api::EntityUri,
                _: &holon_api::EntityUri,
                _: Option<&std::path::Path>,
                _: &[&std::path::Path],
                _: bool,
            ) {
            }
            fn block_in_one_file_again(&self, _: &holon_api::EntityUri) {}
            fn deleted_block_kept_in_file(&self, _: &holon_api::EntityUri, _: &std::path::Path) {}
            fn deletion_undone(
                &self,
                _: &holon_api::EntityUri,
                _: &std::path::Path,
                _: &[&std::path::Path],
            ) {
            }
            fn undone_deletion_resolved(&self, _: &holon_api::EntityUri) {}
            fn deletion_ended_by_edit(&self, _: &holon_api::EntityUri, _: &std::path::Path) {}
            fn deleted_block_changed_in_holon(
                &self,
                _: &holon_api::EntityUri,
                _: &std::path::Path,
            ) {
            }
            fn companion_page_id_overruled(
                &self,
                _: &str,
                _: &holon_api::EntityUri,
                _: &holon_api::EntityUri,
            ) {
            }
            fn file_edit_overruled(
                &self,
                _: &holon_api::EntityUri,
                _: &std::path::Path,
                _: &str,
                _: holon_conditions::HolonChange,
                _: &std::path::Path,
            ) {
            }
            fn holon_edit_overruled(
                &self,
                _: &holon_api::EntityUri,
                _: &std::path::Path,
                _: &str,
                _: &[String],
                _: &std::path::Path,
            ) {
            }
            fn vault_sync_not_started(&self, _: &std::path::Path, _: &str) {}
            fn vault_state_unreadable(&self, _: &std::path::Path, _: &std::path::Path, _: &str) {}
            fn vault_start_incomplete(&self, _: &std::path::Path, _: &str, _: &str) {}
            fn vault_backlog_ingesting(&self, _: &std::path::Path, _: usize, _: usize) {}
            fn vault_backlog_ingested(&self, _: &std::path::Path) {}
            fn written_files_unrecorded(
                &self,
                _: &std::path::Path,
                _: &[&std::path::Path],
                _: &str,
            ) {
            }
            fn written_files_recorded(&self, _: &std::path::Path) {}
            fn deleted_block_gone_from_file(&self, _: &holon_api::EntityUri) {}
        }

        let temp_dir = tempfile::tempdir().unwrap();
        let mut fixture = TestFixture::new(temp_dir.path());
        let p_a = fixture.doc_id.clone();
        let a = text_block("la-a", &p_a, "la-a-outer", 1, 0);
        let ghost = text_block("la-ghost", &p_a, "never-folded", 1, 1);
        fixture.seed_blocks(&[a.clone(), ghost]);

        let recorder = Arc::new(Recorder::default());
        fixture.controller = fixture
            .controller
            .with_writeback_disclosure(recorder.clone());
        fixture.controller.initialize().await.expect("initialize");

        // `la-ghost` is in the authority and NEVER folds — the dropped-CDC-row
        // shape. Every edit to A is genuinely blocked by its absence.
        for i in 0..(GATE_SKIPS_BEFORE_DEGRADED_FOR_TEST + 2) {
            let edit = text_block("la-a", &p_a, &format!("la-a-edit-{i}"), 1, 0);
            fixture
                .controller
                .on_block_changed(
                    &p_a,
                    &holon_filesystem::BlockDelta::Upsert {
                        block: edit,
                        prev: None,
                    },
                )
                .await
                .expect("a skipped render is not an error");
        }

        let raised = recorder.0.lock().unwrap().clone();
        assert_eq!(
            raised.len(),
            1,
            "a stalled fold must disclose EXACTLY once — a banner re-raised per event is the \
             storm the once-per-episode latch exists to prevent. Raised: {raised:?}"
        );
        assert!(
            raised[0].starts_with(&format!("{}|", fixture.file_path().display())),
            "the stall is the document's own file's condition. Raised: {raised:?}"
        );
        assert!(
            raised[0].contains("la-ghost") && raised[0].contains("STOP REACHING DISK"),
            "the disclosure must name the member that never folded and say plainly what the \
             user loses. Raised: {raised:?}"
        );
    }

    /// A stall is lifted by the file's next write, so the banner never names a
    /// file whose edits reach disk again.
    #[tokio::test]
    async fn a_stalled_file_is_cleared_by_its_next_write() {
        #[derive(Default)]
        struct Recorder(std::sync::Mutex<Vec<String>>);
        impl holon_filesystem::WritebackDisclosure for Recorder {
            fn writeback_degraded(&self, _: &str) {}
            fn writeback_stalled(&self, path: &std::path::Path, _: &str) {
                self.0
                    .lock()
                    .unwrap()
                    .push(format!("stalled|{}", path.display()));
            }
            fn writeback_resumed(&self, path: &std::path::Path) {
                self.0
                    .lock()
                    .unwrap()
                    .push(format!("resumed|{}", path.display()));
            }
            fn ingest_refused(&self, _: &std::path::Path, _: &str, _: &str) {}
            fn ingest_recovered(&self, _: &std::path::Path) {}
            fn vault_file_emptied(&self, _: &std::path::Path, _: &str) {}
            fn writeback_lossy(&self, _: &std::path::Path, _: &str) {}
            fn writeback_faithful(&self, _: &std::path::Path) {}
            fn block_in_two_files(
                &self,
                _: &holon_api::EntityUri,
                _: &holon_api::EntityUri,
                _: Option<&std::path::Path>,
                _: &[&std::path::Path],
                _: bool,
            ) {
            }
            fn block_in_one_file_again(&self, _: &holon_api::EntityUri) {}
            fn deleted_block_kept_in_file(&self, _: &holon_api::EntityUri, _: &std::path::Path) {}
            fn deletion_undone(
                &self,
                _: &holon_api::EntityUri,
                _: &std::path::Path,
                _: &[&std::path::Path],
            ) {
            }
            fn undone_deletion_resolved(&self, _: &holon_api::EntityUri) {}
            fn deletion_ended_by_edit(&self, _: &holon_api::EntityUri, _: &std::path::Path) {}
            fn deleted_block_changed_in_holon(
                &self,
                _: &holon_api::EntityUri,
                _: &std::path::Path,
            ) {
            }
            fn companion_page_id_overruled(
                &self,
                _: &str,
                _: &holon_api::EntityUri,
                _: &holon_api::EntityUri,
            ) {
            }
            fn file_edit_overruled(
                &self,
                _: &holon_api::EntityUri,
                _: &std::path::Path,
                _: &str,
                _: holon_conditions::HolonChange,
                _: &std::path::Path,
            ) {
            }
            fn holon_edit_overruled(
                &self,
                _: &holon_api::EntityUri,
                _: &std::path::Path,
                _: &str,
                _: &[String],
                _: &std::path::Path,
            ) {
            }
            fn vault_sync_not_started(&self, _: &std::path::Path, _: &str) {}
            fn vault_state_unreadable(&self, _: &std::path::Path, _: &std::path::Path, _: &str) {}
            fn vault_start_incomplete(&self, _: &std::path::Path, _: &str, _: &str) {}
            fn vault_backlog_ingesting(&self, _: &std::path::Path, _: usize, _: usize) {}
            fn vault_backlog_ingested(&self, _: &std::path::Path) {}
            fn written_files_unrecorded(
                &self,
                _: &std::path::Path,
                _: &[&std::path::Path],
                _: &str,
            ) {
            }
            fn written_files_recorded(&self, _: &std::path::Path) {}
            fn deleted_block_gone_from_file(&self, _: &holon_api::EntityUri) {}
        }

        let temp_dir = tempfile::tempdir().unwrap();
        let mut fixture = TestFixture::new(temp_dir.path());
        let p_a = fixture.doc_id.clone();
        let a = text_block("rs-a", &p_a, "rs-a-outer", 1, 0);
        let ghost = text_block("rs-ghost", &p_a, "rs-ghost", 1, 1);
        fixture.seed_blocks(&[a, ghost.clone()]);

        let recorder = Arc::new(Recorder::default());
        fixture.controller = fixture
            .controller
            .with_writeback_disclosure(recorder.clone());
        fixture.controller.initialize().await.expect("initialize");
        recorder.0.lock().unwrap().clear();

        let edit = |i: u32| holon_filesystem::BlockDelta::Upsert {
            block: text_block("rs-a", &p_a, &format!("rs-a-edit-{i}"), 1, 0),
            prev: None,
        };
        for i in 0..(GATE_SKIPS_BEFORE_DEGRADED_FOR_TEST + 2) {
            fixture
                .controller
                .on_block_changed(&p_a, &edit(i))
                .await
                .expect("a skipped render is not an error");
        }
        let file = fixture.file_path().display().to_string();
        assert_eq!(
            recorder.0.lock().unwrap().clone(),
            vec![format!("stalled|{file}")],
            "the stall must be raised before it can be cleared"
        );

        fixture
            .controller
            .on_block_changed(
                &p_a,
                &holon_filesystem::BlockDelta::Upsert {
                    block: ghost,
                    prev: None,
                },
            )
            .await
            .expect("the fold converges");
        fixture
            .controller
            .on_block_changed(&p_a, &edit(1000))
            .await
            .expect("a converged fold renders");

        let events = recorder.0.lock().unwrap().clone();
        assert_eq!(
            events.last(),
            Some(&format!("resumed|{file}")),
            "the file's next write must lift its stall. Events: {events:?}"
        );
        let on_disk = tokio::fs::read_to_string(fixture.file_path())
            .await
            .unwrap();
        assert!(
            on_disk.contains("rs-a-edit-1000"),
            "the edit reached disk:\n{on_disk}"
        );
    }

    /// Mirror of the constant in `file_sync_controller.rs`. If the two drift,
    /// the escalation test above stops proving the threshold it names.
    const GATE_SKIPS_BEFORE_DEGRADED_FOR_TEST: u32 = 8;

    /// A SECOND permanent stall, on a DIFFERENT difference, must disclose
    /// again. The banner names the difference it was raised for, so a latch
    /// that outlives its own episode leaves the user reading about members
    /// that have long since folded while a fresh set of edits silently stops
    /// reaching disk — the same silent-unwritten-edits failure the first
    /// disclosure exists to prevent, one episode later.
    ///
    /// Convergence is what ends an episode; a difference that merely CHANGES
    /// never converged, so the gate cannot treat the first banner as still
    /// speaking for it.
    #[tokio::test]
    async fn a_second_stall_episode_with_a_new_difference_discloses_again() {
        #[derive(Default)]
        struct Recorder(std::sync::Mutex<Vec<String>>);
        impl holon_filesystem::WritebackDisclosure for Recorder {
            fn writeback_degraded(&self, _: &str) {}
            fn writeback_stalled(&self, path: &std::path::Path, detail: &str) {
                self.0
                    .lock()
                    .unwrap()
                    .push(format!("{}|{detail}", path.display()));
            }
            fn writeback_resumed(&self, _: &std::path::Path) {}
            fn ingest_refused(&self, _: &std::path::Path, _: &str, _: &str) {}
            fn ingest_recovered(&self, _: &std::path::Path) {}
            fn vault_file_emptied(&self, _: &std::path::Path, _: &str) {}
            fn writeback_lossy(&self, _: &std::path::Path, _: &str) {}
            fn writeback_faithful(&self, _: &std::path::Path) {}
            fn block_in_two_files(
                &self,
                _: &holon_api::EntityUri,
                _: &holon_api::EntityUri,
                _: Option<&std::path::Path>,
                _: &[&std::path::Path],
                _: bool,
            ) {
            }
            fn block_in_one_file_again(&self, _: &holon_api::EntityUri) {}
            fn deleted_block_kept_in_file(&self, _: &holon_api::EntityUri, _: &std::path::Path) {}
            fn deletion_undone(
                &self,
                _: &holon_api::EntityUri,
                _: &std::path::Path,
                _: &[&std::path::Path],
            ) {
            }
            fn undone_deletion_resolved(&self, _: &holon_api::EntityUri) {}
            fn deletion_ended_by_edit(&self, _: &holon_api::EntityUri, _: &std::path::Path) {}
            fn deleted_block_changed_in_holon(
                &self,
                _: &holon_api::EntityUri,
                _: &std::path::Path,
            ) {
            }
            fn companion_page_id_overruled(
                &self,
                _: &str,
                _: &holon_api::EntityUri,
                _: &holon_api::EntityUri,
            ) {
            }
            fn file_edit_overruled(
                &self,
                _: &holon_api::EntityUri,
                _: &std::path::Path,
                _: &str,
                _: holon_conditions::HolonChange,
                _: &std::path::Path,
            ) {
            }
            fn holon_edit_overruled(
                &self,
                _: &holon_api::EntityUri,
                _: &std::path::Path,
                _: &str,
                _: &[String],
                _: &std::path::Path,
            ) {
            }
            fn vault_sync_not_started(&self, _: &std::path::Path, _: &str) {}
            fn vault_state_unreadable(&self, _: &std::path::Path, _: &std::path::Path, _: &str) {}
            fn vault_start_incomplete(&self, _: &std::path::Path, _: &str, _: &str) {}
            fn vault_backlog_ingesting(&self, _: &std::path::Path, _: usize, _: usize) {}
            fn vault_backlog_ingested(&self, _: &std::path::Path) {}
            fn written_files_unrecorded(
                &self,
                _: &std::path::Path,
                _: &[&std::path::Path],
                _: &str,
            ) {
            }
            fn written_files_recorded(&self, _: &std::path::Path) {}
            fn deleted_block_gone_from_file(&self, _: &holon_api::EntityUri) {}
        }

        let temp_dir = tempfile::tempdir().unwrap();
        let mut fixture = TestFixture::new(temp_dir.path());
        let p_a = fixture.doc_id.clone();
        let a = text_block("ep-a", &p_a, "ep-a-outer", 1, 0);
        // TWO never-folded members, so folding one changes the difference
        // without converging — the only way to reach a second episode at all.
        let ghost_a = text_block("ep-ghost-a", &p_a, "ep-ghost-a", 1, 1);
        let ghost_b = text_block("ep-ghost-b", &p_a, "ep-ghost-b", 1, 2);
        fixture.seed_blocks(&[a, ghost_a.clone(), ghost_b]);

        let recorder = Arc::new(Recorder::default());
        fixture.controller = fixture
            .controller
            .with_writeback_disclosure(recorder.clone());
        fixture.controller.initialize().await.expect("initialize");

        let edit = |i: u32| holon_filesystem::BlockDelta::Upsert {
            block: text_block("ep-a", &p_a, &format!("ep-a-edit-{i}"), 1, 0),
            prev: None,
        };

        // Episode 1: difference is {ghost-a, ghost-b} throughout.
        for i in 0..(GATE_SKIPS_BEFORE_DEGRADED_FOR_TEST + 2) {
            fixture
                .controller
                .on_block_changed(&p_a, &edit(i))
                .await
                .expect("a skipped render is not an error");
        }
        let after_first = recorder.0.lock().unwrap().clone();
        assert_eq!(
            after_first.len(),
            1,
            "the first episode must disclose exactly once before the second one starts, or this \
             test is measuring the wrong thing. Raised: {after_first:?}"
        );

        // ghost-a folds. The holder is still short of ghost-b and never
        // converges, so this is a NEW episode, not a resolution.
        fixture
            .controller
            .on_block_changed(
                &p_a,
                &holon_filesystem::BlockDelta::Upsert {
                    block: ghost_a,
                    prev: None,
                },
            )
            .await
            .expect("a partial fold is not an error");

        // Episode 2: difference is {ghost-b}, and edits keep being refused.
        for i in 100..(100 + GATE_SKIPS_BEFORE_DEGRADED_FOR_TEST + 2) {
            fixture
                .controller
                .on_block_changed(&p_a, &edit(i))
                .await
                .expect("a skipped render is not an error");
        }

        let raised = recorder.0.lock().unwrap().clone();
        assert_eq!(
            raised.len(),
            2,
            "a second permanent stall must raise its own banner — a latch that outlives its \
             episode hides unlimited unwritten edits behind a message about members that already \
             folded. Raised: {raised:?}"
        );
        assert!(
            raised[1].contains("ep-ghost-b") && !raised[1].contains("ep-ghost-a"),
            "the second banner must name the difference that is blocking NOW, not the one the \
             first banner was raised for. Raised: {raised:?}"
        );
    }

    /// A fold that STOPS must hand the document to the authority-sourced
    /// recovery pass, not wait forever.
    ///
    /// Captured in production: a panicking fold worker
    /// (`loro_backend.rs` `missing STABLE_ID metadata`) drops a document's feed
    /// deltas, so its holder is stuck one-member-short while the authority has
    /// four. The gate then skipped every render and disk stayed at the 15-byte
    /// identity header the page pre-flight had written, with the full 488-byte
    /// document owed — silently, forever. The escalation cannot catch this: it
    /// only counts skips that blocked NEW content, and a stalled fold is
    /// precisely the case where no new content ever arrives.
    ///
    /// `Ok(false)` is the contract this asserts: `di.rs` reads it as "this doc
    /// needs the bulk pass", which renders from the authority and does not need
    /// the fold at all.
    #[tokio::test]
    async fn a_fold_that_stops_converging_asks_for_an_authority_resync() {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut fixture = TestFixture::new(temp_dir.path());
        let p_a = fixture.doc_id.clone();
        let a = text_block("st-a", &p_a, "st-a-outer", 1, 0);
        // `st-ghost` is in the authority and its delta never arrives — the
        // dropped-fold shape.
        let ghost = text_block("st-ghost", &p_a, "st-ghost-never-folds", 1, 1);
        fixture.seed_blocks(&[a.clone(), ghost]);
        fixture.controller.initialize().await.expect("initialize");

        // Re-deliver the SAME block: no new content, exactly as a stalled fold
        // looks from the controller's side.
        let delta = holon_filesystem::BlockDelta::Upsert {
            block: a,
            prev: None,
        };
        let mut verdicts = Vec::new();
        for _ in 0..(GATE_SKIPS_BEFORE_DEGRADED_FOR_TEST + 2) {
            verdicts.push(
                fixture
                    .controller
                    .on_block_changed(&p_a, &delta)
                    .await
                    .expect("a stalled fold is not an error"),
            );
        }

        assert!(
            verdicts.contains(&false),
            "a fold that stops converging must eventually report `false` so the authority-sourced \
             recovery pass runs — otherwise the file stays stale for the life of the process with \
             nothing said. Verdicts: {verdicts:?}"
        );
        assert_eq!(
            verdicts.iter().filter(|v| !**v).count(),
            1,
            "the re-sync must be asked for ONCE per episode; re-arming the debounced bulk pass on \
             every subsequent event would turn one stalled document into a permanent full-vault \
             re-render loop. Verdicts: {verdicts:?}"
        );
    }

    /// The captured production mechanism, in miniature: the holder holds the
    /// RIGHT ID SET but one member still carries its pre-move parent.
    ///
    /// Membership equality passes; the member is unreachable from the root;
    /// `document_order` excludes it; the render omits a block that genuinely
    /// belongs to this file; and the guard — correctly — vetoes. That chain was
    /// 55% of runs of the `journals-external-rewrite-strips-convert-link-marks`
    /// keystone case. Comparing `(id, parent)` pairs is what stops it at the
    /// gate, so this test fails the moment the gate goes back to comparing ids.
    #[tokio::test]
    async fn a_stale_parent_in_the_holder_skips_the_render() {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut fixture = TestFixture::new(temp_dir.path());
        let p_a = fixture.doc_id.clone();

        // Authority: A, and C directly under the document root.
        let a = text_block("sp-a", &p_a, "sp-a-outer", 1, 0);
        let c_authoritative = text_block("sp-c", &p_a, "sp-c-moved-to-root", 1, 1);
        fixture.seed_blocks(&[a.clone(), c_authoritative.clone()]);
        fixture.controller.initialize().await.expect("initialize");
        write_back(&mut fixture, &p_a, &a)
            .await
            .expect("warm write");
        let before = tokio::fs::read_to_string(fixture.file_path())
            .await
            .unwrap();

        // Holder: the SAME two ids, but C still parented under A — the state a
        // re-home leaves behind until C's own upsert folds.
        let c_stale = text_block("sp-c", &a.id, "sp-c-moved-to-root", 2, 0);
        fixture
            .controller
            .seed_holder_from_authority(&p_a)
            .await
            .expect("seed");
        fixture.controller.apply_block_delta(
            &p_a,
            &holon_filesystem::BlockDelta::Upsert {
                block: c_stale,
                prev: None,
            },
        );

        let wrote = fixture
            .controller
            .on_block_changed(
                &p_a,
                &holon_filesystem::BlockDelta::Upsert {
                    block: a,
                    prev: None,
                },
            )
            .await
            .expect("a stale parent is a fold to wait for, never an error");

        assert!(wrote, "the doc still resolves to a file");
        assert_eq!(
            tokio::fs::read_to_string(fixture.file_path())
                .await
                .unwrap(),
            before,
            "a holder whose member carries a stale parent must not be rendered — byte-equality, \
             because the failure this pins wrote a file that was missing that member entirely"
        );
    }
}

/// Captures the degraded conditions a refused ingest raises, as
/// `"<path>|<reason>"` — the banner's own payload, so a test asserts on what
/// the user would read rather than on a log line — the paths whose
/// condition was lifted, and the paths whose share-file hold was cleared.
#[derive(Default)]
struct RefusalLog(
    Mutex<Vec<String>>,
    Mutex<Vec<std::path::PathBuf>>,
    Mutex<Vec<std::path::PathBuf>>,
);

impl holon_filesystem::WritebackDisclosure for RefusalLog {
    fn writeback_degraded(&self, _: &str) {}
    fn writeback_stalled(&self, _: &std::path::Path, _: &str) {}
    fn writeback_resumed(&self, _: &std::path::Path) {}
    fn ingest_refused(&self, path: &std::path::Path, _: &str, reason: &str) {
        self.0
            .lock()
            .unwrap()
            .push(format!("{}|{reason}", path.display()));
    }
    fn ingest_recovered(&self, path: &std::path::Path) {
        self.1.lock().unwrap().push(path.to_path_buf());
    }
    fn vault_file_emptied(&self, _: &std::path::Path, _: &str) {}
    fn writeback_lossy(&self, _: &std::path::Path, _: &str) {}
    fn writeback_faithful(&self, _: &std::path::Path) {}
    fn block_in_two_files(
        &self,
        _: &holon_api::EntityUri,
        _: &holon_api::EntityUri,
        _: Option<&std::path::Path>,
        _: &[&std::path::Path],
        _: bool,
    ) {
    }
    fn block_in_one_file_again(&self, _: &holon_api::EntityUri) {}
    fn deleted_block_kept_in_file(&self, _: &holon_api::EntityUri, _: &std::path::Path) {}
    fn deletion_undone(
        &self,
        _: &holon_api::EntityUri,
        _: &std::path::Path,
        _: &[&std::path::Path],
    ) {
    }
    fn undone_deletion_resolved(&self, _: &holon_api::EntityUri) {}
    fn deletion_ended_by_edit(&self, _: &holon_api::EntityUri, _: &std::path::Path) {}
    fn deleted_block_changed_in_holon(&self, _: &holon_api::EntityUri, _: &std::path::Path) {}
    fn companion_page_id_overruled(
        &self,
        _: &str,
        _: &holon_api::EntityUri,
        _: &holon_api::EntityUri,
    ) {
    }
    fn file_edit_overruled(
        &self,
        _: &holon_api::EntityUri,
        _: &std::path::Path,
        _: &str,
        _: holon_conditions::HolonChange,
        _: &std::path::Path,
    ) {
    }
    fn holon_edit_overruled(
        &self,
        _: &holon_api::EntityUri,
        _: &std::path::Path,
        _: &str,
        _: &[String],
        _: &std::path::Path,
    ) {
    }
    fn vault_sync_not_started(&self, _: &std::path::Path, _: &str) {}
    fn vault_state_unreadable(&self, _: &std::path::Path, _: &std::path::Path, _: &str) {}
    fn vault_start_incomplete(&self, _: &std::path::Path, _: &str, _: &str) {}
    fn vault_backlog_ingesting(&self, _: &std::path::Path, _: usize, _: usize) {}
    fn vault_backlog_ingested(&self, _: &std::path::Path) {}
    fn written_files_unrecorded(&self, _: &std::path::Path, _: &[&std::path::Path], _: &str) {}
    fn written_files_recorded(&self, _: &std::path::Path) {}
    fn deleted_block_gone_from_file(&self, _: &holon_api::EntityUri) {}
    fn file_condition_cleared(&self, path: &std::path::Path, kind: &'static str) {
        if kind == holon_conditions::ConditionKind::SHARE_FILE_HELD {
            self.2.lock().unwrap().push(path.to_path_buf());
        }
    }
}

/// D102.a — two vault files that both declare the same block `:ID:`.
///
/// A slug is a document-scoped name, so nothing stops a stale copy or a
/// hand-pasted subtree from carrying one another file already owns. The
/// id-keyed diff then merged the two files' headlines into ONE document and
/// write-back rewrote one file with the other's content. The ruling: refuse the
/// WHOLE second file (walk order decides which is second), disclose it loudly
/// naming both paths and the slug, and ingest nothing of it until a human
/// resolves the collision.
mod duplicate_block_slug_tests {
    use holon_filesystem::ClaimedId;
    use holon_filesystem::IngestOutcome;

    use super::*;

    const FIRST: &str = "\
#+ID: 0f4a1c22-1111-4c19-9d84-2ac6b0e51137
* TODO Shared headline
:PROPERTIES:
:ID: dupblk-shared
:END:
* TODO Only the first file has this
:PROPERTIES:
:ID: dupblk-first-only
:END:
";

    const SECOND: &str = "\
#+ID: 0f4a1c22-2222-4c19-9d84-2ac6b0e51137
* TODO Shared headline
:PROPERTIES:
:ID: dupblk-shared
:END:
* DONE Only the second file has this
:PROPERTIES:
:ID: dupblk-second-only
:END:
";

    #[tokio::test]
    async fn a_second_file_claiming_a_blocks_slug_is_refused_whole_and_disclosed() {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut fixture = TestFixture::new_with(temp_dir.path(), vec!["First".to_string()], false);
        let log = Arc::new(RefusalLog::default());
        fixture.controller = fixture.controller.with_writeback_disclosure(log.clone());
        fixture.controller.initialize().await.expect("initialize");

        let first = fixture.root_dir.join("First.org");
        let second = fixture.root_dir.join("Second.org");
        tokio::fs::write(&first, FIRST).await.unwrap();
        tokio::fs::write(&second, SECOND).await.unwrap();

        assert_eq!(
            fixture.controller.on_file_changed(&first).await.unwrap(),
            IngestOutcome::Ingested,
            "the first file to claim a slug must ingest normally"
        );
        let outcome = fixture.controller.on_file_changed(&second).await.unwrap();

        assert_eq!(
            outcome,
            IngestOutcome::RefusedWhileClaimed(ClaimedId::BlockSlug(EntityUri::block(
                "dupblk-shared"
            ))),
            "a file declaring a slug another file already owns must be REFUSED, naming the slug \
             that beat it — anything else merges two vault files into one document"
        );

        for slug in ["dupblk-second-only", "dupblk-shared"] {
            let stored = fixture
                .store
                .get_block_authoritative(&EntityUri::block(slug))
                .await
                .unwrap();
            let from_second = slug == "dupblk-second-only";
            assert_eq!(
                stored.is_none(),
                from_second,
                "refusing the file must leave NOTHING of it in the store while leaving the \
                 claimant's own blocks untouched; slug {slug} was {stored:?}"
            );
        }

        assert_eq!(
            tokio::fs::read_to_string(&first).await.unwrap(),
            FIRST,
            "the claimant's bytes must be untouched — the merge's observable damage was \
             write-back rewriting one file with the other's headlines"
        );

        let raised = log.0.lock().unwrap().clone();
        assert_eq!(
            raised.len(),
            1,
            "the refusal must raise EXACTLY one degraded condition, keyed by the refused file. \
             Raised: {raised:?}"
        );
        for needle in ["First.org", "Second.org", "dupblk-shared"] {
            assert!(
                raised[0].contains(needle),
                "the banner must name both files and the slug so a user can decide which copy to \
                 keep; '{needle}' is missing from: {}",
                raised[0]
            );
        }
        assert!(
            raised[0].contains("compare the two before you delete one")
                && !["copy", "stray"]
                    .iter()
                    .any(|word| raised[0].contains(word)),
            "the two files have different texts, so neither is a copy to delete: {}",
            raised[0]
        );
    }

    /// `FIRST`'s `#+ID:` — the doc root `dupblk-shared` is stored under.
    const SHARED_DOC_ROOT: &str = "0f4a1c22-1111-4c19-9d84-2ac6b0e51137";

    /// `SECOND`'s `#+ID:`.
    const SECOND_DOC_ROOT: &str = "0f4a1c22-2222-4c19-9d84-2ac6b0e51137";

    const THIRD_DOC_ROOT: &str = "0f4a1c22-3333-4c19-9d84-2ac6b0e51137";
    const THIRD: &str = "\
#+ID: 0f4a1c22-3333-4c19-9d84-2ac6b0e51137
* TODO Only the third file has this
:PROPERTIES:
:ID: dupblk-third-only
:END:
";

    /// The document the store's authority routes `dupblk-shared` to when the
    /// second file is ingested.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum AuthorityTarget {
        /// No document: the slug's root row is not stored.
        Unknown,
        Claimant,
        /// A third file that is on disk.
        Third,
        /// A third file the controller knows as the document's home, gone
        /// from disk.
        ThirdMissing,
    }

    fn authority_target() -> impl Strategy<Value = AuthorityTarget> {
        prop_oneof![
            Just(AuthorityTarget::Unknown),
            Just(AuthorityTarget::Claimant),
            Just(AuthorityTarget::Third),
            Just(AuthorityTarget::ThirdMissing),
        ]
    }

    /// The second file declares `dupblk-shared`, which the first file holds,
    /// and the user edits the second file's own headline. `stale`: the second
    /// file already declared the slug when Holon last ingested it, so the copy
    /// is a leftover and not one the edit added.
    ///
    /// The file is admitted, and the edit applied, exactly when the slug is a
    /// copy and not a contested identity: the authority routes it to the
    /// claimant, or to a third file on disk while the copy is a leftover.
    /// Otherwise the whole file is refused, nothing of the edit reaches the
    /// store, and one condition names both files and the slug.
    async fn check_a_colliding_slug(target: AuthorityTarget, stale: bool) {
        let case = format!("{target:?}, stale {stale}");
        let temp_dir = tempfile::tempdir().unwrap();
        let mut fixture = TestFixture::new_with(temp_dir.path(), vec!["First".to_string()], false);
        let log = Arc::new(RefusalLog::default());
        fixture.controller = fixture.controller.with_writeback_disclosure(log.clone());
        fixture.controller.initialize().await.expect("initialize");

        let first = fixture.root_dir.join("First.org");
        let second = fixture.root_dir.join("Second.org");
        let third = fixture.root_dir.join("Third.org");
        let shared = "* TODO Shared headline\n:PROPERTIES:\n:ID: dupblk-shared\n:END:\n";
        let second_alone = SECOND.replace(shared, "");
        assert_ne!(
            second_alone, SECOND,
            "premise: SECOND declares the shared slug"
        );

        tokio::fs::write(&second, if stale { SECOND } else { second_alone.as_str() })
            .await
            .unwrap();
        assert_eq!(
            fixture.controller.on_file_changed(&second).await.unwrap(),
            IngestOutcome::Ingested,
            "{case}: the second file alone must ingest"
        );
        tokio::fs::write(&second, &second_alone).await.unwrap();
        tokio::fs::write(&first, FIRST).await.unwrap();
        assert_eq!(
            fixture.controller.on_file_changed(&first).await.unwrap(),
            IngestOutcome::Ingested,
            "{case}: no other file on disk declares the slug, so the first file must ingest"
        );
        tokio::fs::write(&third, THIRD).await.unwrap();
        assert_eq!(
            fixture.controller.on_file_changed(&third).await.unwrap(),
            IngestOutcome::Ingested,
            "{case}: the third file must ingest"
        );

        match target {
            AuthorityTarget::Unknown => {
                for root in [SHARED_DOC_ROOT, SECOND_DOC_ROOT, THIRD_DOC_ROOT] {
                    assert!(
                        fixture
                            .store
                            .get_block_authoritative(&EntityUri::block(root))
                            .await
                            .unwrap()
                            .is_none(),
                        "{case}: premise: root {root} must be ABSENT from the store, which is \
                         what makes the authority unknown"
                    );
                }
            }
            AuthorityTarget::Claimant => fixture.route_slug_to("dupblk-shared", SHARED_DOC_ROOT),
            AuthorityTarget::Third => fixture.route_slug_to("dupblk-shared", THIRD_DOC_ROOT),
            AuthorityTarget::ThirdMissing => {
                fixture.route_slug_to("dupblk-shared", THIRD_DOC_ROOT);
                tokio::fs::remove_file(&third).await.unwrap();
            }
        }
        let parent_before = fixture
            .store
            .get_block_authoritative(&EntityUri::block("dupblk-shared"))
            .await
            .unwrap()
            .map(|b| b.parent_id);

        let edited = SECOND.replace(
            "Only the second file has this",
            "Only the second file has this, edited",
        );
        tokio::fs::write(&second, &edited).await.unwrap();
        let outcome = fixture.controller.on_file_changed(&second).await.unwrap();

        let admitted =
            target == AuthorityTarget::Claimant || (target == AuthorityTarget::Third && stale);
        let second_only = fixture
            .store
            .get_block_authoritative(&EntityUri::block("dupblk-second-only"))
            .await
            .unwrap()
            .map(|b| b.content);
        let refusals: Vec<String> = log
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|raised| raised.contains("Second.org"))
            .cloned()
            .collect();
        if admitted {
            assert_eq!(outcome, IngestOutcome::Ingested, "{case}: outcome");
            assert_eq!(
                second_only.as_deref(),
                Some("Only the second file has this, edited"),
                "{case}: the user's edit of the admitted file must reach the store"
            );
            assert!(
                refusals.is_empty(),
                "{case}: an admitted file raises no refusal: {refusals:?}"
            );
        } else {
            assert_eq!(
                outcome,
                IngestOutcome::RefusedWhileClaimed(ClaimedId::BlockSlug(EntityUri::block(
                    "dupblk-shared"
                ))),
                "{case}: a contested slug refuses the whole file"
            );
            assert_ne!(
                second_only.as_deref(),
                Some("Only the second file has this, edited"),
                "{case}: refusing the file must leave nothing of its edit in the store"
            );
            assert_eq!(
                refusals.len(),
                1,
                "{case}: the refusal must raise EXACTLY one condition: {refusals:?}"
            );
            for needle in ["First.org", "Second.org", "dupblk-shared"] {
                assert!(
                    refusals[0].contains(needle),
                    "{case}: the banner must name both files and the slug; '{needle}' is \
                     missing from: {}",
                    refusals[0]
                );
            }
        }
        assert_eq!(
            fixture
                .store
                .get_block_authoritative(&EntityUri::block("dupblk-shared"))
                .await
                .unwrap()
                .map(|b| b.parent_id),
            parent_before,
            "{case}: the slug must stay under its authoritative document, never re-parented"
        );
        assert_eq!(
            tokio::fs::read_to_string(&first).await.unwrap(),
            FIRST,
            "{case}: the claimant's bytes must be untouched"
        );
        if target == AuthorityTarget::Claimant {
            assert_eq!(
                tokio::fs::read_to_string(&second).await.unwrap(),
                edited,
                "{case}: the second file keeps its copy while the claimant still holds the slug"
            );
        }
    }

    /// Fixed cases first: every target, with the copy as a leftover (the
    /// authority moved the slug while the edited file still held Holon's
    /// put-back of it) and without.
    #[test]
    fn a_colliding_slug_is_refused_only_when_contested() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        for (target, stale) in [
            (AuthorityTarget::Unknown, false),
            (AuthorityTarget::Unknown, true),
            (AuthorityTarget::Claimant, false),
            (AuthorityTarget::Claimant, true),
            (AuthorityTarget::Third, false),
            (AuthorityTarget::Third, true),
            (AuthorityTarget::ThirdMissing, false),
            (AuthorityTarget::ThirdMissing, true),
        ] {
            rt.block_on(check_a_colliding_slug(target, stale));
        }
        TestRunner::new(ProptestConfig {
            cases: 32,
            failure_persistence: None,
            ..ProptestConfig::default()
        })
        .run(&(authority_target(), any::<bool>()), |(target, stale)| {
            rt.block_on(check_a_colliding_slug(target, stale));
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{e}"));
    }

    /// The claimant releasing the slug — by an edit, not by leaving disk — must
    /// let the refused file in. A refusal that outlives its cause is a file the
    /// user has already fixed and Holon still ignores.
    #[tokio::test]
    async fn the_refusal_lifts_once_the_claimant_drops_the_slug() {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut fixture = TestFixture::new_with(temp_dir.path(), vec!["First".to_string()], false);
        fixture.controller.initialize().await.expect("initialize");

        let first = fixture.root_dir.join("First.org");
        let second = fixture.root_dir.join("Second.org");
        tokio::fs::write(&first, FIRST).await.unwrap();
        tokio::fs::write(&second, SECOND).await.unwrap();
        let _ = fixture.controller.on_file_changed(&first).await.unwrap();
        let _ = fixture.controller.on_file_changed(&second).await.unwrap();

        let renamed = FIRST.replace("dupblk-shared", "dupblk-first-renamed");
        tokio::fs::write(&first, &renamed).await.unwrap();

        assert_eq!(
            fixture.controller.on_file_changed(&second).await.unwrap(),
            IngestOutcome::Ingested,
            "the claimant no longer declares the slug, so the refusal has nothing left to stand \
             on and the file must ingest"
        );
    }

    /// The side whose edit drops the shared slug.
    #[derive(Debug, Clone, Copy)]
    enum Lifter {
        Claimant,
        Refused,
    }

    #[derive(Debug, Clone)]
    struct LiftCase {
        /// The second file is ingested first and claims the slug.
        second_claims: bool,
        lifter: Lifter,
        /// The refused file is ingested once more before the lifting edit.
        refused_again: bool,
        /// The claimant's edit is ingested before the refused file.
        claimant_edit_ingested: bool,
    }

    /// A slug refusal holds the refused file until an edit drops the shared
    /// slug; then the next ingest of the refused file clears its hold once,
    /// and the claimant is never held.
    async fn check_a_slug_refusal_clears(case: LiftCase) {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut fixture = TestFixture::new_with(temp_dir.path(), vec!["First".to_string()], false);
        let log = Arc::new(RefusalLog::default());
        fixture.controller = fixture.controller.with_writeback_disclosure(log.clone());
        fixture.controller.initialize().await.expect("initialize");

        let first = fixture.root_dir.join("First.org");
        let second = fixture.root_dir.join("Second.org");
        tokio::fs::write(&first, FIRST).await.unwrap();
        tokio::fs::write(&second, SECOND).await.unwrap();
        let (claimant, refused) = if case.second_claims {
            (&second, &first)
        } else {
            (&first, &second)
        };
        let refusal = IngestOutcome::RefusedWhileClaimed(ClaimedId::BlockSlug(EntityUri::block(
            "dupblk-shared",
        )));
        assert_eq!(
            fixture.controller.on_file_changed(claimant).await.unwrap(),
            IngestOutcome::Ingested,
            "{case:?}: the claimant ingests"
        );
        let ingests = if case.refused_again { 2 } else { 1 };
        for _ in 0..ingests {
            assert_eq!(
                fixture.controller.on_file_changed(refused).await.unwrap(),
                refusal,
                "{case:?}: the second file to declare the slug is refused"
            );
        }
        let cleared = |file: &std::path::Path| {
            log.2
                .lock()
                .unwrap()
                .iter()
                .filter(|p| p.file_name() == file.file_name())
                .count()
        };
        assert_eq!(cleared(refused), 0, "{case:?}: cleared while still refused");

        let lifter = match case.lifter {
            Lifter::Claimant => claimant,
            Lifter::Refused => refused,
        };
        let text = tokio::fs::read_to_string(lifter).await.unwrap();
        tokio::fs::write(lifter, text.replace("dupblk-shared", "dupblk-renamed"))
            .await
            .unwrap();
        if matches!(case.lifter, Lifter::Claimant) && case.claimant_edit_ingested {
            assert_eq!(
                fixture.controller.on_file_changed(claimant).await.unwrap(),
                IngestOutcome::Ingested,
                "{case:?}: the claimant's edit ingests"
            );
        }
        assert_eq!(
            fixture.controller.on_file_changed(refused).await.unwrap(),
            IngestOutcome::Ingested,
            "{case:?}: no file declares the slug twice, so the refused file ingests"
        );
        assert_eq!(
            cleared(refused),
            1,
            "{case:?}: the refused file's hold is cleared exactly once: {:?}",
            log.2.lock().unwrap()
        );
        assert_eq!(
            cleared(claimant),
            0,
            "{case:?}: the claimant was never held: {:?}",
            log.2.lock().unwrap()
        );
    }

    /// The clear that `a_change_in_holon_reaches_its_files_whole` reads from
    /// the CLEARED log line.
    #[test]
    fn a_slug_refusal_clears_once_an_edit_drops_the_slug() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let case = (
            any::<bool>(),
            prop_oneof![Just(Lifter::Claimant), Just(Lifter::Refused)],
            any::<bool>(),
            any::<bool>(),
        )
            .prop_map(
                |(second_claims, lifter, refused_again, claimant_edit_ingested)| LiftCase {
                    second_claims,
                    lifter,
                    refused_again,
                    claimant_edit_ingested,
                },
            );
        TestRunner::new(ProptestConfig {
            cases: 24,
            failure_persistence: None,
            ..ProptestConfig::default()
        })
        .run(&case, |case| {
            rt.block_on(check_a_slug_refusal_clears(case));
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{e}"));
    }
}

/// Two vault files that both declare the same document `#+ID:`.
///
/// The refusal itself is old and correct — the second file would merge into the
/// first's document and collapse two vault files into one. THE BUG
/// (`2026-09-11-duplicate-doc-id-refused-without-banner`): only the
/// block-`:ID:` twin above reached the degraded banner. The document-level
/// refusal logged at ERROR and stopped there, so a production vault lost a
/// whole page with nothing in the UI to say so. Both refusals cost the user the
/// same page, so both must disclose the same way.
mod duplicate_doc_id_tests {
    use holon_filesystem::ClaimedId;
    use holon_filesystem::IngestOutcome;

    use super::*;

    const SHARED_DOC_ID: &str = "2905bbe4-c5bc-736d-2b7b-87761c174714";

    const FIRST: &str = "\
#+ID: 2905bbe4-c5bc-736d-2b7b-87761c174714
* TODO Only the first file has this
:PROPERTIES:
:ID: dupdoc-first-only
:END:
";

    const SECOND: &str = "\
#+ID: 2905bbe4-c5bc-736d-2b7b-87761c174714
* DONE Only the second file has this
:PROPERTIES:
:ID: dupdoc-second-only
:END:
";

    #[tokio::test]
    async fn a_second_file_claiming_a_doc_id_is_refused_whole_and_disclosed() {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut fixture = TestFixture::new_with(temp_dir.path(), vec!["First".to_string()], false);
        let log = Arc::new(RefusalLog::default());
        fixture.controller = fixture.controller.with_writeback_disclosure(log.clone());
        fixture.controller.initialize().await.expect("initialize");

        let first = fixture.root_dir.join("First.org");
        let second = fixture.root_dir.join("Second.org");
        tokio::fs::write(&first, FIRST).await.unwrap();
        tokio::fs::write(&second, SECOND).await.unwrap();

        assert_eq!(
            fixture.controller.on_file_changed(&first).await.unwrap(),
            IngestOutcome::Ingested,
            "the first file to claim a document id must ingest normally"
        );
        let outcome = fixture.controller.on_file_changed(&second).await.unwrap();

        assert_eq!(
            outcome,
            IngestOutcome::RefusedWhileClaimed(ClaimedId::Document(EntityUri::block(
                SHARED_DOC_ID
            ))),
            "a file declaring a `#+ID:` another file already owns must be REFUSED, naming the id \
             that beat it"
        );
        assert!(
            fixture
                .store
                .get_block_authoritative(&EntityUri::block("dupdoc-second-only"))
                .await
                .unwrap()
                .is_none(),
            "refusing the file must leave NOTHING of it in the store"
        );

        let raised = log.0.lock().unwrap().clone();
        assert_eq!(
            raised.len(),
            1,
            "the refusal must raise EXACTLY one degraded condition, keyed by the refused file — \
             losing a whole page silently is the one outcome we never ship. Raised: {raised:?}"
        );
        for needle in ["First.org", "Second.org", SHARED_DOC_ID] {
            assert!(
                raised[0].contains(needle),
                "the banner must name both files and the id so a user can decide which copy to \
                 keep; '{needle}' is missing from: {}",
                raised[0]
            );
        }
    }

    /// A claimant whose stat fails leaves the second file un-ingested, and the
    /// outcome must say so: `Ingested` tells the caller the store matches the
    /// file, which clears its refusal and its write-back quarantine.
    #[tokio::test]
    async fn a_claim_that_cannot_be_stated_is_not_reported_as_ingested() {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = tempfile::tempdir().unwrap();
        let mut fixture = TestFixture::new_with(temp_dir.path(), vec!["First".to_string()], false);
        fixture.controller.initialize().await.expect("initialize");

        let held = fixture.root_dir.join("held");
        tokio::fs::create_dir(&held).await.unwrap();
        let first = held.join("First.org");
        let second = fixture.root_dir.join("Second.org");
        tokio::fs::write(&first, FIRST).await.unwrap();
        tokio::fs::write(&second, SECOND).await.unwrap();
        assert_eq!(
            fixture.controller.on_file_changed(&first).await.unwrap(),
            IngestOutcome::Ingested,
        );

        std::fs::set_permissions(&held, std::fs::Permissions::from_mode(0o000)).unwrap();
        let outcome = fixture.controller.on_file_changed(&second).await;
        std::fs::set_permissions(&held, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(outcome.unwrap(), IngestOutcome::UnsettledIdentity);
        assert!(
            fixture
                .store
                .get_block_authoritative(&EntityUri::block("dupdoc-second-only"))
                .await
                .unwrap()
                .is_none(),
            "an unsettled file must leave nothing of it in the store"
        );
    }

    /// The page `held/Pasta` is claimed by `locked/Claim.org`, whose `#+ID:`
    /// names it. While that claimant cannot be stat'ed, an id-less
    /// `held/Pasta.org` is not ingested, and the user is shown why until the
    /// file settles.
    #[tokio::test]
    async fn a_name_chain_whose_claimant_cannot_be_stated_is_disclosed_until_it_settles() {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = tempfile::tempdir().unwrap();
        let mut fixture = TestFixture::new_with(
            temp_dir.path(),
            vec!["held".to_string(), "Pasta".to_string()],
            true,
        );
        let log = Arc::new(RefusalLog::default());
        fixture.controller = fixture.controller.with_writeback_disclosure(log.clone());
        fixture.controller.initialize().await.expect("initialize");

        let locked = fixture.root_dir.join("locked");
        tokio::fs::create_dir(&locked).await.unwrap();
        let claimant = locked.join("Claim.org");
        tokio::fs::write(
            &claimant,
            format!("#+ID: {}\n* The claimant's headline\n", fixture.doc_id.id()),
        )
        .await
        .unwrap();
        fixture.ensure_parent_dirs().await;
        let pasta = fixture.file_path();
        tokio::fs::write(
            &pasta,
            "* DONE Only the second file has this\n:PROPERTIES:\n:ID: dupdoc-second-only\n:END:\n",
        )
        .await
        .unwrap();
        assert_eq!(
            fixture.controller.on_file_changed(&claimant).await.unwrap(),
            IngestOutcome::Ingested,
        );

        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let outcome = fixture.controller.on_file_changed(&pasta).await;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(outcome.unwrap(), IngestOutcome::UnsettledIdentity);
        assert!(
            fixture
                .store
                .get_block_authoritative(&EntityUri::block("dupdoc-second-only"))
                .await
                .unwrap()
                .is_none(),
            "an unsettled file must leave nothing of it in the store"
        );
        let raised = log.0.lock().unwrap().clone();
        assert_eq!(
            raised.len(),
            1,
            "a file left out of the store because its claimant could not be stat'ed must raise \
             one condition. Raised: {raised:?}"
        );
        for needle in ["held/Pasta.org", "locked/Claim.org"] {
            assert!(
                raised[0].contains(needle),
                "the banner must name the file left out and the claimant it could not stat; \
                 '{needle}' is missing from: {}",
                raised[0]
            );
        }

        tokio::fs::remove_file(&claimant).await.unwrap();
        assert_eq!(
            fixture.controller.on_file_changed(&pasta).await.unwrap(),
            IngestOutcome::Ingested,
        );
        assert!(
            log.1.lock().unwrap().contains(&pasta),
            "the condition must lift once the file ingests"
        );
    }
}

/// A file the watcher path ingested is not ingested again by the next
/// poll pass: the poll is only the backstop for a lost event.
async fn check_watcher_ingest_leaves_nothing_for_the_next_poll(
    variant: u8,
    mutations: Vec<TextMutation>,
    path_segments: Vec<String>,
) -> Result<(), TestCaseError> {
    let temp_dir = tempfile::tempdir().unwrap();
    let mut fixture = TestFixture::new_with(temp_dir.path(), path_segments, true);
    fixture.ensure_parent_dirs().await;
    let baseline = stabilize_blocks(
        &generate_baseline_blocks(&fixture.doc_id, variant),
        &fixture.doc_id,
        &fixture.root_dir,
    );
    prop_assume!(!baseline.is_empty());
    fixture.seed_blocks(&baseline);
    fixture
        .controller
        .initialize()
        .await
        .expect("initialize must succeed");

    let mut org = OrgRenderer::render_entitys(&baseline, &fixture.file_path(), &fixture.doc_id)
        .expect("org render")
        .text;
    let mut writes = vec![org.clone()];
    writes.extend(mutations.iter().filter_map(|m| {
        org = apply_text_mutation(&org, m)?;
        Some(org.clone())
    }));
    for (i, text) in writes.iter().enumerate() {
        tokio::fs::write(&fixture.file_path(), text).await.unwrap();
        let _ = fixture
            .controller
            .on_file_changed(&fixture.file_path())
            .await
            .expect("the watcher path ingests the write");
        // An ingest may write the file back; the watcher delivers that too.
        if tokio::fs::read_to_string(&fixture.file_path())
            .await
            .unwrap()
            != *text
        {
            let _ = fixture
                .controller
                .on_file_changed(&fixture.file_path())
                .await
                .expect("the watcher path ingests the write-back");
        }
        let polled = fixture.controller.poll_tracked_files().await.unwrap();
        prop_assert_eq!(polled, 0, "write {} of {}:\n{}", i, writes.len(), text);
    }
    Ok(())
}

#[tokio::test]
async fn a_watcher_ingest_leaves_nothing_for_the_next_poll_fixed_cases() {
    let cases = [(
        1,
        vec![
            TextMutation::DeleteHeadline { headline_idx: 9 },
            TextMutation::ReplaceTitle {
                headline_idx: 0,
                new_title: "a0".to_string(),
            },
        ],
        vec!["AA".to_string()],
    )];
    for (variant, mutations, path_segments) in cases {
        check_watcher_ingest_leaves_nothing_for_the_next_poll(variant, mutations, path_segments)
            .await
            .unwrap();
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 50,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn a_watcher_ingest_leaves_nothing_for_the_next_poll(
        variant in 0..3u8,
        mutations in proptest::collection::vec(text_mutation_strategy(), 0..4),
        path_segments in path_chain_strategy(),
    ) {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(check_watcher_ingest_leaves_nothing_for_the_next_poll(
            variant,
            mutations,
            path_segments,
        ))?;
    }
}

// ============================================================================
// PBT: a refused file waits for the user
// ============================================================================

/// What in the file the org adapter refuses, beside a good new headline.
#[derive(Debug, Clone, Copy)]
enum Refusal {
    PriorityTwice,
    DrawerTaskState,
    WidgetOnlyValue,
    TwoPageIds,
}

impl Refusal {
    fn apply(self, good: &str) -> String {
        let headline = |cookie: &str, drawer: &str| {
            format!("{good}* {cookie}File line\n:PROPERTIES:\n{drawer}\n:END:\n")
        };
        match self {
            Self::PriorityTwice => headline("[#A] ", ":priority: B"),
            Self::DrawerTaskState => headline("", ":task_state: TODO"),
            Self::WidgetOnlyValue => headline("", ":WIDGET_ONLY: perhaps"),
            Self::TwoPageIds => {
                format!(":PROPERTIES:\n:ID: somebody-else\n:END:\n{good}* File line\n")
            }
        }
    }
}

/// One change of the store while the file waits: the user's or a peer's, which
/// reach the controller as the same delta.
#[derive(Debug, Clone)]
enum StoreEdit {
    Change(usize, BlockMutation),
    Add(String),
    DeleteLeaf(usize),
}

#[derive(Debug, Clone)]
enum RefusedEnd {
    Correct,
    /// The corrected file is byte-equal to its own render, so its ingest owes
    /// no write.
    CorrectAsRendered,
    /// The correction also gives a headline another title, which the waiting
    /// edits may have changed too.
    CorrectAndRetitle(usize, String),
    PutBack,
    Remove,
}

#[derive(Debug, Clone)]
struct RefusedCase {
    variant: u8,
    refusal: Refusal,
    /// Each edit, and whether a poll runs after it.
    edits: Vec<(StoreEdit, bool)>,
    end: RefusedEnd,
}

fn refused_case_strategy() -> impl Strategy<Value = RefusedCase> {
    let edit = prop_oneof![
        3 => (0..4usize, block_mutation_strategy())
            .prop_map(|(at, mutation)| StoreEdit::Change(at, mutation)),
        1 => valid_title().prop_map(StoreEdit::Add),
        1 => (0..4usize).prop_map(StoreEdit::DeleteLeaf),
    ];
    (
        0..3u8,
        prop_oneof![
            Just(Refusal::PriorityTwice),
            Just(Refusal::DrawerTaskState),
            Just(Refusal::WidgetOnlyValue),
            Just(Refusal::TwoPageIds),
        ],
        prop::collection::vec((edit, any::<bool>()), 0..=4),
        prop_oneof![
            Just(RefusedEnd::Correct),
            Just(RefusedEnd::CorrectAsRendered),
            (0..5usize, valid_title())
                .prop_map(|(at, title)| RefusedEnd::CorrectAndRetitle(at, title)),
            Just(RefusedEnd::PutBack),
            Just(RefusedEnd::Remove),
        ],
    )
        .prop_map(|(variant, refusal, edits, end)| RefusedCase {
            variant,
            refusal,
            edits,
            end,
        })
}

/// Applies `edit` to the store and delivers its delta. False when the store
/// already held that state.
async fn edit_store(fixture: &mut TestFixture, edit: &StoreEdit) -> bool {
    let doc = fixture.doc_id.clone();
    let blocks = fixture.store.get_all_blocks(doc.as_str());
    match edit {
        StoreEdit::Change(at, mutation) => {
            let texts: Vec<&Block> = blocks
                .iter()
                .filter(|b| b.content_type == ContentType::Text)
                .collect();
            if texts.is_empty() {
                return false;
            }
            let before = texts[at % texts.len()];
            let mut after = before.clone();
            apply_block_mutation(&mut after, mutation);
            if NormalizedBlock::from_block(before) == NormalizedBlock::from_block(&after) {
                return false;
            }
            fixture.store.apply_update(after.clone());
            upsert(fixture, &doc, &after).await.expect("an edit");
        }
        StoreEdit::Add(title) => {
            let id = EntityUri::block_random();
            let mut block = Block::new_text(id.clone(), doc.clone(), title.clone());
            block.set_level(1);
            block.set_property("ID", Value::String(id.id().to_string()));
            fixture.store.apply_create(block.clone());
            upsert(fixture, &doc, &block).await.expect("a new block");
        }
        StoreEdit::DeleteLeaf(at) => {
            let leaves: Vec<&Block> = blocks
                .iter()
                .filter(|b| blocks.iter().all(|c| c.parent_id != b.id))
                .collect();
            // The last block stays: a page without text is refused as emptied.
            if leaves.len() < 2 {
                return false;
            }
            let id = leaves[at % leaves.len()].id.clone();
            fixture.store.apply_delete(id.as_str());
            retract(fixture, &doc, &id).await.expect("a delete");
        }
    }
    true
}

/// A file the adapter refuses keeps its bytes whatever the store does, and the
/// edits of that time reach the file once it reads again. Returns whether an
/// edit changed the store while the file was refused.
async fn check_a_refused_file_waits(case: RefusedCase) -> Result<bool, TestCaseError> {
    let temp_dir = tempfile::tempdir().unwrap();
    let mut fixture = TestFixture::new(temp_dir.path());
    let log = Arc::new(RefusalLog::default());
    fixture.controller = fixture.controller.with_writeback_disclosure(log.clone());
    let doc = fixture.doc_id.clone();
    let path = fixture.file_path();
    let baseline = stabilize_blocks(
        &generate_baseline_blocks(&doc, case.variant),
        &doc,
        &fixture.root_dir,
    );
    fixture.seed_blocks(&baseline);
    fixture.controller.initialize().await.expect("initialize");
    let org = OrgRenderer::render_entitys(&baseline, &path, &doc)
        .expect("org render")
        .text;
    std::fs::write(&path, format!("#+ID: {}\n{org}", doc.id())).unwrap();
    let _ = fixture.controller.on_file_changed(&path).await.unwrap();
    fixture
        .controller
        .seed_holder_from_authority(&doc)
        .await
        .unwrap();
    let good = std::fs::read_to_string(&path).unwrap();
    let last_good = fixture.store.get_all_blocks(doc.as_str());

    let bad = case.refusal.apply(&good);
    std::fs::write(&path, &bad).unwrap();
    let refused = fixture.controller.on_file_changed(&path).await;
    prop_assert!(
        refused.is_err_and(|e| e
            .downcast_ref::<holon_filesystem::AdapterRefusal>()
            .is_some()),
        "premise: the adapter refuses\n{}",
        bad
    );
    log.1.lock().unwrap().clear();

    let mut edited = false;
    for (edit, poll) in &case.edits {
        edited |= edit_store(&mut fixture, edit).await;
        if *poll {
            fixture.controller.poll_tracked_files().await.unwrap();
        }
        prop_assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            bad.clone(),
            "after {:?}: the refused file holds what the user saved",
            edit
        );
    }
    prop_assert!(
        log.1.lock().unwrap().is_empty(),
        "the notice was lifted while the file waits"
    );
    prop_assert_eq!(
        log.0.lock().unwrap().len(),
        1,
        "an edit in Holon ingests the unchanged refused file again"
    );
    let waiting = fixture.store.get_all_blocks(doc.as_str());

    let corrected = format!("{good}* File line\n");
    let text = match &case.end {
        RefusedEnd::Correct => corrected,
        RefusedEnd::CorrectAsRendered => {
            format!(
                "{corrected}:PROPERTIES:\n:ID: {}\n:END:\n",
                EntityUri::block_random().id()
            )
        }
        RefusedEnd::CorrectAndRetitle(at, title) => apply_text_mutation(
            &corrected,
            &TextMutation::ReplaceTitle {
                headline_idx: *at,
                new_title: title.clone(),
            },
        )
        .unwrap_or(corrected),
        RefusedEnd::PutBack => good,
        RefusedEnd::Remove => {
            std::fs::remove_file(&path).unwrap();
            fixture.controller.poll_tracked_files().await.unwrap();
            prop_assert!(
                log.1.lock().unwrap().contains(&path),
                "the notice outlives the file"
            );
            return Ok(edited);
        }
    };
    std::fs::write(&path, &text).unwrap();
    let _ = fixture.controller.on_file_changed(&path).await.unwrap();
    prop_assert!(
        log.1.lock().unwrap().contains(&path),
        "the notice stays after a clean read"
    );
    // The feed reports only the blocks the ingest changed.
    for block in fixture.store.get_all_blocks(doc.as_str()) {
        if !waiting.contains(&block) {
            upsert(&mut fixture, &doc, &block).await.unwrap();
        }
    }
    fixture.controller.poll_tracked_files().await.unwrap();

    let stored = fixture.store.get_all_blocks(doc.as_str());
    let disk = std::fs::read_to_string(&path).unwrap();
    let in_file = parse_org_file(&path, &disk, &EntityUri::no_parent(), &fixture.root_dir).unwrap();
    assert_blocks_equivalent(&stored, &in_file.blocks, "the store and the file");

    let parse = |text: &str| {
        normalize_blocks(
            &parse_org_file(&path, text, &EntityUri::no_parent(), &fixture.root_dir)
                .unwrap()
                .blocks,
        )
    };
    let (by_file, last_good, waiting, stored) = (
        parse(&text),
        normalize_blocks(&last_good),
        normalize_blocks(&waiting),
        normalize_blocks(&stored),
    );
    for (id, block) in &waiting {
        let held = stored.get(id);
        let file_changed = by_file.get(id).map(|b| &b.title) != last_good.get(id).map(|b| &b.title)
            && last_good.contains_key(id);
        if file_changed {
            let titles = [&block.title, &by_file[id].title];
            prop_assert!(
                held.is_some_and(|b| titles.contains(&&b.title)),
                "{}: {:?} holds neither side's title {:?}",
                id,
                held,
                titles
            );
        } else {
            prop_assert_eq!(held, Some(block), "the waiting edit of {} is lost", id);
        }
    }
    let file_line = !matches!(case.end, RefusedEnd::PutBack);
    let line_title = stored
        .iter()
        .filter(|(id, _)| !waiting.contains_key(*id) && !last_good.contains_key(*id))
        .count();
    prop_assert_eq!(
        line_title,
        usize::from(file_line),
        "the line of the corrected file: {:?}",
        stored
    );

    edit_store(&mut fixture, &StoreEdit::Add("Later".to_string())).await;
    fixture.controller.poll_tracked_files().await.unwrap();
    let disk = std::fs::read_to_string(&path).unwrap();
    prop_assert!(
        disk.contains("* Later\n"),
        "an edit after the correction does not reach the file:\n{}",
        disk
    );
    Ok(edited)
}

#[tokio::test]
async fn a_refused_file_waits_fixed_cases() {
    let retitle = |title: &str| StoreEdit::Change(0, BlockMutation::SetTitle(title.to_string()));
    let cases = [
        (
            Refusal::PriorityTwice,
            vec![(retitle("Edited"), false)],
            RefusedEnd::PutBack,
        ),
        (
            Refusal::DrawerTaskState,
            vec![(retitle("Edited"), true), (retitle("Edited again"), true)],
            RefusedEnd::Correct,
        ),
        (
            Refusal::WidgetOnlyValue,
            vec![(retitle("Edited"), true)],
            RefusedEnd::CorrectAndRetitle(0, "By hand".to_string()),
        ),
        (
            Refusal::TwoPageIds,
            vec![
                (StoreEdit::DeleteLeaf(0), true),
                (StoreEdit::Add("Added".to_string()), false),
            ],
            RefusedEnd::PutBack,
        ),
        (
            Refusal::PriorityTwice,
            vec![(retitle("Edited"), true)],
            RefusedEnd::Remove,
        ),
        (Refusal::PriorityTwice, vec![], RefusedEnd::Correct),
        (
            Refusal::PriorityTwice,
            vec![],
            RefusedEnd::CorrectAsRendered,
        ),
        (Refusal::PriorityTwice, vec![], RefusedEnd::PutBack),
    ];
    for (refusal, edits, end) in cases {
        let case = RefusedCase {
            variant: 0,
            refusal,
            edits,
            end,
        };
        let edited = check_a_refused_file_waits(case.clone())
            .await
            .unwrap_or_else(|e| panic!("{case:?}: {e}"));
        assert_eq!(
            edited,
            !case.edits.is_empty(),
            "{case:?}: whether an edit reached the store"
        );
    }
}

#[test]
fn a_refused_file_waits() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let edited = std::cell::Cell::new(0u32);
    proptest::test_runner::TestRunner::new(ProptestConfig {
        cases: 100,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&refused_case_strategy(), |case| {
        if rt.block_on(check_a_refused_file_waits(case))? {
            edited.set(edited.get() + 1);
        }
        Ok(())
    })
    .unwrap_or_else(|e| panic!("{e}"));
    println!("{} cases changed the store while refused", edited.get());
    assert!(
        edited.get() > 0,
        "no case changed the store while the file was refused"
    );
}

/// A refused file keeps its bytes whichever way the store's later text is
/// rendered, also the second time. Not a random draw: the two callers of the
/// write-back are the whole input space; `a_refused_file_waits` draws the
/// edits.
#[tokio::test]
async fn a_refused_file_waits_for_each_caller_of_the_write_back() {
    let mut written = Vec::new();
    for re_render in [false, true] {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut fixture = TestFixture::new(temp_dir.path());
        let doc = fixture.doc_id.clone();
        let path = fixture.file_path();
        let baseline =
            stabilize_blocks(&generate_baseline_blocks(&doc, 0), &doc, &fixture.root_dir);
        fixture.seed_blocks(&baseline);
        fixture.controller.initialize().await.expect("initialize");
        let org = OrgRenderer::render_entitys(&baseline, &path, &doc)
            .expect("org render")
            .text;
        std::fs::write(&path, format!("#+ID: {}\n{org}", doc.id())).unwrap();
        let _ = fixture.controller.on_file_changed(&path).await.unwrap();
        fixture
            .controller
            .seed_holder_from_authority(&doc)
            .await
            .unwrap();
        let good = std::fs::read_to_string(&path).unwrap();
        let refused = format!("{good}* [#A] File line\n:PROPERTIES:\n:priority: B\n:END:\n");
        std::fs::write(&path, &refused).unwrap();
        let read = fixture.controller.on_file_changed(&path).await;
        assert!(
            read.is_err_and(|e| e.is::<holon_filesystem::AdapterRefusal>()),
            "premise: the adapter refuses\n{refused}"
        );
        for title in ["Edited", "Edited again"] {
            let mut block = fixture.store.get_all_blocks(doc.as_str())[0].clone();
            apply_block_mutation(&mut block, &BlockMutation::SetTitle(title.to_string()));
            fixture.store.apply_update(block.clone());
            if re_render {
                fixture
                    .controller
                    .re_render_all_tracked(&std::collections::HashSet::new())
                    .await
                    .expect("re-render");
            } else {
                write_back(&mut fixture, &doc, &block)
                    .await
                    .expect("an edit");
            }
            let disk = std::fs::read_to_string(&path).unwrap();
            let caller = if re_render {
                "re_render_all_tracked"
            } else {
                "on_block_changed"
            };
            println!("[case] {caller} after {title:?}: kept {}", disk == refused);
            if disk != refused {
                written.push(format!("{caller} after {title:?}"));
            }
        }
    }
    assert!(
        written.is_empty(),
        "the refused file was written by {written:?}"
    );
}

/// A page and the files that take its name while Holon is closed, or while it
/// runs: which file is the page's, and what every other file gets.
mod a_file_without_an_id_takes_no_claimed_page {
    use std::cell::Cell;
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use holon_api::capability::Consolidator;
    use holon_filesystem::BlockDelta;
    use holon_filesystem::IngestOutcome;
    use proptest::test_runner::TestRunner;

    use super::*;
    use crate::org_vault_double::DOC_ID;
    use crate::org_vault_double::MapAliasRegistrar;
    use crate::org_vault_double::Vault;
    use crate::org_vault_double::vault;

    const PAGE: &str = "page-p";
    const OTHER_PAGE: &str = "page-q";
    /// No page in Holon has this id.
    const UNKNOWN_PAGE: &str = "page-x";
    const PAGE_FILE: &str = "My notes.org";
    const RESPELLED_FILE: &str = "My  notes.org";
    const OTHER_FILE: &str = "Other page.org";

    /// What became of the page's file. Two files that exchange a part of their
    /// blocks are not drawn: that start overflows the stack.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum PageFile {
        Stays,
        Renamed,
        MovedToFolder,
        /// It and the file of another page exchanged their names.
        Exchanged,
        Deleted,
        /// The file of another page took its name.
        Replaced,
        /// So did a file that Holon refuses, of a page that is not in Holon.
        /// One that Holon reads adds a page of this name, as `NewId::Own` does.
        ReplacedByAnUnknownPage,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum PageText {
        Unchanged,
        Edited,
        /// The text does not parse; the page id in it does.
        Broken,
        /// As `Broken`, and none of the page's lines is left in it.
        BrokenAnew,
        /// The page id in it is refused.
        BadId,
    }

    /// The recorded state of the page's file at the next start.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Row {
        Recorded,
        /// Holon stopped before it recorded what it wrote.
        EmptyHash,
        /// The store is kept, the recorded file state is not.
        Lost,
    }

    /// How the page's file got another spelling of the title as its name.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Respelled {
        No,
        WhileClosed,
        WhileRunning,
    }

    /// The row of the old name of a respelled file, as a database holds it
    /// that an older Holon wrote.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum OldRow {
        /// It records no page.
        Emptied,
        /// It records the page. A new file there has a text of its own.
        Recorded,
        /// It records the page. A new file there is a copy of the old text.
        RecordedCopy,
    }

    /// What the user does to the page in Holon.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum HolonEdit {
        Nothing,
        ChangeLine,
        AddBlock,
        DeleteBlock,
    }

    /// How the user says which of several files is the page's.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Choice {
        /// The other files get other names.
        Rename,
        /// As `Rename`, and Holon sees a deletion and a new file.
        DeleteAndCreate,
        /// The page's file gets the page's id line.
        IdLine,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum NewId {
        No,
        OfPage,
        Own,
    }

    #[derive(Debug, Clone)]
    struct Case {
        in_folder: bool,
        /// Whether the page's file declares the page's id. A file without one
        /// is the page's by its name and its recorded state.
        declares: bool,
        respelled: Respelled,
        old_row: OldRow,
        /// Whether the rows of vanished files stay, as after a stop before the
        /// app's own sync pass dropped them.
        keeps_old_rows: bool,
        page_file: PageFile,
        /// The text of the page's file, or of the file that took its name.
        text: PageText,
        row: Row,
        /// Whether the files change while Holon runs.
        running: bool,
        /// The files of the Loro store: without them Holon finds a page's file
        /// by its title.
        aliases: bool,
        new_files: Vec<NewId>,
        /// Turns the list of free names before `new_files` take them.
        first_name: usize,
        /// The sort keys of the files in the first read order.
        order: Vec<u8>,
        choice: Choice,
        /// The edit while no file is the page's.
        while_waiting: HolonEdit,
        /// Whether Holon starts again between that edit and the choice.
        restart_while_waiting: bool,
    }

    fn drawer(id: &str) -> String {
        format!(":PROPERTIES:\n:ID: {id}\n:END:\n")
    }

    const BROKEN: &str = "* [#A] Broken\n:PROPERTIES:\n:ID: p-c\n:priority: B\n:END:\n";

    fn page_text(declares: bool, text: PageText) -> String {
        let id = match (text, declares) {
            (PageText::BadId, _) => format!("#+ID: block:{PAGE}\n"),
            (_, true) => format!("#+ID: {PAGE}\n"),
            (_, false) => String::new(),
        };
        let first = match text {
            PageText::Edited => "Buy bread",
            _ => "Buy milk",
        };
        let mut org = match text {
            PageText::BrokenAnew => id,
            _ => format!(
                "{id}* {first}\n{}* Call the dentist\n{}",
                drawer("p-a"),
                drawer("p-b")
            ),
        };
        match text {
            PageText::Edited => org.push_str(&format!("* Added\n{}", drawer("p-c"))),
            PageText::Broken | PageText::BrokenAnew => org.push_str(BROKEN),
            PageText::Unchanged | PageText::BadId => {}
        }
        org
    }

    fn new_line(i: usize) -> String {
        format!("The line of new file {i}")
    }

    fn new_text(i: usize, id: NewId) -> String {
        let id = match id {
            NewId::No => String::new(),
            NewId::OfPage => format!("#+ID: {PAGE}\n"),
            NewId::Own => format!("#+ID: new-{i}\n"),
        };
        format!("{id}* {}\n", new_line(i))
    }

    impl Case {
        /// A store without history cannot tell a deleted block from a lost one
        /// (`store_may_be_ahead` in `ingest_file`), so a file that the user
        /// changed, also only by the id line, brings the block back.
        fn deleted_block_comes_back(&self) -> bool {
            self.row == Row::Recorded
                && self.while_waiting == HolonEdit::DeleteBlock
                && (self.text == PageText::Edited || self.choice == Choice::IdLine)
        }

        /// The hash of the page's row is cleared, Holon refuses the file at the
        /// page's own place, and no new file has an id of its own.
        fn no_hash_and_page_file_refused(&self) -> bool {
            self.row == Row::EmptyHash
                && !self.running
                && self.page_file == PageFile::Replaced
                && !matches!(self.text, PageText::Unchanged | PageText::Edited)
                && !self.new_files.contains(&NewId::Own)
        }

        /// The title of the page: it follows a new file name that Holon sees.
        fn title(&self) -> &'static str {
            let file = match self.respelled {
                Respelled::No | Respelled::WhileClosed => PAGE_FILE,
                Respelled::WhileRunning => RESPELLED_FILE,
            };
            file.strip_suffix(".org").unwrap()
        }

        /// The free names that name the page, the page's own title first.
        fn names(&self) -> Vec<&'static str> {
            let mut names = match self.page_file {
                PageFile::Renamed | PageFile::MovedToFolder | PageFile::Deleted => vec![PAGE_FILE],
                PageFile::Stays
                | PageFile::Exchanged
                | PageFile::Replaced
                | PageFile::ReplacedByAnUnknownPage => vec![],
            };
            names.push(match self.respelled {
                Respelled::No => RESPELLED_FILE,
                Respelled::WhileClosed | Respelled::WhileRunning => PAGE_FILE,
            });
            names.push("My   notes.org");
            let turn = self.first_name % names.len();
            names.rotate_left(turn);
            names
        }
    }

    type Outcomes = HashMap<PathBuf, Result<IngestOutcome>>;

    async fn read_files(
        controller: &mut FileSyncController,
        files: &[PathBuf],
        outcomes: &mut Outcomes,
    ) {
        for file in files {
            let outcome = controller.on_file_changed(file).await;
            outcomes.insert(file.clone(), outcome);
        }
    }

    /// One start over `files`, all the files on disk.
    async fn boot(controller: &mut FileSyncController, files: &[PathBuf]) -> Outcomes {
        let mut outcomes = HashMap::new();
        controller.initialize().await.expect("initialize");
        controller.begin_initial_scan();
        read_files(controller, files, &mut outcomes).await;
        let waiting = controller.take_waiting_files();
        read_files(controller, &waiting, &mut outcomes).await;
        controller
            .finish_initial_scan(30_000)
            .await
            .expect("finish the scan");
        outcomes
    }

    /// What a running session does after a change that names no page.
    async fn re_render(controller: &mut FileSyncController) {
        controller
            .re_render_all_tracked(&std::collections::HashSet::new())
            .await
            .expect("re-render the files that Holon read in");
    }

    fn row_key(v: &Vault, file: &Path) -> EntityUri {
        let root = v.path.parent().unwrap();
        EntityUri::file(file.strip_prefix(root).unwrap().to_str().unwrap())
    }

    /// `OrgModeSyncProvider::sync` drops the rows of vanished files in a task
    /// beside the scan. The scan of the same start can still load them.
    fn drop_old_rows(v: &Vault, files: &[PathBuf]) {
        let on_disk: Vec<EntityUri> = files.iter().map(|file| row_key(v, file)).collect();
        v.rows
            .lock()
            .unwrap()
            .retain(|file, _| on_disk.contains(file));
    }

    /// Which file a start must find to be the file of the page.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Home {
        /// A file says which page it is of, or tries to.
        Declared,
        File(PathBuf),
        Nobody,
    }

    fn expected_home(
        v: &Vault,
        controller: &FileSyncController,
        page_id: &EntityUri,
        files: &Files,
    ) -> Home {
        let text = |path: &Path| std::fs::read_to_string(path).unwrap();
        let id_line = |path: &PathBuf| {
            let text = text(path);
            let line = text.lines().find(|line| line.starts_with("#+ID:"));
            line.map(str::to_string)
        };
        let of_page = [format!("#+ID: {PAGE}"), format!("#+ID: block:{PAGE}")];
        if files
            .all
            .iter()
            .any(|path| id_line(path).is_some_and(|line| of_page.contains(&line)))
        {
            return Home::Declared;
        }
        let of_others = [OTHER_PAGE, UNKNOWN_PAGE].map(|page| format!("#+ID: {page}"));
        let rows = v.rows.lock().unwrap();
        let recorded: Vec<&PathBuf> = files
            .all
            .iter()
            .filter(|path| {
                !id_line(path).is_some_and(|line| of_others.contains(&line))
                    && rows
                        .get(&row_key(v, path))
                        .is_some_and(|row| row.document_id.as_ref() == Some(page_id))
            })
            .collect();
        let candidates = match recorded.len() {
            0 => files
                .all
                .iter()
                .filter(|path| !id_line(path).is_some_and(|line| !line.contains("block:")))
                .collect(),
            1 => recorded,
            _ => recorded
                .into_iter()
                .filter(|path| {
                    rows[&row_key(v, path)].content_hash == controller.projection_hash(&text(path))
                })
                .collect(),
        };
        match candidates.as_slice() {
            [home] => Home::File((*home).clone()),
            _ => Home::Nobody,
        }
    }

    fn rows_of(v: &Vault, page_id: &EntityUri) -> usize {
        let rows = v.rows.lock().unwrap();
        rows.values()
            .filter(|row| row.document_id.as_ref() == Some(page_id))
            .count()
    }

    fn with_aliases(
        controller: FileSyncController,
        aliases: &Option<Arc<MapAliasRegistrar>>,
    ) -> FileSyncController {
        match aliases {
            Some(aliases) => controller.with_alias_registrar(aliases.clone()),
            None => controller,
        }
    }

    /// Restarts with a recorded hash to load, restarts with only the page's
    /// row and its empty hash, and restarts of cases that lost their rows.
    static RESTARTS: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];

    /// The next start of a case. It has rows of the last one to load, except
    /// in a case that lost them.
    fn restarted(
        v: &Vault,
        row: Row,
        aliases: &Option<Arc<MapAliasRegistrar>>,
    ) -> FileSyncController {
        if row == Row::Lost {
            RESTARTS[2].fetch_add(1, Ordering::Relaxed);
        } else {
            let recorded = |row: &holon_filesystem::FileProjection| !row.content_hash.is_empty();
            assert!(
                v.rows.lock().unwrap().values().any(recorded),
                "the last start recorded the hash of a file"
            );
            RESTARTS[0].fetch_add(1, Ordering::Relaxed);
        }
        with_aliases(v.restart(), aliases)
    }

    fn stored(v: &Vault, line: &str) -> bool {
        v.store
            .lock()
            .unwrap()
            .values()
            .any(|b| b.content.trim() == line)
    }

    /// The files of one case on disk, after the user's changes.
    struct Files {
        start: PathBuf,
        page: Option<PathBuf>,
        page_text: Option<String>,
        new: Vec<(PathBuf, NewId, String)>,
        all: Vec<PathBuf>,
    }

    fn change_files(case: &Case, dir: &Path) -> Files {
        let start = dir.join(match case.respelled {
            Respelled::No => PAGE_FILE,
            Respelled::WhileClosed | Respelled::WhileRunning => RESPELLED_FILE,
        });
        let other = dir.join(OTHER_FILE);
        // The first start wrote the page's id into its file.
        if case.text != PageText::Unchanged || !case.declares {
            std::fs::write(&start, page_text(case.declares, case.text)).unwrap();
        }
        let page = match case.page_file {
            PageFile::Stays => Some(start.clone()),
            PageFile::Renamed => Some(dir.join("Page.org")),
            PageFile::MovedToFolder => Some(dir.join("Old").join(PAGE_FILE)),
            PageFile::Exchanged => {
                let aside = dir.join("aside");
                std::fs::rename(&other, &aside).unwrap();
                std::fs::rename(&start, &other).unwrap();
                std::fs::rename(&aside, &start).unwrap();
                Some(other.clone())
            }
            PageFile::Deleted => {
                std::fs::remove_file(&start).unwrap();
                None
            }
            PageFile::Replaced => {
                let text = match case.text {
                    PageText::Broken | PageText::BrokenAnew => {
                        format!("#+ID: {OTHER_PAGE}\n{BROKEN}")
                    }
                    PageText::BadId => format!("#+ID: block:{OTHER_PAGE}\n"),
                    PageText::Unchanged | PageText::Edited => {
                        std::fs::read_to_string(&other).unwrap()
                    }
                };
                std::fs::write(&other, text).unwrap();
                std::fs::rename(&other, &start).unwrap();
                None
            }
            PageFile::ReplacedByAnUnknownPage => {
                let text = match case.text {
                    PageText::Broken | PageText::BrokenAnew => {
                        format!("#+ID: {UNKNOWN_PAGE}\n{BROKEN}")
                    }
                    PageText::BadId => format!("#+ID: block:{UNKNOWN_PAGE}\n"),
                    PageText::Unchanged | PageText::Edited => unreachable!("Holon reads it"),
                };
                std::fs::write(&start, text).unwrap();
                None
            }
        };
        if let (PageFile::Renamed | PageFile::MovedToFolder, Some(to)) = (case.page_file, &page) {
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::rename(dir.join(PAGE_FILE), to).unwrap();
        }
        let new: Vec<_> = case
            .new_files
            .iter()
            .zip(case.names())
            .enumerate()
            .map(|(i, (id, name))| {
                let text = match case.old_row {
                    OldRow::RecordedCopy if name == PAGE_FILE => {
                        page_text(false, PageText::Unchanged)
                    }
                    _ => new_text(i, *id),
                };
                let path = dir.join(name);
                std::fs::write(&path, &text).unwrap();
                (path, *id, text)
            })
            .collect();
        let mut all: Vec<PathBuf> = page.iter().cloned().collect();
        all.extend(new.iter().map(|(path, ..)| path.clone()));
        all.extend([start.clone(), other.clone()]);
        all.retain(|path| path.exists());
        all.sort();
        all.dedup();
        Files {
            start,
            page_text: page
                .as_ref()
                .map(|page| std::fs::read_to_string(page).unwrap()),
            page,
            new,
            all,
        }
    }

    /// How often the new files wait for a file at the page's recorded path that
    /// says no usable page, and how often one that declares the page is read
    /// in.
    static UNKNOWN_FILE_ENDS: (AtomicUsize, AtomicUsize) =
        (AtomicUsize::new(0), AtomicUsize::new(0));

    const OLD_LINES: [(&str, &str); 2] = [("p-a", "Buy milk"), ("p-b", "Call the dentist")];

    fn block_holds(v: &Vault, id: &str, line: &str) -> bool {
        let store = v.store.lock().unwrap();
        store
            .get(&EntityUri::block(id))
            .is_some_and(|block| block.content.trim() == line)
    }

    /// Each line that the page had is the text of its block, or in a conflict
    /// copy that a notice names.
    fn check_old_text_is_kept(v: &Vault) -> Result<(), TestCaseError> {
        let calls = v.disclosures.calls();
        let copies: Vec<&str> = calls
            .iter()
            .filter_map(|call| call.split_once(" overrules ")?.1.split_once(", kept in "))
            .map(|(_, copy)| copy)
            .collect();
        for (id, line) in OLD_LINES {
            let in_copy = copies
                .iter()
                .any(|copy| std::fs::read_to_string(copy).unwrap().contains(line));
            prop_assert!(
                block_holds(v, id, line) || in_copy,
                "{line:?} is not stored, and no notice names a copy with it: {copies:?}"
            );
        }
        Ok(())
    }

    fn unknown_file_ends() -> (usize, usize) {
        let (waited, read_in) = (
            UNKNOWN_FILE_ENDS.0.load(Ordering::Relaxed),
            UNKNOWN_FILE_ENDS.1.load(Ordering::Relaxed),
        );
        println!(
            "an unusable id at the page's place: the files waited {waited} times, \
             one was read in {read_in} times"
        );
        (waited, read_in)
    }

    /// The state of the store, the files and the notices that every read order
    /// must end in.
    fn check_end_state(
        case: &Case,
        v: &Vault,
        page_id: &EntityUri,
        files: &Files,
        outcomes: &Outcomes,
        notices: &[String],
        home: &Home,
    ) -> Result<(), TestCaseError> {
        let ingested = |path: &PathBuf| matches!(outcomes[path], Ok(IngestOutcome::Ingested));
        let copies: Vec<&PathBuf> = files
            .new
            .iter()
            .filter(|(.., text)| text.starts_with(&format!("#+ID: {PAGE}\n")))
            .map(|(path, ..)| path)
            .collect();
        // A new file with its own id makes a second page with the page's name,
        // so a name names no single page.
        let ambiguous = files.new.iter().any(|(_, id, _)| *id == NewId::Own);

        let claimants: Vec<&PathBuf> = match home {
            _ if ambiguous => files.page.iter().chain(copies.iter().copied()).collect(),
            Home::Declared => files.page.iter().chain(copies.iter().copied()).collect(),
            Home::File(home) => vec![home],
            Home::Nobody => vec![],
        };
        if let (Home::File(home), false) = (home, ambiguous) {
            let new = files.new.iter().any(|(path, ..)| path == home);
            prop_assert!(!new || ingested(home), "{} gets the page", home.display());
        }

        let other_page_there = matches!(
            case.page_file,
            PageFile::Exchanged | PageFile::Replaced | PageFile::ReplacedByAnUnknownPage
        );
        // No one can tell whose file it is, so it counts as the page's.
        let unknown_at_recorded_path = case.text == PageText::BadId
            && matches!(
                case.page_file,
                PageFile::Replaced | PageFile::ReplacedByAnUnknownPage
            )
            && case.row != Row::Lost;
        let mut waits_for_recorded_path = false;

        // Files that declare one page: which one wins is the read order's.
        let mut declaring = copies.clone();
        declaring.extend(files.page.iter().filter(|_| {
            case.declares && matches!(case.text, PageText::Unchanged | PageText::Edited)
        }));
        if !declaring.is_empty() {
            let homes = declaring.iter().filter(|path| ingested(path)).count();
            // A refused file that is the page's home, or still holds its
            // blocks, keeps every other file from taking the page.
            let refused = files.page.is_some()
                && !matches!(case.text, PageText::Unchanged | PageText::Edited);
            if (refused || unknown_at_recorded_path) && homes == 0 {
                waits_for_recorded_path = unknown_at_recorded_path;
                UNKNOWN_FILE_ENDS
                    .0
                    .fetch_add(usize::from(unknown_at_recorded_path), Ordering::Relaxed);
                for (id, line) in OLD_LINES {
                    prop_assert!(block_holds(v, id, line), "{id} keeps {line:?}");
                }
            } else {
                prop_assert_eq!(homes, 1, "one of {:?} is the page's file", declaring);
                if unknown_at_recorded_path {
                    UNKNOWN_FILE_ENDS.1.fetch_add(1, Ordering::Relaxed);
                    check_old_text_is_kept(v)?;
                }
            }
        }

        // While no one can tell which page the page's file declares, the file
        // at its recorded path has the best known claim.
        let readable = matches!(case.text, PageText::Unchanged | PageText::Edited);
        let undecided = *home == Home::Nobody && !ambiguous && readable;
        let mut named = match home {
            Home::Nobody => files.all.iter().collect(),
            Home::Declared | Home::File(_) => claimants.clone(),
        };
        if case.text == PageText::BadId
            && (!other_page_there || waits_for_recorded_path)
            && files.start.exists()
        {
            named.push(&files.start);
        }
        // Two new files of the page's name are in each other's way too.
        if case.text == PageText::BadId {
            named.extend(files.new.iter().map(|(path, ..)| path));
        }
        for (i, (path, id, text)) in files.new.iter().enumerate() {
            let line = new_line(i);
            if ingested(path) {
                prop_assert!(
                    stored(v, &line) || !text.contains(&line),
                    "{} was read in",
                    path.display()
                );
                prop_assert!(
                    *id != NewId::No || claimants == [path],
                    "{} took the page of {claimants:?}",
                    path.display()
                );
                continue;
            }
            prop_assert!(*id != NewId::Own, "{} has its own page", path.display());
            // A copy that an earlier start read in keeps its line stored.
            prop_assert!(
                *id == NewId::OfPage || !stored(v, &line),
                "{} was refused",
                path.display()
            );
            prop_assert_eq!(&std::fs::read_to_string(path).unwrap(), text);
            let refused = format!("refused {}: ", path.display());
            let notice = notices.iter().rev().find(|n| n.starts_with(&refused));
            prop_assert!(notice.is_some(), "no notice for {}", path.display());
            if notice.unwrap().contains("DUPLICATE DOCUMENT ID") {
                prop_assert!(
                    notice.unwrap().contains("text that is not in Holon"),
                    "the notice calls a file with a text of its own a copy: {}",
                    notice.unwrap()
                );
            }
            if undecided {
                check_choice_notice(case, notice.unwrap(), page_id, files)?;
            }
            if !ambiguous {
                prop_assert!(
                    named
                        .iter()
                        .any(|c| *c != path && notice.unwrap().contains(&*c.display().to_string())),
                    "the notice names none of {named:?}: {}",
                    notice.unwrap()
                );
            }
        }

        if let (Some(page), true) = (&files.page, copies.is_empty()) {
            let blocks: BTreeSet<String> = v.children.lock().unwrap()[page_id]
                .iter()
                .map(|id| id.id().to_string())
                .collect();
            let others = match home {
                Home::Nobody => true,
                Home::File(home) => home != page,
                Home::Declared => false,
            };
            // The page's own file has no id to tell the two pages apart by.
            let read_in = case.declares || ingested(page) || !(ambiguous || others);
            if others && !ambiguous {
                prop_assert!(!ingested(page), "{} and another file", page.display());
                prop_assert_eq!(
                    std::fs::read_to_string(page).ok(),
                    files.page_text.clone(),
                    "the bytes of the refused file"
                );
                if matches!(case.text, PageText::Unchanged | PageText::Edited) {
                    let refused = format!("refused {}: ", page.display());
                    let notice = notices.iter().rev().find(|n| n.starts_with(&refused));
                    prop_assert!(notice.is_some(), "no notice for {}", page.display());
                    if undecided {
                        check_choice_notice(case, notice.unwrap(), page_id, files)?;
                    }
                    prop_assert!(
                        named
                            .iter()
                            .any(|c| *c != page
                                && notice.unwrap().contains(&*c.display().to_string())),
                        "the notice names none of {named:?}: {}",
                        notice.unwrap()
                    );
                }
            }
            let mut expected = BTreeSet::from(["p-a".to_string(), "p-b".to_string()]);
            if case.text == PageText::Edited && (read_in || blocks.contains("p-c")) {
                expected.insert("p-c".to_string());
            }
            prop_assert_eq!(blocks, expected, "the blocks of the page");
            if case.text == PageText::Edited && read_in && !ambiguous {
                prop_assert!(stored(v, "Buy bread"), "the user's edit of the page's file");
            }
        }
        if *home == Home::Nobody && !ambiguous {
            let store = v.store.lock().unwrap();
            for id in ["p-a", "p-b"] {
                prop_assert!(store.contains_key(&EntityUri::block(id)), "{id} is kept");
            }
            check_no_more_files(files)?;
        }
        Ok(())
    }

    /// The user reads in the notice which files wait, for which page, and what
    /// ends the wait.
    fn check_choice_notice(
        case: &Case,
        notice: &str,
        page_id: &EntityUri,
        files: &Files,
    ) -> Result<(), TestCaseError> {
        let (_, reason) = notice.split_once(": ").unwrap();
        let waiting = files.page.iter().chain(files.new.iter().map(|(p, ..)| p));
        for path in waiting {
            prop_assert!(
                reason.contains(&path.display().to_string()),
                "{} is not in: {reason}",
                path.display()
            );
        }
        let id_line = format!("#+ID: {}", page_id.id());
        let title = format!("{:?}", case.title());
        for part in [title.as_str(), id_line.as_str(), "rename the others"] {
            prop_assert!(reason.contains(part), "{part} is not in: {reason}");
        }
        Ok(())
    }

    /// Holon made no file beside those of the user.
    fn check_no_more_files(files: &Files) -> Result<(), TestCaseError> {
        let dir = files.start.parent().unwrap();
        let mut there: Vec<PathBuf> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|e| e == "org"))
            .collect();
        there.sort();
        let of_user: Vec<PathBuf> = files
            .all
            .iter()
            .filter(|path| path.parent() == Some(dir))
            .cloned()
            .collect();
        prop_assert_eq!(there, of_user, "the files of the vault");
        Ok(())
    }

    const HOLON_EDIT: &str = "Edited in Holon";

    fn page_blocks(v: &Vault, page_id: &EntityUri) -> Vec<String> {
        let store = v.store.lock().unwrap();
        v.children.lock().unwrap()[page_id]
            .iter()
            .map(|id| store[id].content.clone())
            .collect()
    }

    fn change_store(v: &Vault, page_id: &EntityUri, edit: HolonEdit, text: &str) -> BlockDelta {
        let mut store = v.store.lock().unwrap();
        let mut children = v.children.lock().unwrap();
        let siblings = children.get_mut(page_id).expect("the page has blocks");
        let dentist = EntityUri::block("p-b");
        let id = match edit {
            HolonEdit::Nothing => unreachable!("no edit"),
            HolonEdit::DeleteBlock => {
                store.remove(&dentist).expect("the block is stored");
                siblings.retain(|id| *id != dentist);
                return BlockDelta::Remove(dentist);
            }
            // A copy of the page that got its own page can have the block.
            HolonEdit::ChangeLine if siblings.contains(&dentist) => dentist,
            HolonEdit::ChangeLine => EntityUri::block("p-a"),
            HolonEdit::AddBlock => {
                let id = EntityUri::block("p-d");
                let block = Block::new_text(id.clone(), page_id.clone(), text);
                store.insert(id.clone(), block);
                siblings.push(id.clone());
                id
            }
        };
        let block = store.get_mut(&id).expect("the block is stored");
        block.content = text.to_string();
        let at = siblings
            .iter()
            .position(|s| *s == id)
            .expect("the page still has one of its lines");
        BlockDelta::Upsert {
            block: block.clone(),
            prev: at.checked_sub(1).map(|prev| siblings[prev].clone()),
        }
    }

    /// A Holon edit of the page goes to `home`, and to no other file.
    async fn check_edit(
        controller: &mut FileSyncController,
        v: &Vault,
        page_id: &EntityUri,
        files: &Files,
        home: Option<&PathBuf>,
        edit: HolonEdit,
        line: &str,
    ) -> Result<(), TestCaseError> {
        if edit == HolonEdit::Nothing {
            return Ok(());
        }
        let delta = change_store(v, page_id, edit, line);
        let texts: HashMap<&PathBuf, String> = files
            .all
            .iter()
            .filter(|path| path.exists() && Some(*path) != home)
            .map(|path| (path, std::fs::read_to_string(path).unwrap()))
            .collect();
        controller
            .seed_holder_from_authority(page_id)
            .await
            .unwrap();
        let written = controller.on_block_changed(page_id, &delta).await;
        if let Some(home) = home {
            written.expect("the edit is written");
            prop_assert!(
                std::fs::read_to_string(home).unwrap().contains(line),
                "{} holds the edit",
                home.display()
            );
        }
        for (path, text) in texts {
            prop_assert_eq!(std::fs::read_to_string(path).unwrap(), text);
        }
        if home.is_none() {
            check_no_more_files(files)?;
        }
        Ok(())
    }

    /// The user says which file is the page's. Holon then reads it in the same
    /// session.
    async fn check_choice(
        case: &Case,
        controller: &mut FileSyncController,
        v: &Vault,
        page_id: &EntityUri,
        files: &Files,
    ) -> Result<(), TestCaseError> {
        let page = files.page.as_ref().expect("the page has a file");
        controller.poll_new_files().await.unwrap();
        let seen = v.disclosures.calls().len();
        let in_holon = page_blocks(v, page_id);
        let in_file = std::fs::read_to_string(page).unwrap();
        if case.choice == Choice::IdLine {
            std::fs::write(page, format!("#+ID: {}\n{in_file}", page_id.id())).unwrap();
            let read = controller.on_file_changed(page).await.unwrap();
            prop_assert_eq!(read, IngestOutcome::Ingested, "the file with the id line");
        } else {
            for (i, (path, ..)) in files.new.iter().enumerate() {
                let to = path.with_file_name(format!("Elsewhere {i}.org"));
                std::fs::rename(path, &to).unwrap();
                if case.choice == Choice::Rename {
                    controller.on_file_renamed(path, &to).await.unwrap();
                } else {
                    let _ = controller.on_file_changed(path).await.unwrap();
                    let _ = controller.on_file_changed(&to).await.unwrap();
                }
            }
        }
        controller.poll_new_files().await.unwrap();
        let dir = page.parent().unwrap();
        let mut copies: Vec<PathBuf> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        copies.retain(|path| holon_core::conflict_copy::is_conflict_copy(path));
        let copied: String = copies
            .iter()
            .map(|copy| std::fs::read_to_string(copy).unwrap())
            .collect();
        let now = std::fs::read_to_string(page).unwrap();
        let based = case.row != Row::Lost;
        for line in &in_holon {
            // The recorded base shows that the user changed this line.
            let replaced = based && case.text == PageText::Edited && line == "Buy milk";
            prop_assert!(
                replaced || stored(v, line) || now.contains(line) || copied.contains(line),
                "{line:?} of the page in Holon is neither stored nor in a file"
            );
        }
        let overruled: Vec<String> = v.disclosures.calls()[seen..]
            .iter()
            .filter(|call| call.contains(" overrules "))
            .cloned()
            .collect();
        // With a recorded base the two versions are merged.
        let unheld = !based && in_holon.iter().any(|line| !in_file.contains(line));
        prop_assert_eq!(copies.len(), usize::from(unheld), "copies: {:?}", copies);
        prop_assert_eq!(overruled.len(), usize::from(unheld), "{:?}", overruled);
        for notice in overruled {
            let about = notice.split(" overrules ").nth(1).unwrap();
            let (about, copy) = about.split_once(", kept in ").unwrap();
            prop_assert!(about.contains(case.title()), "{about} names the page");
            prop_assert_eq!(Path::new(copy), &copies[0]);
        }

        let mut lines = vec![match case.text {
            PageText::Edited => "Buy bread".to_string(),
            _ => "Buy milk".to_string(),
        }];
        let edited = matches!(
            case.while_waiting,
            HolonEdit::ChangeLine | HolonEdit::AddBlock
        );
        if edited && based {
            lines.push(HOLON_EDIT.to_string());
        }
        for (i, (path, _, text)) in files.new.iter().enumerate() {
            if case.choice == Choice::IdLine {
                prop_assert_eq!(&std::fs::read_to_string(path).unwrap(), text);
                prop_assert!(!stored(v, &new_line(i)), "{} waits", path.display());
            } else {
                lines.extend(Some(new_line(i)).filter(|line| text.contains(line)));
            }
        }
        for line in lines {
            prop_assert!(stored(v, &line), "{line:?} is stored after the choice");
        }
        // Without a recorded base Holon cannot know of the deletion.
        if case.while_waiting == HolonEdit::DeleteBlock && based {
            let blocks = page_blocks(v, page_id);
            let deleted = blocks.iter().filter(|line| *line == "Call the dentist");
            prop_assert_eq!(
                deleted.count(),
                usize::from(case.deleted_block_comes_back()),
                "how often the page has the deleted block: {:?}",
                blocks
            );
        }
        let title = v.docs.by_id.lock().unwrap()[page_id].title();
        prop_assert_eq!(title, case.title(), "the page keeps its title");
        prop_assert_eq!(rows_of(v, page_id), 1, "one row records the page");
        let edit = HolonEdit::ChangeLine;
        check_edit(
            controller,
            v,
            page_id,
            files,
            Some(page),
            edit,
            "Edited again",
        )
        .await
    }

    /// Whether the case came to the user's choice between files.
    async fn check(case: Case) -> Result<bool, TestCaseError> {
        let v = vault();
        assert_eq!(v.consolidator(), Consolidator::Store, "no history");
        v.forget(&EntityUri::block(DOC_ID));
        std::fs::remove_file(&v.path).unwrap();
        let root = v.path.parent().unwrap().to_path_buf();
        let dir = if case.in_folder {
            root.join("Area")
        } else {
            root
        };
        std::fs::create_dir_all(&dir).unwrap();
        let start = dir.join(PAGE_FILE);
        let other = dir.join(OTHER_FILE);
        std::fs::write(&start, page_text(case.declares, PageText::Unchanged)).unwrap();
        std::fs::write(
            &other,
            format!("#+ID: {OTHER_PAGE}\n* Other line\n{}", drawer("q-a")),
        )
        .unwrap();

        let aliases = case.aliases.then(|| Arc::new(MapAliasRegistrar::default()));
        let mut controller = with_aliases(v.restart(), &aliases);
        for (file, outcome) in boot(&mut controller, &[start.clone(), other.clone()]).await {
            assert_eq!(outcome.unwrap(), IngestOutcome::Ingested, "{file:?}");
        }
        let page_id = {
            let docs = v.docs.by_id.lock().unwrap();
            let page = docs.values().find(|b| b.title() == "My notes");
            page.expect("the page's title is its file's name")
                .id
                .clone()
        };

        let respelled = dir.join(RESPELLED_FILE);
        match case.respelled {
            Respelled::No => {}
            Respelled::WhileClosed => {
                std::fs::rename(&start, &respelled).unwrap();
                controller = restarted(&v, case.row, &aliases);
                let files = [respelled, other];
                for (file, outcome) in boot(&mut controller, &files).await {
                    assert_eq!(outcome.unwrap(), IngestOutcome::Ingested, "{file:?}");
                }
                if !case.keeps_old_rows {
                    drop_old_rows(&v, &files);
                }
            }
            Respelled::WhileRunning => {
                std::fs::rename(&start, &respelled).unwrap();
                controller
                    .on_file_renamed(&start, &respelled)
                    .await
                    .expect("the rename is followed");
            }
        }

        prop_assert_eq!(rows_of(&v, &page_id), 1, "one row records the page");
        let mut seen = v.disclosures.calls().len();
        let mut files = change_files(&case, &dir);
        let mut order: Vec<(u8, PathBuf)> = files
            .all
            .iter()
            .enumerate()
            .map(|(i, path)| (case.order[i], path.clone()))
            .collect();
        order.sort();
        let mut order: Vec<PathBuf> = order.into_iter().map(|(_, path)| path).collect();

        let mut home_at_first_start = match &files.page {
            Some(page) if !case.declares => Home::File(page.clone()),
            _ => Home::Declared,
        };
        let outcomes = if case.running {
            let mut outcomes = HashMap::new();
            read_files(&mut controller, &order, &mut outcomes).await;
            outcomes
        } else {
            {
                let mut rows = v.rows.lock().unwrap();
                match case.row {
                    Row::Recorded => {}
                    Row::EmptyHash => rows
                        .values_mut()
                        .filter(|row| row.document_id.as_ref() == Some(&page_id))
                        .for_each(|row| row.content_hash.clear()),
                    Row::Lost => rows.clear(),
                }
                let old_hash =
                    controller.projection_hash(&page_text(case.declares, PageText::Unchanged));
                if !case.declares && case.row == Row::Recorded {
                    // A vault that Holon could not write to records the text
                    // without an id.
                    let row = rows.get_mut(&row_key(&v, &files.start));
                    row.expect("the page's file has a row").content_hash = old_hash.clone();
                }
                if case.old_row != OldRow::Emptied {
                    let old_row = holon_filesystem::FileProjection {
                        content_hash: old_hash,
                        ..rows[&row_key(&v, &files.start)].clone()
                    };
                    rows.insert(row_key(&v, &start), old_row);
                }
            }
            home_at_first_start = expected_home(&v, &controller, &page_id, &files);
            controller = restarted(&v, case.row, &aliases);
            boot(&mut controller, &order).await
        };
        re_render(&mut controller).await;
        let notices = v.disclosures.calls()[seen..].to_vec();
        check_end_state(
            &case,
            &v,
            &page_id,
            &files,
            &outcomes,
            &notices,
            &home_at_first_start,
        )?;
        if !case.keeps_old_rows {
            drop_old_rows(&v, &order);
        }
        let row_at =
            |file: &Path| -> Option<_> { v.rows.lock().unwrap().get(&row_key(&v, file)).cloned() };
        let recorded = |row: &holon_filesystem::FileProjection| !row.content_hash.is_empty();
        let mut every_file_refused = false;
        if case.no_hash_and_page_file_refused() {
            match &home_at_first_start {
                Home::Nobody => every_file_refused = true,
                Home::File(refused) if *refused == files.start => every_file_refused = true,
                Home::File(new) => prop_assert!(
                    row_at(new).is_some_and(
                        |row| row.document_id.as_ref() == Some(&page_id) && recorded(&row)
                    ),
                    "{} has the page's row and a hash",
                    new.display()
                ),
                // The unreadable id can be the page's, so the file that
                // declares the page can wait.
                Home::Declared => every_file_refused = case.text == PageText::BadId,
            }
        }

        // The next start reads the files the other way round.
        order.reverse();
        for (path, _, text) in &mut files.new {
            *text = std::fs::read_to_string(path).unwrap();
        }
        files.page_text = files
            .page
            .as_ref()
            .map(|page| std::fs::read_to_string(page).unwrap());
        seen = v.disclosures.calls().len();
        let home = expected_home(&v, &controller, &page_id, &files);
        let no_hash = !v.rows.lock().unwrap().values().any(recorded);
        controller = if no_hash && every_file_refused {
            prop_assert_eq!(
                row_at(&files.start).and_then(|row| row.document_id),
                Some(page_id.clone()),
                "the row of {} still records the page",
                files.start.display()
            );
            for (new, ..) in &files.new {
                prop_assert!(row_at(new).is_none(), "{} has no row", new.display());
            }
            RESTARTS[1].fetch_add(1, Ordering::Relaxed);
            with_aliases(v.restart(), &aliases)
        } else {
            restarted(&v, case.row, &aliases)
        };
        let outcomes = boot(&mut controller, &order).await;
        re_render(&mut controller).await;
        let notices = v.disclosures.calls()[seen..].to_vec();
        check_end_state(&case, &v, &page_id, &files, &outcomes, &notices, &home)?;

        if files.page.is_some()
            && matches!(case.text, PageText::Unchanged | PageText::Edited)
            && case.new_files.iter().all(|id| *id == NewId::No)
        {
            let home = match &home {
                Home::Declared => files.page.as_ref(),
                Home::File(home) => Some(home),
                Home::Nobody => None,
            };
            let edit = match home {
                Some(_) => HolonEdit::ChangeLine,
                None => case.while_waiting,
            };
            check_edit(
                &mut controller,
                &v,
                &page_id,
                &files,
                home,
                edit,
                HOLON_EDIT,
            )
            .await?;
            if home.is_none() {
                if case.restart_while_waiting {
                    controller = restarted(&v, case.row, &aliases);
                    let outcomes = boot(&mut controller, &order).await;
                    for path in files.page.iter().chain(files.new.iter().map(|(p, ..)| p)) {
                        let waits = !matches!(outcomes[path], Ok(IngestOutcome::Ingested));
                        prop_assert!(waits, "{} still waits", path.display());
                    }
                }
                check_choice(&case, &mut controller, &v, &page_id, &files).await?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn renamed() -> Case {
        Case {
            in_folder: false,
            declares: true,
            respelled: Respelled::No,
            old_row: OldRow::Emptied,
            keeps_old_rows: false,
            page_file: PageFile::Renamed,
            text: PageText::Unchanged,
            row: Row::Recorded,
            running: false,
            aliases: true,
            new_files: vec![NewId::No],
            first_name: 0,
            order: vec![0, 1, 2, 3, 4, 5],
            choice: Choice::Rename,
            while_waiting: HolonEdit::ChangeLine,
            restart_while_waiting: false,
        }
    }

    fn fixed_cases() -> Vec<Case> {
        let spacing = Case {
            page_file: PageFile::Stays,
            ..renamed()
        };
        let named_only = Case {
            declares: false,
            ..spacing.clone()
        };
        let respelled = Case {
            respelled: Respelled::WhileClosed,
            keeps_old_rows: true,
            ..named_only.clone()
        };
        let renamed_in_holon = Case {
            respelled: Respelled::WhileRunning,
            ..respelled.clone()
        };
        let two_rows = Case {
            old_row: OldRow::Recorded,
            ..respelled.clone()
        };
        let nothing_recorded = Case {
            row: Row::Lost,
            ..named_only.clone()
        };
        vec![
            renamed(),
            // `My  notes.org` sorts before `My notes.org`.
            spacing.clone(),
            Case {
                order: vec![1, 0, 2, 3, 4, 5],
                ..spacing.clone()
            },
            // Only the page's file says it is the page's: it was moved, and
            // its text is refused.
            Case {
                text: PageText::Broken,
                ..renamed()
            },
            Case {
                text: PageText::BadId,
                ..renamed()
            },
            // Only the row says which file is the page's.
            named_only.clone(),
            respelled.clone(),
            Case {
                row: Row::EmptyHash,
                ..respelled.clone()
            },
            // A rename in a running session, and at once a new file under the
            // old name: read before the restart, or after it in both orders.
            renamed_in_holon.clone(),
            Case {
                order: vec![1, 0, 2, 3, 4, 5],
                ..renamed_in_holon.clone()
            },
            Case {
                running: true,
                ..renamed_in_holon.clone()
            },
            Case {
                text: PageText::Edited,
                ..renamed_in_holon
            },
            // Two rows record the page: that of its file, and that of the
            // file's old name, where the new file is. The page's file holds
            // its recorded bytes.
            two_rows.clone(),
            // Both files hold them.
            Case {
                old_row: OldRow::RecordedCopy,
                ..two_rows.clone()
            },
            Case {
                old_row: OldRow::RecordedCopy,
                while_waiting: HolonEdit::DeleteBlock,
                choice: Choice::DeleteAndCreate,
                ..two_rows.clone()
            },
            Case {
                old_row: OldRow::RecordedCopy,
                while_waiting: HolonEdit::DeleteBlock,
                choice: Choice::IdLine,
                ..two_rows.clone()
            },
            // A third file learns which of the two recorded files is the
            // page's.
            Case {
                text: PageText::Edited,
                old_row: OldRow::RecordedCopy,
                row: Row::EmptyHash,
                new_files: vec![NewId::No, NewId::No],
                order: vec![3, 2, 0, 1, 4, 5],
                ..two_rows.clone()
            },
            // None does.
            Case {
                text: PageText::Edited,
                ..two_rows.clone()
            },
            Case {
                text: PageText::Edited,
                choice: Choice::DeleteAndCreate,
                ..two_rows.clone()
            },
            Case {
                text: PageText::Edited,
                choice: Choice::IdLine,
                ..two_rows.clone()
            },
            Case {
                row: Row::EmptyHash,
                ..two_rows.clone()
            },
            // Only the copy of the old text does.
            Case {
                text: PageText::Edited,
                old_row: OldRow::RecordedCopy,
                ..two_rows.clone()
            },
            // Only it does, but the page's file tries to say which page it is
            // of.
            Case {
                text: PageText::BadId,
                old_row: OldRow::RecordedCopy,
                ..two_rows
            },
            // Nothing recorded: no file gets the page.
            nothing_recorded.clone(),
            Case {
                restart_while_waiting: true,
                ..nothing_recorded.clone()
            },
            Case {
                while_waiting: HolonEdit::AddBlock,
                ..nothing_recorded.clone()
            },
            Case {
                while_waiting: HolonEdit::Nothing,
                ..nothing_recorded.clone()
            },
            Case {
                new_files: vec![NewId::No, NewId::No],
                ..nothing_recorded.clone()
            },
            Case {
                choice: Choice::IdLine,
                ..nothing_recorded
            },
            Case {
                row: Row::Lost,
                ..respelled.clone()
            },
            // No file has the page's title as its name.
            Case {
                row: Row::Lost,
                first_name: 1,
                ..respelled.clone()
            },
            Case {
                row: Row::Lost,
                first_name: 1,
                aliases: false,
                ..respelled
            },
            // Nothing recorded, and the page's file is refused.
            Case {
                row: Row::Lost,
                text: PageText::Broken,
                ..named_only.clone()
            },
            Case {
                row: Row::Lost,
                text: PageText::BrokenAnew,
                ..named_only
            },
            // The row's file declares another page now.
            Case {
                page_file: PageFile::Exchanged,
                ..renamed()
            },
            // A file tries to say which page it is of, and no row tells.
            Case {
                page_file: PageFile::Replaced,
                text: PageText::BadId,
                row: Row::Lost,
                aliases: false,
                ..renamed()
            },
            Case {
                page_file: PageFile::Replaced,
                ..renamed()
            },
            Case {
                page_file: PageFile::Replaced,
                text: PageText::Broken,
                ..renamed()
            },
            Case {
                page_file: PageFile::ReplacedByAnUnknownPage,
                text: PageText::Broken,
                ..renamed()
            },
            // A file says no usable page at the recorded path, and a new file
            // declares the page.
            Case {
                page_file: PageFile::Replaced,
                text: PageText::BadId,
                aliases: false,
                new_files: vec![NewId::No, NewId::OfPage],
                first_name: 1,
                order: vec![0, 143, 0, 0, 0, 0],
                ..renamed()
            },
            Case {
                page_file: PageFile::ReplacedByAnUnknownPage,
                text: PageText::BadId,
                aliases: false,
                new_files: vec![NewId::No, NewId::OfPage],
                first_name: 1,
                order: vec![0, 143, 0, 0, 0, 0],
                ..renamed()
            },
            // The refused page file keeps the recorded path's old base alive.
            Case {
                text: PageText::Broken,
                row: Row::EmptyHash,
                aliases: false,
                new_files: vec![NewId::Own],
                ..renamed()
            },
            // Each file is refused, so no start records a hash.
            Case {
                page_file: PageFile::Replaced,
                text: PageText::Broken,
                row: Row::EmptyHash,
                aliases: false,
                new_files: vec![NewId::No, NewId::No],
                ..renamed()
            },
            Case {
                page_file: PageFile::Replaced,
                text: PageText::BadId,
                row: Row::EmptyHash,
                aliases: false,
                ..renamed()
            },
            Case {
                page_file: PageFile::Replaced,
                text: PageText::BadId,
                row: Row::EmptyHash,
                aliases: false,
                new_files: vec![NewId::OfPage],
                ..renamed()
            },
            // As the first, and the one new file takes the page.
            Case {
                page_file: PageFile::Replaced,
                text: PageText::Broken,
                row: Row::EmptyHash,
                aliases: false,
                ..renamed()
            },
            Case {
                page_file: PageFile::Deleted,
                new_files: vec![NewId::No, NewId::No],
                ..renamed()
            },
            Case {
                running: true,
                ..spacing
            },
        ]
    }

    #[tokio::test]
    async fn a_file_without_an_id_takes_no_claimed_page_fixed_cases() {
        let mut broken = Vec::new();
        for case in fixed_cases() {
            let case_text = format!("{case:?}");
            if let Err(e) = check(case).await {
                broken.push(format!("{case_text}\n    {e}"));
            }
        }
        assert!(broken.is_empty(), "{}", broken.join("\n"));
        let (waited, read_in) = unknown_file_ends();
        assert!(waited > 0 && read_in > 0, "both ends of an unusable id");
        let no_hash = RESTARTS[1].load(Ordering::Relaxed);
        println!("{no_hash} restarts had only the page's row, with an empty hash");
        assert!(no_hash > 0, "a restart with no recorded hash");
    }

    /// A state that few free draws reach.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Rare {
        /// No file is the page's: no row tells.
        NothingRecorded,
        /// No file is the page's: two rows tell.
        TwoRows,
        /// Nothing recorded, and the text of the page's file is refused.
        RefusedFile,
        /// Nothing recorded, and the one file with the page's name has an id
        /// that is refused.
        UnreadFile,
        /// The id in the page's file is refused, and a copy of its old text
        /// has a row of its own.
        UnreadRival,
    }

    fn case_strategy() -> impl Strategy<Value = Case> {
        let page_file = prop_oneof![
            3 => Just(PageFile::Stays),
            3 => Just(PageFile::Renamed),
            1 => Just(PageFile::MovedToFolder),
            1 => Just(PageFile::Exchanged),
            1 => Just(PageFile::Deleted),
            1 => Just(PageFile::Replaced),
            1 => Just(PageFile::ReplacedByAnUnknownPage),
        ];
        let text = prop_oneof![
            Just(PageText::Unchanged),
            Just(PageText::Edited),
            Just(PageText::Broken),
            Just(PageText::BrokenAnew),
            Just(PageText::BadId),
        ];
        let row = prop_oneof![Just(Row::Recorded), Just(Row::EmptyHash), Just(Row::Lost)];
        let new_id = prop_oneof![
            6 => Just(NewId::No),
            1 => Just(NewId::OfPage),
            1 => Just(NewId::Own),
        ];
        let respelled = prop_oneof![
            Just(Respelled::No),
            Just(Respelled::WhileClosed),
            Just(Respelled::WhileRunning),
        ];
        let old_row = prop_oneof![
            Just(OldRow::Emptied),
            Just(OldRow::Recorded),
            Just(OldRow::RecordedCopy),
        ];
        let rare = prop_oneof![
            8 => Just(None),
            1 => Just(Some(Rare::NothingRecorded)),
            1 => Just(Some(Rare::TwoRows)),
            1 => Just(Some(Rare::RefusedFile)),
            1 => Just(Some(Rare::UnreadFile)),
            1 => Just(Some(Rare::UnreadRival)),
        ];
        let choice = prop_oneof![
            Just(Choice::Rename),
            Just(Choice::DeleteAndCreate),
            Just(Choice::IdLine),
        ];
        let while_waiting = prop_oneof![
            Just(HolonEdit::Nothing),
            Just(HolonEdit::ChangeLine),
            Just(HolonEdit::AddBlock),
            Just(HolonEdit::DeleteBlock),
        ];
        (
            (
                any::<bool>(),
                any::<bool>(),
                any::<bool>(),
                any::<bool>(),
                any::<bool>(),
                choice,
            ),
            (respelled, old_row, rare, while_waiting, any::<bool>()),
            page_file,
            text,
            row,
            proptest::collection::vec(new_id, 1..=2),
            0..3usize,
            proptest::collection::vec(any::<u8>(), 6),
        )
            .prop_map(
                |(
                    (in_folder, declares, keeps_old_rows, running, aliases, choice),
                    (respelled, old_row, rare, while_waiting, restart_while_waiting),
                    page_file,
                    text,
                    row,
                    new_files,
                    first_name,
                    order,
                )| {
                    let (declares, running, aliases, keeps_old_rows) = match rare {
                        Some(Rare::RefusedFile) => (false, false, true, keeps_old_rows),
                        Some(Rare::UnreadRival) => (false, false, true, true),
                        _ => (declares, running, aliases, keeps_old_rows),
                    };
                    let (page_file, text, row, respelled, old_row) = match rare {
                        Some(Rare::RefusedFile) => (
                            PageFile::Stays,
                            PageText::BrokenAnew,
                            Row::Lost,
                            Respelled::No,
                            old_row,
                        ),
                        Some(Rare::UnreadFile) => (
                            PageFile::Replaced,
                            PageText::BadId,
                            Row::Lost,
                            respelled,
                            old_row,
                        ),
                        Some(Rare::UnreadRival) => (
                            PageFile::Stays,
                            PageText::BadId,
                            Row::Recorded,
                            Respelled::WhileClosed,
                            OldRow::RecordedCopy,
                        ),
                        _ => (page_file, text, row, respelled, old_row),
                    };
                    let free = !matches!(rare, Some(Rare::NothingRecorded | Rare::TwoRows));
                    let (declares, running) = (free && declares, free && running);
                    let page_file = if free { page_file } else { PageFile::Stays };
                    let text = match text {
                        PageText::Unchanged | PageText::Edited => text,
                        _ if free => text,
                        PageText::Broken => PageText::Unchanged,
                        PageText::BrokenAnew | PageText::BadId => PageText::Edited,
                    };
                    let page_file = match (page_file, text) {
                        (
                            PageFile::ReplacedByAnUnknownPage,
                            PageText::Unchanged | PageText::Edited,
                        ) => PageFile::Replaced,
                        (page_file, _) => page_file,
                    };
                    let row = match (rare, row) {
                        (Some(Rare::NothingRecorded), _) => Row::Lost,
                        (Some(Rare::TwoRows), Row::Lost) => Row::Recorded,
                        (_, row) => row,
                    };
                    let (respelled, old_row, first_name) = match rare {
                        Some(Rare::TwoRows) => (
                            match respelled {
                                Respelled::No => Respelled::WhileClosed,
                                respelled => respelled,
                            },
                            match old_row {
                                OldRow::Emptied => OldRow::Recorded,
                                old_row => old_row,
                            },
                            0,
                        ),
                        _ => (respelled, old_row, first_name),
                    };
                    // A file that moved without an id is a new file.
                    let declares = declares || page_file != PageFile::Stays;
                    let respelled = match page_file {
                        PageFile::Stays => respelled,
                        _ => Respelled::No,
                    };
                    let running = running && page_file == PageFile::Stays;
                    // The running session has one row for the page, and rows
                    // are lost together.
                    let old_row = match old_row {
                        _ if respelled == Respelled::No || running || row == Row::Lost => {
                            OldRow::Emptied
                        }
                        // A copy of a text with the page's id declares it.
                        OldRow::RecordedCopy if declares => OldRow::Recorded,
                        old_row => old_row,
                    };
                    let copies = |id| match id {
                        // Two rows: a copy of the old text has no id.
                        _ if !free || old_row == OldRow::RecordedCopy => NewId::No,
                        NewId::OfPage if !declares => NewId::Own,
                        id => id,
                    };
                    let new_files = new_files.into_iter().map(copies).collect();
                    Case {
                        in_folder,
                        declares,
                        respelled,
                        old_row,
                        keeps_old_rows,
                        page_file,
                        text,
                        row,
                        // A page that Holon sees renamed takes its file's new
                        // name, and then nothing shares its name.
                        running,
                        aliases,
                        new_files,
                        first_name,
                        order,
                        choice,
                        while_waiting,
                        restart_while_waiting,
                    }
                },
            )
    }

    #[test]
    fn a_file_without_an_id_takes_no_claimed_page() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (lost, two_rows, left_out) = (Cell::new(0), Cell::new(0), Cell::new(0));
        let mut runner = TestRunner::new(ProptestConfig {
            cases: 200,
            failure_persistence: None,
            ..ProptestConfig::default()
        });
        runner
            .run(&case_strategy(), |case| {
                let (row, old_row) = (case.row, case.old_row);
                let comes_back = case.deleted_block_comes_back();
                if rt.block_on(check(case))? {
                    let lost_row = usize::from(row == Row::Lost);
                    lost.set(lost.get() + lost_row);
                    two_rows.set(two_rows.get() + usize::from(old_row != OldRow::Emptied));
                    left_out.set(left_out.get() + usize::from(comes_back));
                }
                Ok(())
            })
            .unwrap_or_else(|e| panic!("{e}"));
        println!(
            "the user chose between files: {} cases with no row, {} with two rows; \
             in {} of them a deleted block came back",
            lost.get(),
            two_rows.get(),
            left_out.get()
        );
        let [loaded, empty_hash, exempt] =
            [0, 1, 2].map(|kind| RESTARTS[kind].load(Ordering::Relaxed));
        println!(
            "{loaded} restarts had rows to load, {empty_hash} had only the page's row with an empty hash, \
             {exempt} are of cases that lost them"
        );
        assert!(loaded > 0, "no restart had rows to load");
        unknown_file_ends();
        assert!(
            lost.get() > 0 && two_rows.get() > 0,
            "the run reached neither choice or only one: no row {}, two rows {}",
            lost.get(),
            two_rows.get()
        );
    }
    /// When a file with the page's id that Holon can read is first read.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Readable {
        Never,
        BeforeTheRefused,
        AfterTheRefused,
        /// After the scan, before the pages without a file get one.
        AfterTheScan,
        Later,
    }

    /// The page's file got another name while Holon was closed, and Holon
    /// refuses it, as it does a copy of it. A Holon edit goes to the file that
    /// reads, waits for the one refused file, or makes the page's file when
    /// two refused files declare the page.
    async fn check_refused_home(
        refused: usize,
        readable: Readable,
        aliases: bool,
    ) -> Result<(), TestCaseError> {
        let v = vault();
        v.forget(&EntityUri::block(DOC_ID));
        std::fs::remove_file(&v.path).unwrap();
        let dir = v.path.parent().unwrap().to_path_buf();
        let start = dir.join(PAGE_FILE);
        std::fs::write(&start, page_text(true, PageText::Unchanged)).unwrap();
        let aliases = aliases.then(|| Arc::new(MapAliasRegistrar::default()));
        let mut controller = with_aliases(v.restart(), &aliases);
        for (file, outcome) in boot(&mut controller, std::slice::from_ref(&start)).await {
            assert_eq!(outcome.unwrap(), IngestOutcome::Ingested, "{file:?}");
        }
        let page = EntityUri::block(PAGE);
        // The double keeps the page's own block out of the store.
        let block = v.docs.by_id.lock().unwrap()[&page].clone();
        v.put(block);

        std::fs::remove_file(&start).unwrap();
        let bad = page_text(true, PageText::Broken);
        let refused: Vec<PathBuf> = ["Page.org", "Page copy.org"][..refused]
            .iter()
            .map(|name| dir.join(name))
            .collect();
        for file in &refused {
            std::fs::write(file, &bad).unwrap();
        }
        let good = dir.join("Good page.org");
        let write_good = || std::fs::write(&good, page_text(true, PageText::Edited)).unwrap();
        let mut order = refused.clone();
        match readable {
            Readable::BeforeTheRefused => order.insert(0, good.clone()),
            Readable::AfterTheRefused => order.push(good.clone()),
            Readable::Never | Readable::AfterTheScan | Readable::Later => {}
        }
        if order.contains(&good) {
            write_good();
        }
        drop_old_rows(&v, &order);
        let seen = v.disclosures.calls().len();
        controller = with_aliases(v.restart(), &aliases);
        let mut outcomes = boot(&mut controller, &order).await;
        if readable == Readable::AfterTheScan {
            write_good();
            read_files(&mut controller, std::slice::from_ref(&good), &mut outcomes).await;
        }
        controller.materialize_missing_page_files().await.unwrap();
        if readable == Readable::Later {
            write_good();
            read_files(&mut controller, std::slice::from_ref(&good), &mut outcomes).await;
        }
        for file in &refused {
            prop_assert!(
                !matches!(outcomes[file], Ok(IngestOutcome::Ingested)),
                "premise: {} is refused",
                file.display()
            );
        }
        let notices = v.disclosures.calls()[seen..].to_vec();

        let line = "Edited in Holon";
        let delta = change_store(&v, &page, HolonEdit::ChangeLine, line);
        controller.seed_holder_from_authority(&page).await.unwrap();
        controller.on_block_changed(&page, &delta).await.unwrap();

        let the_home_is_refused =
            refused.len() == 1 && matches!(readable, Readable::Never | Readable::Later);
        let holds_edit =
            |file: &PathBuf| std::fs::read_to_string(file).is_ok_and(|text| text.contains(line));
        prop_assert!(stored(&v, line), "the edit is stored");
        for file in &refused {
            prop_assert_eq!(&std::fs::read_to_string(file).unwrap(), &bad);
            let name = file.display().to_string();
            prop_assert!(
                notices.iter().any(|n| n.contains(&name)),
                "{name}: {notices:?}"
            );
        }
        let reads = outcomes
            .get(&good)
            .is_some_and(|outcome| matches!(outcome, Ok(IngestOutcome::Ingested)));
        prop_assert_eq!(reads, readable != Readable::Never && !the_home_is_refused);
        prop_assert_eq!(holds_edit(&good), reads, "the edit in the file that reads");
        let makes_a_file = !reads && !the_home_is_refused;
        prop_assert_eq!(start.exists(), makes_a_file, "a second file of the page");
        prop_assert_eq!(holds_edit(&start), makes_a_file);
        Ok(())
    }

    /// Not a random draw: the loops are the whole input space.
    #[tokio::test]
    async fn a_page_without_a_file_gets_the_one_refused_file_that_declares_it() {
        let mut broken = Vec::new();
        for refused in [1, 2] {
            for readable in [
                Readable::Never,
                Readable::BeforeTheRefused,
                Readable::AfterTheRefused,
                Readable::AfterTheScan,
                Readable::Later,
            ] {
                for aliases in [false, true] {
                    if let Err(e) = check_refused_home(refused, readable, aliases).await {
                        broken.push(format!("{refused} {readable:?} aliases {aliases}: {e}"));
                    }
                }
            }
        }
        assert!(broken.is_empty(), "{}", broken.join("\n"));
    }
}
