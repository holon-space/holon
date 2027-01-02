//! Loro-based block storage using LoroTree for hierarchical structure.
//!
//! All block data is stored in a single LoroTree within one LoroDoc.
//! Each tree node's `get_meta()` LoroMap holds content (nested LoroText),
//! properties (JSON string), and metadata (timestamps, is_document, name).
//!
//! Each node carries a stable `id` (UUID) in its metadata that serves as the
//! block's business identity. This ID is assigned at creation, replicates via
//! CRDT, and is used as the SQL primary key — ensuring all peers share the
//! same block identity.

use std::collections::HashMap;
use std::collections::HashSet;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;

use anyhow::Context as _;
use async_trait::async_trait;
use holon_api::ApiError;
use holon_api::Block;
use holon_api::BlockContent;
use holon_api::Change;
use holon_api::ChangeOrigin;
use holon_api::ContentType;
use holon_api::EntityUri;
use holon_api::SourceBlock;
use holon_api::StreamPosition;
use holon_api::Value;
use holon_api::block_mutation::BlockMutation;
use holon_api::block_mutation::BlockTreeView;
use holon_api::repository::CoreOperations;
use holon_api::repository::Lifecycle;
use holon_api::repository::NewBlock;
use holon_api::repository::P2POperations;
use holon_api::streaming::ChangeNotifications;
use holon_api::streaming::ChangeSubscribers;
use holon_core::consolidator::Seen;
use holon_core::consolidator::Version;
use tokio::sync::mpsc;
use tokio_stream::Stream;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

use crate::LoroDocument;
use crate::event_ring::DEFAULT_EVENT_RING_CAPACITY;
use crate::event_ring::EventRing;
use crate::event_ring::deliver_to_subscribers;
use crate::settled_read::LiveNode;
use crate::settled_read::classify;
use crate::settled_read::get_node_parent;
use crate::settled_read::read_stable_id;
use crate::settled_read::scan_live_tree;
use crate::settled_read::warn_half_born;
use crate::shared_tree::SharedTreeStore;
use crate::shared_tree::is_mount_node;
use crate::shared_tree::read_mount_info;
use crate::shared_tree::scan_mount_info;
use crate::tree_watch::Drained;
use crate::tree_watch::TreeWatch;
use crate::write_origin::WriteOrigin;

// Field name constants
pub const CONTENT_TYPE: &str = "content_type";
pub const CONTENT_RAW: &str = "content_raw";
pub const SOURCE_LANGUAGE: &str = "source_language";
pub const SOURCE_CODE: &str = "source_code";
const SOURCE_NAME: &str = "source_name";
const SOURCE_HEADER_ARGS: &str = "source_header_args";
/// Legacy single-blob property storage: one `LoroMap` key holding the whole
/// property map as one opaque JSON string. Read-only now (read when migrating a
/// pre-H3 block) — blob-level LWW meant two peers setting *different*
/// properties clobbered each other (H3). Superseded by [`PROPERTIES_MAP`].
const PROPERTIES: &str = "properties";
/// H3: properties stored as a nested `LoroMap`, one key per property. A
/// `LoroMap` resolves conflicts per key, so concurrent edits to *different*
/// properties (e.g. `TODO` vs `PRIORITY`) merge instead of one peer's blob
/// winning. Each value is its `serde_json::Value` JSON-encoded into a string.
pub(crate) const PROPERTIES_MAP: &str = "properties_map";
/// Stable block identity — a UUID assigned at creation that travels with the
/// CRDT node across peers. Used as the SQL primary key.
pub const STABLE_ID: &str = "id";
pub const TREE_NAME: &str = "blocks";
/// Key in tree node metadata for a foreign-system block identifier (e.g.
/// the SQL/Turso UUID). Used to round-trip external IDs across sync.
pub const EXTERNAL_ID: &str = "external_id";

/// Inverse of [`mark_to_loro_value`]: reconstruct an `InlineMark` from the
/// `(key, value)` pair stored in a Peritext mark. Returns `None` if the key
/// is unknown or the value shape doesn't match (defensive against external
/// data, but unknown keys are dropped silently — they came from a peer
/// running a newer version).
pub fn mark_from_loro_value(key: &str, value: &loro::LoroValue) -> Option<holon_api::InlineMark> {
    use holon_api::EntityRef;
    use holon_api::InlineMark;
    match key {
        "bold" => Some(InlineMark::Bold),
        "italic" => Some(InlineMark::Italic),
        "code" => Some(InlineMark::Code),
        "verbatim" => Some(InlineMark::Verbatim),
        "strike" => Some(InlineMark::Strike),
        "underline" => Some(InlineMark::Underline),
        "sub" => Some(InlineMark::Sub),
        "super" => Some(InlineMark::Super),
        "link" => {
            let map = match value {
                loro::LoroValue::Map(m) => m,
                _ => return None,
            };
            let label = map
                .get("label")
                .and_then(|v| match v {
                    loro::LoroValue::String(s) => Some(s.to_string()),
                    _ => None,
                })
                .unwrap_or_default();
            let kind = map.get("type").and_then(|v| match v {
                loro::LoroValue::String(s) => Some(s.to_string()),
                _ => None,
            })?;
            let target = match kind.as_str() {
                "external" => {
                    let url = map.get("url").and_then(|v| match v {
                        loro::LoroValue::String(s) => Some(s.to_string()),
                        _ => None,
                    })?;
                    EntityRef::External { url }
                }
                // `internal` and `unknown_scheme` are the two pre-merge
                // spellings of a scheme-shaped target (they differed only in
                // whether the scheme was registered at ingest, which is no
                // longer persisted); their payload key differed too.
                // `internal` (key `id`) and `unknown_scheme` (key `uri`) are
                // the two pre-merge spellings. The target is stored verbatim,
                // never parsed here: `unknown_scheme` also held wiki paths that
                // are not valid URIs, and coercing those would silently rewrite
                // authored link text.
                "scheme" | "internal" | "unknown_scheme" => {
                    let stored = map
                        .get("raw")
                        .or_else(|| map.get("uri"))
                        .or_else(|| map.get("id"));
                    let raw = stored.and_then(|v| match v {
                        loro::LoroValue::String(s) => Some(s.to_string()),
                        _ => None,
                    })?;
                    EntityRef::Scheme { raw }
                }
                "name" => {
                    let name = map.get("name").and_then(|v| match v {
                        loro::LoroValue::String(s) => Some(s.to_string()),
                        _ => None,
                    })?;
                    EntityRef::Name { name }
                }
                _ => return None,
            };
            Some(InlineMark::Link { target, label })
        }
        _ => None,
    }
}

/// Read the Peritext marks from a `LoroText` and reconstruct the
/// `Vec<MarkSpan>` projection in Unicode-scalar offsets.
///
/// Walks `text.to_delta()` (Quill-shaped insert ops with optional attribute
/// maps) and emits one `MarkSpan` per (key, value) attribute run. Adjacent
/// inserts that share an attribute are coalesced into a single span.
pub fn read_marks_from_text(text: &loro::LoroText) -> Vec<holon_api::MarkSpan> {
    use holon_api::MarkSpan;
    let delta = text.to_delta();
    let mut marks: Vec<MarkSpan> = Vec::new();
    // active: key → (start_char, value) — open mark runs.
    let mut active: std::collections::HashMap<String, (usize, loro::LoroValue)> =
        std::collections::HashMap::new();
    let mut char_pos: usize = 0;

    for op in delta {
        let loro::TextDelta::Insert { insert, attributes } = op else {
            continue;
        };
        let attrs: std::collections::HashMap<String, loro::LoroValue> = attributes
            .map(|m| m.into_iter().collect())
            .unwrap_or_default();

        // Close marks that are absent in `attrs` or have a different value.
        let to_close: Vec<String> = active
            .iter()
            .filter(|(k, (_, v))| match attrs.get(*k) {
                Some(new_v) => v != new_v,
                None => true,
            })
            .map(|(k, _)| k.clone())
            .collect();
        for key in to_close {
            let (start, value) = active.remove(&key).expect("key was just listed");
            if let Some(mark) = mark_from_loro_value(&key, &value) {
                marks.push(MarkSpan::new(start, char_pos, mark));
            }
        }

        // Open new marks for keys not yet active.
        for (k, v) in &attrs {
            active
                .entry(k.clone())
                .or_insert_with(|| (char_pos, v.clone()));
        }

        char_pos += insert.chars().count();
    }

    // Close any marks still open at end.
    for (key, (start, value)) in active {
        if let Some(mark) = mark_from_loro_value(&key, &value) {
            marks.push(MarkSpan::new(start, char_pos, mark));
        }
    }

    // Overlapping runs close in `HashMap` iteration order; canonicalize so the
    // result compares equal to the SQL-stored mark set for the same block.
    holon_api::canonicalize_marks(&mut marks);
    marks
}

/// Make `marks` the marks of `text`, with an op only for each range whose mark
/// differs: an op over an unchanged range would win over a concurrent change
/// of that mark.
pub fn set_marks(text: &loro::LoroText, marks: &[holon_api::MarkSpan]) -> anyhow::Result<()> {
    let len = text.len_unicode();
    let current = read_marks_from_text(text);
    for key in holon_api::InlineMark::all_loro_keys() {
        let per_char =
            |spans: &[holon_api::MarkSpan]| -> anyhow::Result<Vec<Option<holon_api::InlineMark>>> {
                let mut row = vec![None; len];
                for span in spans.iter().filter(|span| span.mark.loro_key() == *key) {
                    row.get_mut(span.start..span.end)
                        .with_context(|| {
                            format!("{span:?} reaches past the {len} chars of the text")
                        })?
                        .fill(Some(span.mark.clone()));
                }
                Ok(row)
            };
        let (now, want) = (per_char(&current)?, per_char(marks)?);
        let mut at = 0;
        while at < len {
            let end = (at..len)
                .find(|i| (&now[*i], &want[*i]) != (&now[at], &want[at]))
                .unwrap_or(len);
            if now[at] != want[at] {
                match &want[at] {
                    Some(mark) => text.mark(at..end, key, mark_to_loro_value(mark)),
                    None => text.unmark(at..end, key),
                }
                .map_err(|e| anyhow::anyhow!("set mark {key} on {at}..{end}: {e:?}"))?;
            }
            at = end;
        }
    }
    Ok(())
}

/// Convert an `InlineMark` to the `LoroValue` we store in the Peritext mark.
///
/// For boolean marks (Bold/Italic/.../Sub/Super) the value is `true` — Loro
/// requires *some* value, and `true` is the canonical "this mark is present"
/// payload across the spike and the Loro test fixtures. For `Link`, the value
/// is a `LoroValue::Map` carrying
/// `{ "type": "external"|"scheme"|"name", "url"|"raw"|"name": ..., "label": ...
/// }` so the render layer can reconstruct the full `EntityRef`+label without
/// going back to `Block.marks`. The reader also accepts the two pre-merge
/// spellings of `scheme` (`internal` with an `id` key, `unknown_scheme` with a
/// `uri` key); nothing writes them any more.
pub fn mark_to_loro_value(mark: &holon_api::InlineMark) -> loro::LoroValue {
    use holon_api::EntityRef;
    use holon_api::InlineMark;
    match mark {
        InlineMark::Bold
        | InlineMark::Italic
        | InlineMark::Code
        | InlineMark::Verbatim
        | InlineMark::Strike
        | InlineMark::Underline
        | InlineMark::Sub
        | InlineMark::Super => loro::LoroValue::Bool(true),
        InlineMark::Link { target, label } => {
            let mut map = std::collections::HashMap::new();
            map.insert("label".to_string(), loro::LoroValue::from(label.as_str()));
            match target {
                EntityRef::External { url } => {
                    map.insert("type".to_string(), loro::LoroValue::from("external"));
                    map.insert("url".to_string(), loro::LoroValue::from(url.as_str()));
                }
                EntityRef::Scheme { raw } => {
                    map.insert("type".to_string(), loro::LoroValue::from("scheme"));
                    map.insert("raw".to_string(), loro::LoroValue::from(raw.as_str()));
                }
                EntityRef::Name { name } => {
                    map.insert("type".to_string(), loro::LoroValue::from("name"));
                    map.insert("name".to_string(), loro::LoroValue::from(name.as_str()));
                }
            }
            loro::LoroValue::from(map)
        }
    }
}

/// The only constructor of a `LoroDoc` that may receive inline marks: a
/// fresh doc with Holon's per-mark `ExpandType` policy installed.
///
/// Loro keeps the style config per doc instance, not in its snapshot or
/// updates, and latches the first config it gets (Phase 0.1 spike S3,
/// `crates/holon/examples/loro_marks_spike.rs`). So every doc that will
/// receive marks, a snapshot-loaded one included, comes from here before any
/// import or `LoroText` exists.
///
/// Policy (per `holon_api::InlineMark::expand_after`):
/// - `bold/italic/code/strike/underline/sub/super` → `ExpandType::After`
///   (typing at the trailing edge inherits the mark)
/// - `link/verbatim` → `ExpandType::None` (typing at the boundary escapes)
pub fn styled_loro_doc() -> loro::LoroDoc {
    use holon_api::InlineMark;
    use loro::ExpandType;
    use loro::StyleConfig;
    use loro::StyleConfigMap;

    let mut cfg = StyleConfigMap::new();
    for key in InlineMark::all_loro_keys() {
        let expand = if InlineMark::expand_after(key) {
            ExpandType::After
        } else {
            ExpandType::None
        };
        cfg.insert((*key).into(), StyleConfig { expand });
    }
    let doc = loro::LoroDoc::new();
    doc.config_text_style(cfg);
    doc
}

/// Helper trait for extracting typed values from Loro maps.
pub trait LoroMapExt {
    fn get_typed<T, F>(&self, key: &str, f: F) -> Option<T>
    where
        F: FnOnce(&loro::LoroValue) -> Option<T>;
}

impl LoroMapExt for loro::LoroMap {
    fn get_typed<T, F>(&self, key: &str, f: F) -> Option<T>
    where
        F: FnOnce(&loro::LoroValue) -> Option<T>,
    {
        self.get(key).and_then(|v| match v {
            loro::ValueOrContainer::Value(val) => f(&val),
            _ => None,
        })
    }
}

// -- TreeID <-> EntityUri conversion --

fn tree_id_to_uri(tid: loro::TreeID) -> EntityUri {
    EntityUri::block_from_tree_id(tid.peer, tid.counter)
}

fn uri_to_tree_id(uri: &EntityUri) -> Option<loro::TreeID> {
    let (peer, counter) = uri.to_tree_id_parts()?;
    Some(loro::TreeID::new(peer, counter))
}

fn str_to_tree_id(s: &str) -> Option<loro::TreeID> {
    // ALLOW(entity_uri_from_raw): str_to_tree_id(&str) backend string-id
    // resolve surface
    let uri = EntityUri::from_raw(s);
    uri_to_tree_id(&uri)
}

// -- Reading block data from tree node metadata --

fn read_text_content(meta: &loro::LoroMap) -> String {
    match meta.get(CONTENT_RAW) {
        Some(loro::ValueOrContainer::Container(loro::Container::Text(text))) => text.to_string(),
        Some(loro::ValueOrContainer::Value(val)) => {
            val.as_string().map(|s| s.to_string()).unwrap_or_default()
        }
        _ => String::new(),
    }
}

/// Read marks from the `CONTENT_RAW` LoroText. Returns `Some(empty)` when
/// the text container exists but carries no marks (rich block with no active
/// marks); returns `None` when there's no LoroText container at all (legacy
/// plain block — preserves today's behavior). The discriminator at higher
/// layers is "marks IS NOT NULL" not "marks is non-empty".
fn read_text_marks(meta: &loro::LoroMap) -> Option<Vec<holon_api::MarkSpan>> {
    match meta.get(CONTENT_RAW) {
        Some(loro::ValueOrContainer::Container(loro::Container::Text(text))) => {
            let marks = read_marks_from_text(&text);
            if marks.is_empty() { None } else { Some(marks) }
        }
        _ => None,
    }
}

fn read_source_code(meta: &loro::LoroMap) -> String {
    match meta.get(SOURCE_CODE) {
        Some(loro::ValueOrContainer::Container(loro::Container::Text(text))) => text.to_string(),
        Some(loro::ValueOrContainer::Value(val)) => {
            val.as_string().map(|s| s.to_string()).unwrap_or_default()
        }
        _ => String::new(),
    }
}

fn read_content_from_meta(meta: &loro::LoroMap) -> BlockContent {
    let content_type = meta.get_typed(CONTENT_TYPE, |val| val.as_string().map(|s| s.to_string()));

    match content_type.as_deref() {
        Some("source") => {
            let language = meta.get_typed(SOURCE_LANGUAGE, |val| {
                val.as_string().map(|s| s.to_string())
            });
            let source = read_source_code(meta);
            let name = meta.get_typed(SOURCE_NAME, |val| val.as_string().map(|s| s.to_string()));
            let header_args: HashMap<String, Value> = match meta
                .get_typed(SOURCE_HEADER_ARGS, |val| {
                    val.as_string().map(|s| s.to_string())
                }) {
                Some(json) => serde_json::from_str(&json).unwrap_or_else(|e| {
                    panic!("Corrupt header_args JSON in Loro tree: {json:?}: {e}")
                }),
                None => HashMap::new(),
            };

            BlockContent::Source(SourceBlock {
                language,
                source,
                name,
                header_args,
            })
        }
        Some("image") => {
            let path = read_text_content(meta);
            BlockContent::Image { path }
        }
        Some("text") | None => {
            let raw = read_text_content(meta);
            match read_text_marks(meta) {
                Some(marks) => BlockContent::RichText { text: raw, marks },
                None => BlockContent::Text { raw },
            }
        }
        Some(unknown) => panic!("Unknown content_type in Loro tree: {unknown:?}"),
    }
}

fn read_properties_from_meta(meta: &loro::LoroMap) -> HashMap<String, Value> {
    // Prefer the nested per-property map (H3). A pre-H3 block that hasn't been
    // rewritten yet still carries the legacy single-blob string; read that
    // until the next write migrates it (writes delete the legacy key —
    // self-healing).
    let mut props: HashMap<String, Value> = match meta.get(PROPERTIES_MAP) {
        Some(loro::ValueOrContainer::Container(loro::Container::Map(map))) => {
            decode_properties_map(&map)
        }
        _ => match meta.get_typed(PROPERTIES, |val| val.as_string().map(|s| s.to_string())) {
            Some(json) => serde_json::from_str(&json)
                .unwrap_or_else(|e| panic!("Corrupt properties JSON in Loro tree: {json:?}: {e}")),
            None => HashMap::new(),
        },
    };
    // Edge-typed fields (`tags`, `requires`) are stored in dedicated meta keys
    // and typed `Block` slots — never in the generic PROPERTIES blob. Strip any
    // that leaked in (legacy pollution from an older build that flattened
    // `requires` into PROPERTIES, e.g. as the debug string `"Array([])"`).
    // Stripping here — the single PROPERTIES read boundary — keeps them out of
    // params (avoids the `SqlOperationProvider` edge-partition panic) AND
    // self-heals storage: the read-merge-write update paths re-persist without
    // the stray keys.
    //
    // Same treatment for the first-class block COLUMNS (`created_at`,
    // `updated_at`, …): each is a typed `Block` field read from its own
    // top-level meta key (`created_at`/`updated_at` via `get_typed` below;
    // `id`/`content`/`parent`/`sort_key` via their own readers), and the SQL
    // sink stores each in its own column — NEVER in the `properties` JSON blob.
    // But org ingest lifts drawer keys (`:UPDATED_AT:`, `:CREATED_AT:`, …) into
    // `block.properties`, which then land in the Loro PROPERTIES_MAP. Left in,
    // the Loro-read block's `properties` carries e.g. `{"updated_at": …}` while
    // the SQL-read block's is `{}` — so `blocks_differ` fires spuriously, yet
    // `block_diff_params` can't represent the change (`updated_at` collides
    // with the always-emitted bookkeeping `updated_at` via `or_insert`),
    // producing a bookkeeping-only update that decodes to zero typed ops and
    // trips the consolidator's `agrees_with_ops` divergence. Stripping here
    // makes Loro's `properties` agree with SQL's by construction (see
    // `RESERVED_PROPERTY_KEYS` below).
    //
    // Edge-typed fields (junction tables, not raw columns) get the same
    // treatment for the same reason — they leak in as `Array([])` and, being
    // absent from the SQL `properties` blob, trip the identical divergence.
    for field in holon_api::EdgeField::ALL {
        props.remove(field.column());
    }
    for key in RESERVED_PROPERTY_KEYS {
        props.remove(*key);
    }
    props
}

/// Block field names that must never appear in the generic `properties` map:
/// fields with their own Loro home, derived or storage-internal names, and the
/// legacy `completed` key older docs hold. Edge fields are stripped separately
/// above.
///
/// `collapsed`, `widget_only` and `block_type` are EXCLUDED: they are stored in
/// the Loro properties map (a `set_field` scalar), and `read_block_from_tree`
/// lifts them out of `properties` into their typed slots.
const RESERVED_PROPERTY_KEYS: &[&str] = &[
    "id",
    "parent_id",
    "depth",
    "sort_key",
    "content",
    "content_type",
    "source_language",
    "source_name",
    "marks",
    holon_api::schema::block::LEGACY_COMPLETED,
    "created_at",
    "updated_at",
    "_change_origin",
];

/// Build an EntityUri from a node's stable ID metadata.
/// Panics if the node has no STABLE_ID — all nodes must have one.
fn block_uri_from_meta(meta: &loro::LoroMap, node: loro::TreeID) -> EntityUri {
    let stable_id = read_stable_id(meta)
        .unwrap_or_else(|| panic!("Node {:?} missing STABLE_ID metadata", node));
    EntityUri::block(&stable_id)
}

/// [`read_block_from_tree`] for a node whose parent lives in ANOTHER doc: a
/// shared subtree's root is grafted under the mount's parent in the personal
/// tree, so its parent uri cannot be read from the shared tree it belongs to.
fn read_block_from_tree_with_parent(
    tree: &loro::LoroTree,
    node: loro::TreeID,
    parent_id: EntityUri,
) -> Block {
    let mut block = read_block_from_tree(tree, node, None);
    block.parent_id = parent_id;
    block
}

/// A typed block field whose stored value its type cannot hold. The block
/// reads with that field's default; the projection discloses each one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnreadableField {
    pub block_id: String,
    pub field: &'static str,
    pub stored: String,
    pub reason: String,
}

fn read_block_from_tree(
    tree: &loro::LoroTree,
    node: loro::TreeID,
    parent_tree_id: Option<loro::TreeID>,
) -> Block {
    read_block_noting(tree, node, parent_tree_id, &mut Vec::new())
}

fn shown(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => format!("{other:?}"),
    }
}

/// [`read_block_from_tree`] that appends every typed field it had to read as
/// its default to `unreadable`.
pub fn read_block_noting(
    tree: &loro::LoroTree,
    node: loro::TreeID,
    parent_tree_id: Option<loro::TreeID>,
    unreadable: &mut Vec<UnreadableField>,
) -> Block {
    let meta = tree
        .get_meta(node)
        .unwrap_or_else(|_| panic!("get_meta failed for node {:?}", node));
    let id = block_uri_from_meta(&meta, node);
    let content = read_content_from_meta(&meta);
    // `read_properties_from_meta` already strips edge-typed keys (`tags`,
    // `requires`) that legacy pollution may have flattened into the PROPERTIES
    // blob — they live in dedicated meta keys + typed `Block` slots instead.
    let mut properties = read_properties_from_meta(&meta);
    let mut note = |field: &'static str, stored: &Value, reason: String| {
        unreadable.push(UnreadableField {
            block_id: id.to_string(),
            field,
            stored: shown(stored),
            reason,
        });
    };
    // `collapsed`, `widget_only` and `block_type` are typed Block fields, but
    // `set_field` lands them in the Loro properties map like every other
    // scalar (apply_field_changes_to_meta). Lift them into the typed slots at
    // this read boundary — parse-don't-validate — so a Loro-derived Block
    // agrees field-for-field with a SQL-derived one and org writeback emits
    // one drawer each.
    let mut flag = |field: &'static str| match properties.remove(field) {
        None => false,
        Some(Value::Boolean(b)) => b,
        Some(Value::Integer(i)) => i != 0,
        Some(other) => {
            note(field, &other, "not a boolean".to_string());
            false
        }
    };
    let collapsed = flag("collapsed");
    let widget_only = flag("widget_only");
    let block_type = match properties.remove("block_type") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => match holon_api::block::parse_stored_block_type(&s) {
            Ok(block_type) => block_type,
            Err(reason) => {
                note("block_type", &Value::String(s), reason);
                None
            }
        },
        Some(other) => {
            note("block_type", &other, "not a string".to_string());
            None
        }
    };

    let parent_id = match parent_tree_id {
        Some(pid) => {
            let parent_meta = tree
                .get_meta(pid)
                .unwrap_or_else(|_| panic!("get_meta failed for parent {:?}", pid));
            block_uri_from_meta(&parent_meta, pid)
        }
        None => EntityUri::no_parent(),
    };

    let created_at = meta
        .get_typed("created_at", |val| val.as_i64().copied())
        .unwrap_or(0);
    let updated_at = meta
        .get_typed("updated_at", |val| val.as_i64().copied())
        .unwrap_or(0);

    let tags = read_tags_from_meta(&meta);

    let mut block = Block::from_block_content(id, parent_id, content);
    block.set_properties_map(properties);
    block.tags = tags.into();
    block.requires = read_edge_from_meta(&meta, "requires");
    block.advice_suppressed = read_edge_from_meta(&meta, "advice_suppressed");
    block.contributes_to = read_edge_from_meta(&meta, "contributes_to");
    block.collapsed = collapsed;
    block.widget_only = widget_only;
    block.block_type = block_type;
    block.created_at = created_at;
    block.updated_at = updated_at;
    block
}

// `SnapshotBlock` is a backend-neutral data type (a `Block` + its fractional
// `sort_key`); it now lives in `holon-api` (along with the `SnapshotBlockWire`
// lossless-serde representation — BUG H1). The Loro adapter still builds it
// here from a `LoroDoc` (see `snapshot_blocks_from_doc*`), but the type itself
// is shared. Re-exported so `crate::loro_backend::SnapshotBlock` keeps
// resolving.
pub use holon_api::SnapshotBlock;

/// Where a walk up one doc's tree stopped.
enum WalkEnd {
    Page(Box<Block>),
    Mount {
        info: crate::shared_tree::MountInfo,
        mount: Box<Block>,
    },
    /// A node with no parent in this doc, and no page on the way.
    Root,
    TooDeep,
}

fn walk_to_page(tree: &loro::LoroTree, start: loro::TreeID) -> anyhow::Result<WalkEnd> {
    let mut node = start;
    for _ in 0..holon_core::traits::MAX_OWNING_PAGE_WALK {
        if let Some(info) = scan_mount_info(tree, node) {
            return Ok(WalkEnd::Mount {
                info,
                mount: Box::new(block_at(tree, node)),
            });
        }
        if node_is_page(tree, node)? {
            return Ok(WalkEnd::Page(Box::new(block_at(tree, node))));
        }
        match get_node_parent(tree, node) {
            Some(parent) => node = parent,
            None => return Ok(WalkEnd::Root),
        }
    }
    Ok(WalkEnd::TooDeep)
}

/// The global tree's mounts by shared tree id, shared by every backend over
/// that tree.
pub type MountCache = Arc<Mutex<MountIndex>>;

/// The canonical mount of each shared tree. A tree event that creates, moves
/// or deletes a mount, itself or inside a subtree, invalidates it, and so does
/// any edit of a mount meta key: local writes (a batch rollback recreating a
/// mount) and merges alike.
///
/// A mount meta key edit asks for a full rescan: Holon writes those keys only
/// beside the node's create, so a meta-only edit comes from a peer and is rare.
/// An edit of a key that names a mount's document touches its node.
pub struct MountIndex {
    watch: TreeWatch,
    built: bool,
    canonical: HashMap<String, loro::TreeID>,
    /// Bare document id → the first live mount, by `TreeID`, whose file has it.
    by_document: HashMap<String, loro::TreeID>,
    /// Every live mount, in canonical order, of the shared trees that have
    /// more than one.
    duplicated: HashMap<String, Vec<loro::TreeID>>,
    known: HashSet<loro::TreeID>,
}

impl Default for MountIndex {
    fn default() -> Self {
        Self {
            watch: TreeWatch::new(
                &crate::shared_tree::MOUNT_META_KEYS,
                &crate::shared_tree::MOUNT_DOCUMENT_KEYS,
            ),
            built: false,
            canonical: HashMap::new(),
            by_document: HashMap::new(),
            duplicated: HashMap::new(),
            known: HashSet::new(),
        }
    }
}

impl MountIndex {
    fn watch(&mut self, doc: &loro::LoroDoc, tree: &loro::LoroTree) {
        if self.watch.watch(doc, tree) {
            self.built = false;
        }
    }

    /// A known mount can die with a deleted ancestor; a create or move of a
    /// subtree can carry a mount inside.
    fn mounts_touched(&self, tree: &loro::LoroTree) -> bool {
        let Drained::Nodes { touched: nodes, .. } = self.watch.drain() else {
            return true;
        };
        if nodes.is_empty() {
            return false;
        }
        if self
            .known
            .iter()
            .any(|&mount| node_deleted_now(tree, mount))
        {
            return true;
        }
        let mut queue = nodes;
        while let Some(node) = queue.pop() {
            if self.known.contains(&node) || is_mount_node(tree, node) {
                return true;
            }
            queue.extend(tree.children(node).into_iter().flatten());
        }
        false
    }
}

/// A change in which mounts of one shared tree are live.
pub enum MountReport<'a> {
    Duplicated {
        canonical: loro::TreeID,
        others: &'a [loro::TreeID],
    },
    /// No longer duplicated: one live mount is left, or none.
    Resolved { live_mounts: usize },
}

/// The canonical live mount of `shared_tree_id`, `None` when it has none.
///
/// Pairing refuses mounts only at pair time (ADR 0033), so two paired devices
/// that accept one ticket before they sync each create a mount, and the
/// merged doc holds both. The smallest `TreeID` is canonical on every device
/// and on both paths; `report` hears each change in the set of duplicates.
pub fn mount_node_of(
    doc: &loro::LoroDoc,
    mounts: &MountCache,
    shared_tree_id: &str,
    report: impl Fn(&str, MountReport<'_>),
) -> anyhow::Result<Option<loro::TreeID>> {
    let tree = doc.get_tree(TREE_NAME);
    let mut index = mounts.lock().unwrap();
    index.watch(doc, &tree);
    let fresh = index.built && !index.mounts_touched(&tree);
    if fresh && let Some(&mount) = index.canonical.get(shared_tree_id) {
        let info = scan_mount_info(&tree, mount);
        if node_deleted_now(&tree, mount)
            || info
                .as_ref()
                .is_none_or(|info| info.shared_tree_id.as_str() != shared_tree_id)
        {
            // The next lookup rescans; a panic here would poison the lock.
            index.built = false;
            anyhow::bail!(
                "mount cache names {mount:?} for shared tree `{shared_tree_id}`, but that node \
                 is deleted or carries {info:?}: a change of the mount set did not invalidate \
                 the cache"
            );
        }
        return Ok(Some(mount));
    }
    rebuild_mounts(&mut index, &tree, report);
    Ok(index.canonical.get(shared_tree_id).copied())
}

/// The ids of all shared trees with a live mount in `doc`, sorted.
pub fn live_share_ids(
    doc: &loro::LoroDoc,
    mounts: &MountCache,
    report: impl Fn(&str, MountReport<'_>),
) -> Vec<String> {
    let tree = doc.get_tree(TREE_NAME);
    let mut index = mounts.lock().unwrap();
    index.watch(doc, &tree);
    if !index.built || index.mounts_touched(&tree) {
        rebuild_mounts(&mut index, &tree, report);
    }
    let mut ids: Vec<String> = index.canonical.keys().cloned().collect();
    ids.sort();
    ids
}

fn rebuild_mounts(
    index: &mut MountIndex,
    tree: &loro::LoroTree,
    report: impl Fn(&str, MountReport<'_>),
) {
    let mut found: HashMap<String, Vec<loro::TreeID>> = HashMap::new();
    let mut by_document: HashMap<String, loro::TreeID> = HashMap::new();
    for node in live_nodes_by_id(tree) {
        let Some(info) = scan_mount_info(tree, node) else {
            continue;
        };
        if let LiveNode::Settled(sid) = classify(tree, node) {
            by_document.entry(bare_id(&sid).to_string()).or_insert(node);
        }
        if let crate::shared_tree::KindRecord::Recorded(crate::shared_tree::ShareKind::Page {
            root,
        }) = &info.kind
        {
            by_document.entry(root.clone()).or_insert(node);
        }
        found
            .entry(info.shared_tree_id.into())
            .or_default()
            .push(node);
    }
    let mut canonical = HashMap::with_capacity(found.len());
    let mut duplicated = HashMap::new();
    let mut known = HashSet::new();
    for (id, mut nodes) in found {
        nodes.sort();
        known.extend(nodes.iter().copied());
        canonical.insert(id.clone(), nodes[0]);
        if nodes.len() > 1 {
            duplicated.insert(id, nodes);
        }
    }
    let previous = std::mem::take(&mut index.duplicated);
    for (id, nodes) in &duplicated {
        if previous.get(id) != Some(nodes) {
            report(
                id,
                MountReport::Duplicated {
                    canonical: nodes[0],
                    others: &nodes[1..],
                },
            );
        }
    }
    for id in previous.keys().filter(|id| !duplicated.contains_key(*id)) {
        let live_mounts = usize::from(canonical.contains_key(id));
        report(id, MountReport::Resolved { live_mounts });
    }
    index.built = true;
    index.canonical = canonical;
    index.by_document = by_document;
    index.duplicated = duplicated;
    index.known = known;
}

/// Every live node of `tree`, ascending by `TreeID`: the order in which the
/// first of several mounts answering one document wins.
pub(crate) fn live_nodes_by_id(tree: &loro::LoroTree) -> Vec<loro::TreeID> {
    let mut nodes: Vec<loro::TreeID> = tree
        .get_nodes(false)
        .into_iter()
        .filter(|n| {
            !matches!(
                n.parent,
                loro::TreeParentId::Deleted | loro::TreeParentId::Unexist
            )
        })
        .map(|n| n.id)
        .collect();
    nodes.sort();
    nodes
}

fn bare_id(id: &str) -> &str {
    id.strip_prefix("block:").unwrap_or(id)
}

/// The kind of the registered mount whose file has the document id `bare`, or
/// `None` when no live mount of `doc`'s tree has that file. Answers from
/// `mounts` without a tree scan until a change touches a mount.
pub(crate) fn registered_mount_of(
    doc: &loro::LoroDoc,
    mounts: &MountCache,
    bare: &str,
) -> anyhow::Result<Option<holon_filesystem::MountKind>> {
    anyhow::ensure!(
        doc.get_pending_txn_len() == 0,
        "registered mount lookup of {bare} while the global doc holds uncommitted ops: the mount \
         index hears them only at their commit"
    );
    let tree = doc.get_tree(TREE_NAME);
    let mut index = mounts.lock().unwrap();
    index.watch(doc, &tree);
    if !index.built || index.mounts_touched(&tree) {
        // Duplicate mounts are disclosed by the block backend's own cache.
        rebuild_mounts(&mut index, &tree, |_, _| {});
    }
    let Some(&node) = index.by_document.get(bare) else {
        return Ok(None);
    };
    match document_mount_kind(&tree, node, bare)? {
        Some(kind) => Ok(Some(kind)),
        None => {
            index.built = false;
            anyhow::bail!(
                "mount index names {node:?} for document {bare}, but that node no longer places \
                 it: a change of the mount set did not invalidate the index"
            )
        }
    }
}

/// The kind of mount `node` when its file has the document id `bare`: a mount
/// carrying `bare` as its own id, or a page share whose page is `bare`.
pub(crate) fn document_mount_kind(
    tree: &loro::LoroTree,
    node: loro::TreeID,
    bare: &str,
) -> anyhow::Result<Option<holon_filesystem::MountKind>> {
    use crate::shared_tree::ShareKind;
    let Some(info) = scan_mount_info(tree, node) else {
        return Ok(None);
    };
    if let LiveNode::Settled(sid) = classify(tree, node)
        && bare_id(&sid) == bare
    {
        return Ok(Some(match info.kind()? {
            ShareKind::Page { .. } => holon_filesystem::MountKind::PageShare,
            ShareKind::Block => holon_filesystem::MountKind::BlockShare,
        }));
    }
    if let crate::shared_tree::KindRecord::Recorded(ShareKind::Page { root }) = &info.kind
        && root == bare
    {
        return Ok(Some(holon_filesystem::MountKind::PageShare));
    }
    Ok(None)
}

/// The block at `node`, with its parent read from the same tree.
fn block_at(tree: &loro::LoroTree, node: loro::TreeID) -> Block {
    read_block_from_tree(tree, node, get_node_parent(tree, node))
}

/// Read the `tags` JSON-encoded list from a node's metadata. Returns an empty
/// `Vec` when the key is absent ("no tags"). Malformed JSON in a present value
/// is a corruption of metadata we wrote ourselves — fail loud rather than
/// silently dropping the tags.
pub fn read_tags_from_meta(meta: &loro::LoroMap) -> Vec<String> {
    meta.get_typed("tags", |val| val.as_string().map(|s| s.to_string()))
        .map(|s| {
            serde_json::from_str::<Vec<String>>(&s)
                .unwrap_or_else(|e| panic!("corrupt `tags` metadata JSON {s:?}: {e}"))
        })
        .unwrap_or_default()
}

/// Whether the tree node `tid` carries the `Page` tag in its Loro meta — the
/// same `tags` metadata the SQL `block_tags` projection mirrors. Used by the
/// share backend to resolve a mount's nearest page ancestor (Amendment A)
/// directly from Loro, without a SQL read seam. `get_meta` failing on a node
/// we are actively walking is a real corruption, not "no page" — propagate it.
pub(crate) fn node_is_page(tree: &loro::LoroTree, tid: loro::TreeID) -> anyhow::Result<bool> {
    let meta = tree
        .get_meta(tid)
        .map_err(|e| anyhow::anyhow!("node_is_page get_meta({tid:?}): {e}"))?;
    Ok(read_tags_from_meta(&meta)
        .iter()
        .any(|t| t == holon_api::block::PAGE_TAG))
}

/// Refuse a tag write carrying a character no tag serialization can represent.
///
/// Accepting one corrupts the block's WHOLE tag set at the next org round-trip,
/// not just the offending tag, while the write itself reported success:
/// `,` makes the rendered tag group `:a:b,c:d:` fail the org tag grammar
/// outright, so the re-ingest drops every tag (measured against a comma-free
/// control that survives the same reboot). `:` and whitespace are refused for
/// the same reason at the same boundary — see
/// [`Tags::unrepresentable_char`](holon_api::types::Tags::unrepresentable_char)
/// for what is demonstrated per character. Bugfunnel
/// `2026-08-30-tag-with-separator-char-loses-whole-set-on-reboot`.
///
/// Fail loud at the boundary instead — priority 3 over priority 4. `caller`
/// names the write path so the error says which one refused.
fn reject_unrepresentable_tags(caller: &str, block: &str, tags: &[String]) -> anyhow::Result<()> {
    for tag in tags {
        if let Some(c) = holon_api::types::Tags::unrepresentable_char(tag) {
            anyhow::bail!(
                "{caller}({block}): tag {tag:?} contains {c:?}, which no tag serialization can \
                 represent — org tag syntax has no escape for it, so storing this would corrupt \
                 EVERY tag on the block at the next org round-trip. Rejecting the whole write; \
                 remove the character or use a different tag."
            );
        }
    }
    Ok(())
}

/// Read one block-referencing edge field's JSON-encoded target list from a
/// node's metadata. Each such field lives under its own meta key — like `tags`,
/// it is an edge field (a junction table), never part of the generic
/// `properties` blob. Empty when absent; malformed JSON in a present value is
/// corruption of our own metadata — fail loud.
pub fn read_edge_from_meta(meta: &loro::LoroMap, key: &str) -> Vec<EntityUri> {
    meta.get_typed(key, |val| val.as_string().map(|s| s.to_string()))
        .map(|s| {
            serde_json::from_str::<Vec<String>>(&s)
                .unwrap_or_else(|e| panic!("corrupt `{key}` metadata JSON {s:?}: {e}"))
                .into_iter()
                .map(|r| {
                    EntityUri::parse_owned(r)
                        .unwrap_or_else(|e| panic!("stored {key} entry is not a valid URI: {e}"))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Check if two snapshotted blocks differ in content, structure, ordering, or
/// properties. Ordering is compared via the adapter-internal `sort_key`
/// (fractional index) on [`SnapshotBlock`], not the domain `Block`.
fn diff_blocks_changed(a: &SnapshotBlock, b: &SnapshotBlock) -> bool {
    a.block.content != b.block.content
        || a.block.parent_id != b.block.parent_id
        || a.block.content_type != b.block.content_type
        || a.block.source_language != b.block.source_language
        || a.sort_key != b.sort_key
        || a.block.properties_map() != b.block.properties_map()
}

// -- Writing block data to tree node metadata --

/// The stored text around one [`LoroBackend::splice_block_text`].
#[derive(Debug)]
pub struct SplicedText {
    pub old: holon_api::MarkedText,
    pub new: holon_api::MarkedText,
}

fn update_text_field(
    doc: &loro::LoroDoc,
    meta: &loro::LoroMap,
    key: &str,
    new_text: &str,
) -> anyhow::Result<()> {
    let text = crate::mergeable_child::ensure_text(meta, key)?;
    crate::doc_lock::mutate_guarded(doc, "a block text-field write", || {
        crate::block_text_write::write_block_text(&text, new_text)
    })
}

fn holds_source(meta: &loro::LoroMap) -> bool {
    let content_type: ContentType = meta
        .get_typed(CONTENT_TYPE, |val| val.as_string().map(|s| s.to_string()))
        .unwrap_or_else(|| "text".to_string())
        .parse()
        .expect("Invalid content_type");
    content_type == ContentType::Source
}

fn refuse_marks_on_source(
    meta: &loro::LoroMap,
    marks: &[holon_api::MarkSpan],
) -> anyhow::Result<()> {
    if holds_source(meta) && !marks.is_empty() {
        anyhow::bail!("source blocks cannot carry inline marks");
    }
    Ok(())
}

fn write_marked_text(
    doc: &loro::LoroDoc,
    meta: &loro::LoroMap,
    new_text: &str,
    marks: &[holon_api::MarkSpan],
) -> anyhow::Result<()> {
    refuse_marks_on_source(meta, marks)?;
    if holds_source(meta) {
        return update_text_field(doc, meta, SOURCE_CODE, new_text);
    }
    update_text_field(doc, meta, CONTENT_RAW, new_text)?;

    // Re-apply marks. First clear every known mark key over the
    // full text range so removed marks disappear; then set the
    // new ones. `mark` is idempotent for the same key+range.
    let text = crate::mergeable_child::ensure_text(meta, CONTENT_RAW)?;
    crate::doc_lock::mutate_guarded(doc, "a block mark rewrite", || {
        let len_chars = text.len_unicode();
        if len_chars > 0 {
            for key in holon_api::InlineMark::all_loro_keys() {
                text.unmark(0..len_chars, key)
                    .map_err(|e| anyhow::anyhow!("LoroText unmark {key}: {:?}", e))?;
            }
        }
        for span in marks {
            let key = span.mark.loro_key();
            let value: loro::LoroValue = mark_to_loro_value(&span.mark);
            text.mark(span.start..span.end, key, value)
                .map_err(|e| anyhow::anyhow!("LoroText mark {key}: {:?}", e))?;
        }
        Ok(())
    })?;
    Ok(())
}

fn refuse_spans_past_the_end(
    id: &str,
    new_text: &str,
    marks: &[holon_api::MarkSpan],
) -> Result<(), ApiError> {
    // Spans index the text THIS call installs. One reaching past its end
    // means the caller measured the marks against a different (typically
    // newer, longer) string than `new_text` — name both sides here, since
    // Loro's own `OutOfBound` names neither the block nor the text.
    let len_chars = new_text.chars().count();
    if let Some(bad) = marks
        .iter()
        .find(|span| span.start > span.end || span.end > len_chars)
    {
        return Err(ApiError::InternalError {
            message: format!(
                "marks of {id}: mark span {}..{} ({}) is out of range for the \
                 {len_chars}-char text this call installs — the mark set was derived from \
                 content other than `new_text`",
                bad.start,
                bad.end,
                bad.mark.loro_key(),
            ),
        });
    }
    Ok(())
}

pub fn write_content_to_meta(
    doc: &loro::LoroDoc,
    meta: &loro::LoroMap,
    content: &BlockContent,
) -> anyhow::Result<()> {
    match content {
        BlockContent::Text { raw } => {
            meta.insert(
                CONTENT_TYPE,
                loro::LoroValue::from(ContentType::Text.to_string().as_str()),
            )?;
            update_text_field(doc, meta, CONTENT_RAW, raw)?;
        }
        BlockContent::RichText { text, marks } => {
            // Write the text, then apply the inline marks as Loro Peritext —
            // the SAME write `update_block_marked` performs. Without this, a
            // block CREATED with rich content (e.g. an org-ingested `[[link]]`
            // whose `to_block_content()` yields `RichText`) would land in the
            // tree as plain text: the Peritext marks would never exist, so
            // readback (`read_text_marks`) returns `None`, the SQL `marks`
            // column projects NULL, and write-back re-renders the stripped
            // label — destroying the link syntax on disk
            // (`inv-blocks-match-ref/org` marks divergence).
            meta.insert(
                CONTENT_TYPE,
                loro::LoroValue::from(ContentType::Text.to_string().as_str()),
            )?;
            update_text_field(doc, meta, CONTENT_RAW, text)?;
            let loro_text = crate::mergeable_child::ensure_text(meta, CONTENT_RAW)?;
            // Clear every known mark key over the full range first so a
            // re-write with fewer marks drops the stale ones, then set the
            // current spans.
            let len_chars = loro_text.len_unicode();
            if len_chars > 0 {
                for key in holon_api::InlineMark::all_loro_keys() {
                    loro_text
                        .unmark(0..len_chars, key)
                        .map_err(|e| anyhow::anyhow!("LoroText unmark {key}: {:?}", e))?;
                }
            }
            for span in marks {
                let key = span.mark.loro_key();
                let value: loro::LoroValue = mark_to_loro_value(&span.mark);
                loro_text
                    .mark(span.start..span.end, key, value)
                    .map_err(|e| anyhow::anyhow!("LoroText mark {key}: {:?}", e))?;
            }
        }
        BlockContent::Image { path } => {
            meta.insert(
                CONTENT_TYPE,
                loro::LoroValue::from(ContentType::Image.to_string().as_str()),
            )?;
            update_text_field(doc, meta, CONTENT_RAW, path)?;
        }
        BlockContent::Source(source) => {
            meta.insert(CONTENT_TYPE, loro::LoroValue::from("source"))?;
            if let Some(lang) = &source.language {
                meta.insert(SOURCE_LANGUAGE, loro::LoroValue::from(lang.as_str()))?;
            }
            update_text_field(doc, meta, SOURCE_CODE, &source.source)?;
            if let Some(name) = &source.name {
                meta.insert(SOURCE_NAME, loro::LoroValue::from(name.as_str()))?;
            }
            if !source.header_args.is_empty() {
                let json = serde_json::to_string(&source.header_args)?;
                meta.insert(SOURCE_HEADER_ARGS, loro::LoroValue::from(json.as_str()))?;
            }
        }
    }
    Ok(())
}

/// Open (creating if absent) the nested per-property `LoroMap` (H3,
/// [`PROPERTIES_MAP`]).
pub(crate) fn properties_map_container(meta: &loro::LoroMap) -> anyhow::Result<loro::LoroMap> {
    crate::mergeable_child::ensure_map(meta, PROPERTIES_MAP)
}

/// Read one scalar block field's [`Value`] straight from a tree node's `meta`
/// map, mirroring the decode `read_properties_from_meta` performs at the whole-
/// block level: prefer the nested per-property map (H3), fall back to the
/// legacy single-blob until a write migrates it. `None` when the key is absent.
/// This is the per-field read the `LoroMetaCellBacking<T>` scalar cell projects
/// — it must agree with the whole-block projection so a cell read and a
/// `get_block` read of the same field never diverge.
pub(crate) fn read_scalar_field_from_meta(meta: &loro::LoroMap, key: &str) -> Option<Value> {
    if let Some(loro::ValueOrContainer::Container(loro::Container::Map(map))) =
        meta.get(PROPERTIES_MAP)
    {
        if let Some(loro::ValueOrContainer::Value(v)) = map.get(key) {
            let json = v
                .as_string()
                .map(|s| s.to_string())
                .unwrap_or_else(|| panic!("Property {key:?} is not a JSON string: {v:?}"));
            return Some(decode_property_json(key, &json));
        }
        if let Some(loro::ValueOrContainer::Container(_)) = map.get(key) {
            panic!("Property {key:?} unexpectedly holds a container, not a JSON string");
        }
    }
    // Legacy pre-H3 single-blob path (self-heals on the next write, which
    // migrates).
    let json = meta.get_typed(PROPERTIES, |val| val.as_string().map(|s| s.to_string()))?;
    let legacy: HashMap<String, Value> = serde_json::from_str(&json)
        .unwrap_or_else(|e| panic!("Corrupt properties JSON in Loro tree: {json:?}: {e}"));
    legacy.get(key).cloned()
}

/// Encode one property value as the JSON string stored under its key.
/// Properties are arbitrary `serde_json::Value`; the per-key granularity (not
/// per-field) is what H3 needs — concurrent edits to *different* properties are
/// different keys.
pub(crate) fn encode_property_value(key: &str, value: &Value) -> anyhow::Result<loro::LoroValue> {
    // The stored JSON is read back through `Value`'s untagged deserializer
    // (`decode_properties_map`), which mints a `Value::Removed` from the
    // marker's shape at ANY depth. A marker that reached storage would put a
    // removal INSTRUCTION into stored state and detonate on the next
    // projection, so refuse it here, where the author is present to see it.
    if let Err(e) = value.reject_reserved_marker(key) {
        anyhow::bail!(e);
    }
    // Same discipline, second reserved shape: an authored look-alike of the
    // kind envelope would read back as a kind the author never wrote, and
    // refusing it here is what lets `decode_property_json` stay strict.
    if let Err(e) = value.reject_kind_envelope_shape(key) {
        anyhow::bail!(e);
    }
    if let Err(e) = value.reject_non_finite_float(key) {
        anyhow::bail!(e);
    }
    if let Err(e) = value.reject_quantity_cell(key) {
        anyhow::bail!(e);
    }
    // `Value` is untagged, so `DateTime` and `Json` would go out as bare
    // strings and read back as `String`. Those two travel inside an envelope
    // that names the kind; every other kind keeps the exact bytes it has
    // always had, so an existing document needs no migration.
    let json = match holon_api::kind_envelope::encode(value) {
        Some(envelope) => serde_json::to_string(&envelope)?,
        None => serde_json::to_string(value)?,
    };
    Ok(loro::LoroValue::from(json.as_str()))
}

/// Parse one stored property JSON string back into its `Value`, restoring the
/// kind an envelope carries.
///
/// A value CLAIMING to be an envelope is decoded strictly: a malformed one is
/// corruption, never a plain object. The write leg refuses to store an
/// authored look-alike, so nothing legitimate can produce one — falling back
/// would silently serve the wrong value for a key whose kind was declared.
pub(crate) fn decode_property_json(key: &str, json: &str) -> Value {
    parse_property_json(json)
        .unwrap_or_else(|e| panic!("Corrupt property JSON for {key:?}: {json:?}: {e:#}"))
}

/// [`decode_property_json`] for text that another device may have written.
pub(crate) fn parse_property_json(json: &str) -> anyhow::Result<Value> {
    let parsed: serde_json::Value = serde_json::from_str(json)?;
    if holon_api::kind_envelope::claims_envelope(&parsed) {
        return holon_api::kind_envelope::decode(&parsed).context("Corrupt kind envelope");
    }
    Ok(serde_json::from_value(parsed)?)
}

/// Decode the nested per-property `LoroMap` back into a property map. Each
/// value must be the JSON string an H3 write produced — anything else is
/// corruption, so panic rather than silently dropping it.
fn decode_properties_map(map: &loro::LoroMap) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    map.for_each(|key, value| {
        let json = match value {
            loro::ValueOrContainer::Value(v) => v
                .as_string()
                .map(|s| s.to_string())
                .unwrap_or_else(|| panic!("Property {key:?} is not a JSON string: {v:?}")),
            loro::ValueOrContainer::Container(_) => {
                panic!("Property {key:?} unexpectedly holds a container, not a JSON string")
            }
        };
        out.insert(key.to_string(), decode_property_json(key, &json));
    });
    out
}

/// Drop the legacy single-blob `PROPERTIES` key. Authoritative full-set writers
/// ([`replace_properties_in_meta`]) use this — they already define the entire
/// set, so the blob's contents are intentionally discarded.
fn drop_legacy_properties_blob(meta: &loro::LoroMap) -> anyhow::Result<()> {
    if meta.get(PROPERTIES).is_some() {
        meta.delete(PROPERTIES)?;
    }
    Ok(())
}

/// Copy any legacy single-blob properties into the nested map (only keys not
/// already present) and drop the legacy key. Partial writers (merge /
/// per-field) call this first so a pre-H3 block's *untouched* properties
/// survive its first partial write instead of being dropped with the blob.
fn migrate_legacy_blob_into_map(meta: &loro::LoroMap, map: &loro::LoroMap) -> anyhow::Result<()> {
    let Some(json) = meta.get_typed(PROPERTIES, |val| val.as_string().map(|s| s.to_string()))
    else {
        return Ok(());
    };
    let legacy: HashMap<String, Value> = serde_json::from_str(&json)
        .unwrap_or_else(|e| panic!("Corrupt properties JSON in Loro tree: {json:?}: {e}"));
    for (key, value) in &legacy {
        if map.get(key).is_none() {
            map.insert(key, encode_property_value(key, value)?)?;
        }
    }
    meta.delete(PROPERTIES)?;
    Ok(())
}

/// Insert/overwrite only the given properties — other keys are left untouched
/// (merge semantics). Writing only the keys that changed is what gives H3 its
/// convergence: an update touching `TODO` leaves a concurrent peer's `PRIORITY`
/// write intact, instead of a read-modify-write re-stamping it with a stale
/// value.
fn merge_properties_into_meta(
    meta: &loro::LoroMap,
    properties: &HashMap<String, Value>,
) -> anyhow::Result<()> {
    let map = properties_map_container(meta)?;
    migrate_legacy_blob_into_map(meta, &map)?;
    for (key, value) in properties {
        // Honour the removal sentinel, exactly as `apply_field_changes_to_meta`
        // does. Inserting it instead would leave the key alive holding a
        // deletion instruction — the shape `write_field("task_state", clear)`
        // used to produce here while the other write path deleted.
        if value.is_removed() {
            if map.get(key).is_some() {
                map.delete(key)?;
            }
        } else {
            map.insert(key, encode_property_value(key, value)?)?;
        }
    }
    Ok(())
}

/// Replace the block's EXACT property set: keys absent from `properties` are
/// deleted. Authoritative full-set writes (block creation, org re-parse) use
/// this.
pub fn replace_properties_in_meta(
    meta: &loro::LoroMap,
    properties: &HashMap<String, Value>,
) -> anyhow::Result<()> {
    let map = properties_map_container(meta)?;
    let stale: Vec<String> = map
        .keys()
        .map(|k| k.to_string())
        .filter(|k| !properties.contains_key(k))
        .collect();
    for key in stale {
        map.delete(&key)?;
    }
    for (key, value) in properties {
        map.insert(key, encode_property_value(key, value)?)?;
    }
    drop_legacy_properties_blob(meta)
}

/// Apply per-field changes: a `Null` new value deletes the key, anything else
/// inserts it. Only the named fields are touched (per-key convergence, H3).
pub fn apply_field_changes_to_meta(
    meta: &loro::LoroMap,
    fields: &[(String, Value, Value)],
) -> anyhow::Result<()> {
    let map = properties_map_container(meta)?;
    migrate_legacy_blob_into_map(meta, &map)?;
    for (name, _old_value, new_value) in fields {
        if new_value.is_removed() {
            if map.get(name).is_some() {
                map.delete(name)?;
            }
        } else {
            map.insert(name, encode_property_value(name, new_value)?)?;
        }
    }
    Ok(())
}

// -- Resolving parent TreeID from EntityUri --

/// Outcome of resolving a parent `EntityUri` to a live tree node. Classifying
/// the failure here (rather than returning an error) lets the write-boundary
/// wrappers pick the right *typed* error: the create path surfaces the shared
/// [`holon_api::ParentNotFound`], while read/move paths keep a generic message.
enum ParentResolution {
    /// No parent — the node is a tree root (no_parent / sentinel URI).
    Root,
    /// Parent resolved to this live tree node.
    Node(loro::TreeID),
    /// The parent URI could not be resolved to a live node in this tree.
    Unresolvable,
}

fn resolve_parent_core(
    doc: &loro::LoroDoc,
    parent_uri: &EntityUri,
) -> anyhow::Result<ParentResolution> {
    if parent_uri.is_no_parent() || parent_uri.is_sentinel() {
        return Ok(ParentResolution::Root);
    }
    let tree_id = uri_to_tree_id(parent_uri).or_else(|| {
        parent_uri
            .is_block()
            .then(|| crate::stable_id_index::lookup(doc, parent_uri.id()))
            .flatten()
    });
    Ok(match tree_id {
        Some(tid) if is_node_alive(&doc.get_tree(TREE_NAME), tid)? => ParentResolution::Node(tid),
        _ => ParentResolution::Unresolvable,
    })
}

/// Read/move-path parent resolution: a missing parent is a generic anyhow
/// error.
fn resolve_parent_tree_id(
    doc: &loro::LoroDoc,
    parent_uri: &EntityUri,
) -> anyhow::Result<Option<loro::TreeID>> {
    match resolve_parent_core(doc, parent_uri)? {
        ParentResolution::Root => Ok(None),
        ParentResolution::Node(tid) => Ok(Some(tid)),
        ParentResolution::Unresolvable => Err(anyhow::anyhow!(
            "Cannot resolve parent URI to TreeID: {parent_uri}"
        )),
    }
}

/// Create-path parent resolution at the write boundary: an unresolvable parent
/// is the shared, typed [`holon_api::ParentNotFound`] — the anyhow *source*, so
/// callers up the stack can downcast to it (and can add context freely on top).
fn resolve_parent_tree_id_for_create(
    doc: &loro::LoroDoc,
    parent_uri: &EntityUri,
    child_uri: &EntityUri,
) -> anyhow::Result<Option<loro::TreeID>> {
    match resolve_parent_core(doc, parent_uri)? {
        ParentResolution::Root => Ok(None),
        ParentResolution::Node(tid) => Ok(Some(tid)),
        ParentResolution::Unresolvable => Err(anyhow::Error::new(holon_api::ParentNotFound {
            parent_id: parent_uri.clone(),
            child_id: child_uri.clone(),
        })),
    }
}

/// One block create with its full authority payload — everything that must
/// land in the SAME Loro commit as the node itself, so the outbound projector
/// never sees a half-born block (a dropped `Page` tag orphans a document).
#[derive(Debug, Clone)]
pub struct NewBlockWithProperties {
    /// Where the node is created. Already resolved to a live parent (or the
    /// placeholder standing in for one) by the caller.
    pub parent_id: EntityUri,
    /// The block's stable identity.
    pub id: EntityUri,
    pub content: BlockContent,
    /// An integer `created_at` is the created time of the node.
    pub properties: HashMap<String, Value>,
    pub edges: holon_api::BlockEdges,
}

/// Write ONE new node (node + STABLE_ID + content + properties + edge fields +
/// timestamps) into `tree`, returning the domain block and its `TreeID`.
///
/// Deliberately does NOT commit: the caller owns the commit boundary, which is
/// what lets a batch create N nodes in one commit while the single-block path
/// keeps its own. Sole writer of a new node's meta, so the two paths cannot
/// drift.
/// Width of the artificial pause between `tree.create` and the `stable_id`
/// insert. `UNRESOLVED` until the first create reads
/// `HOLON_LORO_WIDEN_BIRTH_MS`.
static BIRTH_WIDENING_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(BIRTH_WIDENING_UNRESOLVED);
const BIRTH_WIDENING_UNRESOLVED: u64 = u64::MAX;

/// Stretch the interval between `tree.create` and the `stable_id` insert, so a
/// concurrent reader lands inside a create's half-born interior reliably rather
/// than by luck.
///
/// The window is real at every width — the doc-boundary lock is what closes it,
/// and this seam is how the tests prove that, in both directions. In production
/// the width resolves to zero and this is a relaxed load plus a branch.
fn widen_birth_window() {
    use std::sync::atomic::Ordering::Relaxed;
    let mut ms = BIRTH_WIDENING_MS.load(Relaxed);
    if ms == BIRTH_WIDENING_UNRESOLVED {
        ms = match std::env::var("HOLON_LORO_WIDEN_BIRTH_MS") {
            Ok(raw) => raw
                .parse()
                .unwrap_or_else(|e| panic!("HOLON_LORO_WIDEN_BIRTH_MS must be milliseconds: {e}")),
            Err(_) => 0,
        };
        BIRTH_WIDENING_MS.store(ms, Relaxed);
    }
    if ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

/// Set the birth-window width for the current process. Tests that use it must
/// be `#[serial]` — the width is process-global, like the race it widens.
#[cfg(test)]
fn set_birth_widening_ms(ms: u64) {
    BIRTH_WIDENING_MS.store(ms, std::sync::atomic::Ordering::Relaxed);
}

pub fn write_new_node(
    doc: &loro::LoroDoc,
    tree: &loro::LoroTree,
    request: &NewBlockWithProperties,
    now: i64,
) -> anyhow::Result<(Block, loro::TreeID)> {
    // Guarded HERE rather than at the two call sites because this is the sole
    // writer of a new node's meta: the create path reaches `tags` through
    // `request.edges`, never through `set_block_tags`/`set_block_edge_field`,
    // so guarding only those left `create_block_with_properties` (and
    // `add_subtask`'s create params) able to store an unrepresentable tag.
    reject_unrepresentable_tags(
        "create_block_with_properties",
        request.id.as_str(),
        &request.edges.tags.to_vec(),
    )?;

    let stable_id = request.id.id().to_string();
    let parent_tree_id = resolve_parent_tree_id_for_create(doc, &request.parent_id, &request.id)?;

    let node = tree.create(parent_tree_id)?;
    widen_birth_window();
    crate::stable_id_index::write_stable_id(doc, node, &stable_id)?;
    let meta = tree.get_meta(node)?;
    write_content_to_meta(doc, &meta, &request.content)?;
    let created_at = match request.properties.get("created_at") {
        Some(Value::Integer(ms)) => *ms,
        _ => now,
    };
    replace_properties_in_meta(&meta, &request.properties)?;
    // Tags are edge fields (block_tags), stored in Loro meta as a JSON list
    // under "tags" (mirrors `set_block_tags`). Carrying them in the create
    // commit is essential: the downstream projection reads them via
    // `read_block_from_tree` and writes `block_tags`. The `Page` tag in
    // particular makes a document resolvable — dropping it here orphans
    // every doc. `requires` and `advice_suppressed` (ADR 0021) mirror it.
    let mut edge_carrier = Block::from_block_content(
        EntityUri::block(&stable_id),
        EntityUri::no_parent(),
        BlockContent::text(""),
    );
    request.edges.apply_to(&mut edge_carrier);
    for field in holon_api::EdgeField::ALL {
        if field.is_empty(&edge_carrier) {
            continue;
        }
        let Value::Array(targets) = field.param_value(&edge_carrier) else {
            unreachable!("EdgeField::param_value is always an Array");
        };
        let plain: Vec<&str> = targets
            .iter()
            .map(|v| {
                v.as_string()
                    .expect("EdgeField::param_value yields string entries")
            })
            .collect();
        let serialized = serde_json::to_string(&plain)
            .map_err(|e| anyhow::anyhow!("serialize {}: {e}", field.column()))?;
        meta.insert(field.column(), loro::LoroValue::from(serialized.as_str()))?;
    }
    meta.insert("created_at", loro::LoroValue::from(created_at))?;
    meta.insert("updated_at", loro::LoroValue::from(now))?;
    Ok((read_block_from_tree(tree, node, parent_tree_id), node))
}

/// A frontier as a consolidator [`Version`]: Loro's own binary encoding, hex.
fn encode_version(frontiers: &loro::Frontiers) -> Version {
    Version::new(hex::encode(frontiers.encode()))
}

fn decode_version(version: &Version) -> Result<loro::Frontiers, ApiError> {
    let bytes = hex::decode(version.as_str()).map_err(|e| ApiError::InternalError {
        message: format!("version {version} is not a Loro frontier encoding: {e}"),
    })?;
    loro::Frontiers::decode(&bytes).map_err(|e| ApiError::InternalError {
        message: format!("version {version} does not decode as Loro frontiers: {e}"),
    })
}

/// Is this node deleted (or unknown) in the tree's CURRENT state? Used by the
/// snapshot readers to distinguish a torn walk — a concurrent commit deleted
/// the node between enumeration and the per-node reads — from a genuine
/// ordering-invariant violation on a live node. `Err` from `is_node_deleted`
/// means the tree no longer knows the node at all: the same torn shape.
fn node_deleted_now(tree: &loro::LoroTree, node: loro::TreeID) -> bool {
    tree.is_node_deleted(&node).unwrap_or(true)
}

/// A failed re-parenting write as the caller sees it: Loro's native cycle
/// refusal is the typed [`ApiError::CyclicMove`], anything else stays internal.
fn reparent_write_error(
    e: anyhow::Error,
    id: &EntityUri,
    new_parent: &EntityUri,
    what: &str,
) -> ApiError {
    match e.downcast_ref::<loro::LoroError>() {
        Some(loro::LoroError::TreeError(loro::LoroTreeError::CyclicMoveError)) => {
            ApiError::CyclicMove {
                id: id.to_string(),
                target_parent: new_parent.to_string(),
            }
        }
        _ => ApiError::InternalError {
            message: format!("{what}: {e}"),
        },
    }
}

/// A [`BlockTreeView`] over a Loro tree, built by scanning live nodes once.
/// Lets the domain run the ADR-0005 move preconditions
/// ([`BlockMutation::validate`]) *before* `tree.mov` dispatches, so cycle /
/// structure detection is the domain's primary guard; Loro's native `mov`
/// cycle check then acts as defense-in-depth.
pub struct LoroTreeView {
    /// child URI → parent URI (root-parented nodes have no entry).
    parents: HashMap<EntityUri, EntityUri>,
    existing: HashSet<EntityUri>,
}

impl LoroTreeView {
    /// Scan the live nodes once under the shared settled-read policy
    /// ([`scan_live_tree`]), keyed by stable ID: half-born nodes and their
    /// subtrees are withheld rather than fed to `block_uri_from_meta`, which
    /// panics by contract and would kill the task running the user's indent /
    /// outdent / drag.
    ///
    /// The consumer is `BlockMutation::validate`, whose ancestry walk then sees
    /// a shorter chain; `tree.mov`'s native cycle check stays as the
    /// defense-in-depth guard ADR 0005 already assigns it.
    fn build(tree: &loro::LoroTree) -> anyhow::Result<Self> {
        let scan = scan_live_tree(tree, "LoroTreeView::build")?;
        let mut parents = HashMap::new();
        let mut existing = HashSet::new();
        for node in &scan.admitted {
            let uri = scan.uris[node].clone();
            existing.insert(uri.clone());
            if let Some(ptid) = get_node_parent(tree, *node)
                && let Some(puri) = scan.uris.get(&ptid)
            {
                parents.insert(uri, puri.clone());
            }
        }
        Ok(Self { parents, existing })
    }
}

impl BlockTreeView for LoroTreeView {
    fn block_exists(&self, id: &EntityUri) -> bool {
        self.existing.contains(id)
    }
    fn parent_of(&self, id: &EntityUri) -> Option<EntityUri> {
        self.parents.get(id).cloned()
    }
    fn children_of(&self, parent: &EntityUri) -> Vec<EntityUri> {
        self.parents
            .iter()
            .filter(|(_, p)| *p == parent)
            .map(|(c, _)| c.clone())
            .collect()
    }
}

/// Snapshot all alive blocks in a raw `LoroDoc`, keyed by stable ID.
///
/// This is the same logic `LoroBackend::snapshot_blocks` uses, but on a raw
/// `&LoroDoc` rather than a `CollabDoc`. It exists so `LoroSyncController`
/// can snapshot both the forked (old) state and the current state of the
/// doc during reconciliation without wrapping them in `LoroDocument`.
pub fn snapshot_blocks_from_doc(doc: &loro::LoroDoc) -> HashMap<String, SnapshotBlock> {
    snapshot_blocks_from_doc_settled(doc).0
}

/// Like [`snapshot_blocks_from_doc`], but also reports whether the snapshot is
/// **settled**: `true` when every *live* (non-deleted) tree node was
/// projectable, `false` when at least one live node was skipped because its
/// meta / `STABLE_ID` was transiently missing (an in-flight create/move commits
/// the node and its meta in separate doc-state steps within one `with_write`,
/// so a concurrent reader can observe a node before its meta lands).
///
/// Why callers need this: an unsettled snapshot under-reports the live set. A
/// caller that diffs it for **deletes** must withhold them — the missing block
/// still exists in the tree; treating it as absent would spuriously delete its
/// sink row, which the next settled snapshot re-creates (an add/remove CDC
/// churn cycle — `inv-editable-text-has-draggable`). A genuinely deleted node
/// parents to `Deleted`/`Unexist` (the first `continue` below) and does **not**
/// flip `settled`, so real deletes still flow.
pub fn snapshot_blocks_from_doc_settled(
    doc: &loro::LoroDoc,
) -> (HashMap<String, SnapshotBlock>, bool) {
    snapshot_blocks_from_doc_noting(doc, &mut Vec::new())
}

/// [`snapshot_blocks_from_doc_settled`] that appends every typed field it read
/// as its default to `unreadable`.
pub fn snapshot_blocks_from_doc_noting(
    doc: &loro::LoroDoc,
    unreadable: &mut Vec<UnreadableField>,
) -> (HashMap<String, SnapshotBlock>, bool) {
    let tree = doc.get_tree(TREE_NAME);
    let mut carriers: HashMap<String, Vec<loro::TreeID>> = HashMap::new();
    let mut settled = true;
    let mut sibling_keys: HashMap<Option<loro::TreeID>, HashMap<loro::TreeID, Option<String>>> =
        HashMap::new();
    for node in tree.get_nodes(false) {
        if matches!(
            node.parent,
            loro::TreeParentId::Deleted | loro::TreeParentId::Unexist
        ) {
            continue;
        }
        // A live node without readable meta / `STABLE_ID` is transiently
        // incomplete (mid-mutation), not absent: skip it for projection but
        // mark the snapshot unsettled so the caller withholds deletes.
        // Panicking here (`block_uri_from_meta`) would kill the projection task
        // entirely. No subtree closure: this reader keys by stable id and never
        // presents a node as a root, so a settled descendant of a half-born
        // node still projects with its own parent link once that parent's meta
        // lands.
        match classify(&tree, node.id) {
            LiveNode::Settled(sid) => carriers.entry(sid).or_default().push(node.id),
            LiveNode::HalfBorn | LiveNode::MetaUnreadable => settled = false,
        }
    }
    let mut blocks: HashMap<String, SnapshotBlock> = HashMap::with_capacity(carriers.len());
    for (sid, nodes) in carriers {
        if nodes.len() > 1 && std::env::var("HOLON_LORO_DUP_DEBUG").is_ok() {
            tracing::warn!("[LORO_DUP] duplicate stable id {sid} in tree at {nodes:?}");
        }
        let Some(node) = row_carrier(&tree, nodes) else {
            continue;
        };
        let parent_tid = get_node_parent(&tree, node);
        let block = read_block_noting(&tree, node, parent_tid, unreadable);
        // The fractional index is the Loro adapter's internal ordering encoding
        // (ADR 0005): captured here for the SQL projection, never on the block.
        // Computed per sibling group so concurrently-created siblings whose
        // peers minted the SAME fi still project DISTINCT keys in Loro's true
        // child order (see `effective_sibling_sort_keys`).
        //
        // A live node with no fractional index (inner `None`) or one absent
        // from its parent's child list (outer `None`) is an ordering-invariant
        // violation (ADR 0005). We MUST NOT fake a `default_sort_key()` ("A0")
        // here: that is the exact historical fi-corruption shape and a
        // fail-loud violation (CLAUDE.md "never fake"). Instead disclose the
        // degraded node loudly and withhold it (like the missing-meta skip
        // above), marking the snapshot unsettled so the caller withholds
        // deletes.
        let key_opt = sibling_keys
            .entry(parent_tid)
            .or_insert_with(|| {
                let siblings = match parent_tid {
                    Some(p) => tree.children(p).unwrap_or_default(),
                    None => tree.roots(),
                };
                let keys = effective_sibling_sort_keys(&tree, &siblings);
                siblings.into_iter().zip(keys).collect()
            })
            .get(&node)
            .cloned();
        let Some(Some(sort_key)) = key_opt else {
            // Torn walk: `get_nodes` is a point-in-time enumeration, but a
            // concurrent commit may delete this node (or an ancestor) before
            // the per-node reads above run. The enumerated `node.parent` is
            // then stale, so the sibling-group lookup misses. That is a benign
            // in-flight delete, NOT an ADR 0005 violation: withhold silently
            // (exactly like the missing-meta skip above) and let the writer's
            // own commit trigger the clean re-projection.
            if node_deleted_now(&tree, node) {
                tracing::debug!(
                    block_id = %block.id,
                    node = ?node,
                    "loro projection: node deleted mid-walk; withholding from \
                     this (unsettled) snapshot"
                );
                settled = false;
                continue;
            }
            tracing::error!(
                block_id = %block.id,
                ?parent_tid,
                node = ?node,
                "loro projection: live node has no fractional index (ADR 0005 \
                 ordering-invariant violation); withholding from snapshot rather \
                 than faking an A0 sort key"
            );
            settled = false;
            continue;
        };
        blocks.insert(block.id.to_string(), SnapshotBlock { block, sort_key });
    }
    (blocks, settled)
}

/// The SQL sort key of one live node: its fractional index, tie-disambiguated
/// within its sibling group exactly as the snapshot projection does. `None`
/// when the node carries no fractional index.
pub(crate) fn node_sort_key(tree: &loro::LoroTree, node: loro::TreeID) -> Option<String> {
    let siblings = match get_node_parent(tree, node) {
        Some(p) => tree.children(p).unwrap_or_default(),
        None => tree.roots(),
    };
    let keys = effective_sibling_sort_keys(tree, &siblings);
    siblings
        .iter()
        .position(|t| *t == node)
        .and_then(|i| keys[i].clone())
}

/// The block uri of `node`'s parent, or the no-parent sentinel for a root.
pub(crate) fn node_parent_uri(
    tree: &loro::LoroTree,
    node: loro::TreeID,
) -> anyhow::Result<EntityUri> {
    match get_node_parent(tree, node) {
        Some(parent) => Ok(block_uri_from_meta(&tree.get_meta(parent)?, parent)),
        None => Ok(EntityUri::no_parent()),
    }
}

/// Effective SQL sort keys for one sibling group, in Loro's true child order
/// (`tree.children`/`tree.roots`). Normally each key IS the node's fractional
/// index — but concurrent peer creates at the same position mint the SAME fi
/// (jitter is 0), and Loro breaks that tie internally by op id, an order the
/// plain fi string loses. Projecting the tied string would collapse SQL to its
/// `ORDER BY sort_key, id` tiebreak — id-string order, random from the user's
/// PoV and divergent from the Loro authority. Tied runs therefore get a
/// `.<position>` suffix in child order; `.` (0x2E) sorts below every fi hex
/// char, so a suffixed key keeps its place relative to every distinctly-keyed
/// sibling (ties share the exact fi string as a common prefix).
fn effective_sibling_sort_keys(
    tree: &loro::LoroTree,
    siblings: &[loro::TreeID],
) -> Vec<Option<String>> {
    // `None` marks a sibling with no fractional index — a live-node ordering
    // invariant violation (ADR 0005). It is propagated (never defaulted to
    // "A0") so the caller can withhold that node and fail loud.
    let fis: Vec<Option<String>> = siblings
        .iter()
        .map(|&tid| tree.fractional_index(tid))
        .collect();
    fis.iter()
        .enumerate()
        .map(|(i, fi)| {
            let fi = fi.as_ref()?;
            let tied = fis
                .iter()
                .filter(|f| f.as_deref() == Some(fi.as_str()))
                .count()
                > 1;
            if tied {
                let run_pos = fis[..i]
                    .iter()
                    .filter(|f| f.as_deref() == Some(fi.as_str()))
                    .count();
                Some(format!("{fi}.{run_pos:06x}"))
            } else {
                Some(fi.clone())
            }
        })
        .collect()
}

/// Reverse-map a changed container (from `doc.diff`) to the tree node that owns
/// it — the deepest `Index::Node` on its container path. A block's content
/// (text) and properties (nested map) live in containers under the node's meta
/// map, so a content/property edit surfaces as a `Map`/`Text` diff on such a
/// container; this recovers the owning `TreeID`. Returns `None` for containers
/// with no tree-node ancestor (not part of the block tree).
fn owning_tree_node(doc: &loro::LoroDoc, cid: &loro::ContainerID) -> Option<loro::TreeID> {
    let path = doc.get_path_to_container(cid)?;
    path.iter().rev().find_map(|(_, idx)| match idx {
        loro::Index::Node(tid) => Some(*tid),
        _ => None,
    })
}

/// Children `TreeID`s of a `TreeParentId` scope in Loro child order (the same
/// order `snapshot_blocks_from_doc_settled` reads for sibling sort keys).
fn children_of_scope(tree: &loro::LoroTree, scope: loro::TreeParentId) -> Vec<loro::TreeID> {
    match scope {
        loro::TreeParentId::Node(pid) => tree.children(pid).unwrap_or_default(),
        loro::TreeParentId::Root => tree.roots(),
        loro::TreeParentId::Deleted | loro::TreeParentId::Unexist => Vec::new(),
    }
}

/// Read ONE live tree node into a `(stable_id, SnapshotBlock)`, sharing the
/// sibling tie-break recompute across a group via `group_keys` (parent scope →
/// {child → sort_key}). Returns `None` — WITHOUT faking an A0 key — when the
/// node is transiently incomplete (missing meta / stable id / fractional
/// index): identical withhold semantics to the full-snapshot reader
/// (`snapshot_blocks_from_doc_settled`), so the caller can mark the pass
/// unsettled and retry.
fn read_one_node_snapshot(
    tree: &loro::LoroTree,
    node: loro::TreeID,
    group_keys: &mut HashMap<loro::TreeParentId, HashMap<loro::TreeID, Option<String>>>,
    unreadable: &mut Vec<UnreadableField>,
) -> Option<(String, SnapshotBlock)> {
    let stable_id = match classify(tree, node) {
        LiveNode::Settled(sid) => sid,
        // Gone mid-batch, or meta not yet landed: `None` withholds it and the
        // caller's unsettled handling reseeds.
        LiveNode::HalfBorn | LiveNode::MetaUnreadable => return None,
    };
    let parent_tid = get_node_parent(tree, node);
    let scope = match parent_tid {
        Some(p) => loro::TreeParentId::Node(p),
        None => loro::TreeParentId::Root,
    };
    let keys = group_keys.entry(scope).or_insert_with(|| {
        let siblings = children_of_scope(tree, scope);
        let ks = effective_sibling_sort_keys(tree, &siblings);
        siblings.into_iter().zip(ks).collect()
    });
    let Some(Some(sort_key)) = keys.get(&node).cloned() else {
        // Torn read: the node (or an ancestor) was deleted by a concurrent
        // commit between the caller's batch capture and this per-node read —
        // a benign in-flight delete, not an ADR 0005 violation. Returning
        // `None` withholds it; the caller's unsettled handling retries.
        if node_deleted_now(tree, node) {
            tracing::debug!(
                block_id = %stable_id,
                node = ?node,
                "loro incremental projection: node deleted mid-batch; withholding"
            );
            return None;
        }
        // A live, non-deleted node whose fractional index has not yet landed in
        // THIS O(changed) observation window. Returning `None` sets the pass
        // `settled=false`, which routes it to the full-snapshot reseed — a
        // DISCLOSED RETRY, not a swallowed failure. The reseed's full-walk
        // reader (`snapshot_blocks_from_doc_settled`) is the AUTHORITATIVE
        // persistent check: if the fi is genuinely missing (a real ADR-0005
        // violation) it still logs ERROR there and fails
        // `inv-no-observed-errors`. A transient mid-mutation fi (the fi op
        // commits microseconds after the node becomes visible) resolves by the
        // reseed and never reaches that ERROR. So WARN here (visible,
        // attributable) and let the reseed be the arbiter of persistence — an
        // incremental first-observation must not itself trip the
        // no-swallowed-errors gate on what is a normal retry window.
        tracing::warn!(
            block_id = %stable_id,
            ?scope,
            node = ?node,
            "loro incremental projection: live node has no fractional index in this \
             O(changed) window; withholding and reseeding (disclosed retry). The \
             full-snapshot reseed is the authoritative persistent-violation check."
        );
        return None;
    };
    let block = read_block_noting(tree, node, parent_tid, unreadable);
    // Key by the SCHEMED id (`block:<stable>`), exactly as the full-snapshot
    // reader keys `blocks` — the `live`/SQL rows use the schemed id. Keying by
    // the bare `stable_id` here would make every update look like a create
    // (live grows unboundedly) and every delete miss its schemed sink row.
    Some((block.id.to_string(), SnapshotBlock { block, sort_key }))
}

/// Incremental block changes from a batch of `PendingChange` facts (drained
/// from the `subscribe_root` event stream), cost proportional to the number of
/// changed nodes, NOT the total tree size. This is the O(changed) replacement
/// for the full-document walk + full-map diff on every commit. It reads only
/// the CURRENT tree state for the named nodes — it never calls `doc.diff`,
/// which checked the shared live doc out and raced concurrent readers.
///
/// Returns `(changed, settled)` where `changed` maps each affected stable id to
/// its new state (`None` = the node was deleted). `settled` is `false` when a
/// touched live node was transiently incomplete (mid-mutation) — the caller
/// discards the incremental result and falls back to a full reseed for that
/// pass (which owns the delete-withhold gate), mirroring the full-snapshot
/// reader's unsettled handling.
///
/// Invariant preservation:
/// * **peer-sibling-order** — any Create/Move/Delete marks its parent scope(s)
///   dirty; every current member of a dirty scope is re-read so the
///   `effective_sibling_sort_keys` tie-break is recomputed for the WHOLE group
///   (a new/removed tied sibling shifts the `.<run_pos>` suffix of its peers).
///   A pure content/property edit touches no scope, so no sibling recompute.
/// * **one row per id** — the facts name nodes, the result names stable ids:
///   each id that a named node carries, or carried at the last read, gets the
///   row of its [`row_carrier`], the node the full reader takes.
/// * **unnamed descendants** — a fact names only the root of a subtree that
///   dies or comes back, so the subtree of each such node is walked.
///
/// `tid_index` maps every live settled node of `doc` to its stable id as of
/// the last settled read.
/// A single owned "dirty fact" extracted from a Loro `subscribe_root` DiffEvent
/// on the committing thread. It names WHAT changed (a tree node create/move/
/// delete, or a content/property sub-container edit) without touching the doc —
/// so the subscribe callback appends these under a mutex with no `doc` access,
/// no re-entrant lock, and crucially no checkout. `project()` drains a batch
/// and reads the CURRENT tree state for the named nodes. This is the O(changed)
/// replacement for `doc.diff(from, to)`, which checked out the shared live doc
/// (to `from`, then `to`, then restored) and raced concurrent readers — the
/// root cause of the flaky `SplitBlock … Block not found`.
#[derive(Debug, Clone)]
pub enum PendingChange {
    Create {
        parent: loro::TreeParentId,
        target: loro::TreeID,
    },
    Move {
        parent: loro::TreeParentId,
        old_parent: loro::TreeParentId,
        target: loro::TreeID,
    },
    Delete {
        old_parent: loro::TreeParentId,
        target: loro::TreeID,
    },
    /// A content (text) or property (map) edit on a node's sub-container; the
    /// owning `TreeID` is recovered at drain time via `owning_tree_node`.
    Container(loro::ContainerID),
}

/// Extract the dirty facts from a `subscribe_root` DiffEvent. A pure function
/// of the event (no `doc` access), safe to call inside the subscribe callback.
///
/// **Checkout events are hard-filtered** (fail-loud): a checkout diff is a
/// backward delta that, consumed as facts, would corrupt `live`. Once the
/// projection stopped calling `doc.diff`, NOTHING checks the global live doc
/// out (all other `fork()`/`fork_at()` are on separate/shared docs), so a
/// Checkout firing here is an invariant breach — drop it and warn.
pub fn extract_pending_changes(event: &loro::event::DiffEvent) -> Vec<PendingChange> {
    if matches!(event.triggered_by, loro::EventTriggerKind::Checkout) {
        tracing::warn!(
            "[LoroProjection] unexpected Checkout DiffEvent on the global doc — ignoring;              no projection path should check the live doc out (would corrupt incremental live)"
        );
        return Vec::new();
    }
    let mut out: Vec<PendingChange> = Vec::new();
    for cd in event.events.iter() {
        match &cd.diff {
            loro::event::Diff::Tree(td) => {
                for item in td.diff.iter() {
                    match &item.action {
                        loro::TreeExternalDiff::Create { parent, .. } => {
                            out.push(PendingChange::Create {
                                parent: *parent,
                                target: item.target,
                            });
                        }
                        loro::TreeExternalDiff::Move {
                            parent, old_parent, ..
                        } => {
                            out.push(PendingChange::Move {
                                parent: *parent,
                                old_parent: *old_parent,
                                target: item.target,
                            });
                        }
                        loro::TreeExternalDiff::Delete { old_parent, .. } => {
                            out.push(PendingChange::Delete {
                                old_parent: *old_parent,
                                target: item.target,
                            });
                        }
                    }
                }
            }
            // A content (text) or property (map) edit on a node's
            // sub-container.
            _ => out.push(PendingChange::Container(cd.target.clone())),
        }
    }
    out
}

pub fn incremental_block_changes(
    doc: &loro::LoroDoc,
    pending: &[PendingChange],
    tid_index: &mut HashMap<loro::TreeID, String>,
) -> anyhow::Result<(HashMap<String, Option<SnapshotBlock>>, bool)> {
    incremental_block_changes_noting(doc, pending, tid_index, &mut Vec::new())
}

/// [`incremental_block_changes`] that appends every typed field it read as
/// its default to `unreadable`.
pub fn incremental_block_changes_noting(
    doc: &loro::LoroDoc,
    pending: &[PendingChange],
    tid_index: &mut HashMap<loro::TreeID, String>,
    unreadable: &mut Vec<UnreadableField>,
) -> anyhow::Result<(HashMap<String, Option<SnapshotBlock>>, bool)> {
    let tree = doc.get_tree(TREE_NAME);

    let mut queue: Vec<loro::TreeID> = Vec::new();
    let mut subtrees: Vec<loro::TreeID> = Vec::new();
    let has_delete = pending
        .iter()
        .any(|change| matches!(change, PendingChange::Delete { .. }));
    let mut dirty_scopes: HashSet<loro::TreeParentId> = HashSet::new();
    for change in pending {
        match change {
            PendingChange::Create { parent, target } => {
                dirty_scopes.insert(*parent);
                subtrees.push(*target);
            }
            PendingChange::Move {
                parent,
                old_parent,
                target,
            } => {
                dirty_scopes.insert(*parent);
                dirty_scopes.insert(*old_parent);
                // A node below a deleted one leaves it by a plain move.
                if has_delete {
                    subtrees.push(*target);
                } else {
                    queue.push(*target);
                }
            }
            PendingChange::Delete { old_parent, target } => {
                dirty_scopes.insert(*old_parent);
                queue.push(*target);
            }
            PendingChange::Container(cid) => queue.extend(owning_tree_node(doc, cid)),
        }
    }
    // An import can delete a node without a fact that names it: one whose
    // ancestor it first puts below a deleted node.
    if has_delete {
        let indexed = |node: &loro::TreeID| tid_index.contains_key(node);
        let dead = crate::stable_id_index::dead_nodes(&tree);
        queue.extend(dead.into_iter().filter(indexed));
    }
    // A structural change in a scope can shift the sibling tie-break key of
    // EVERY current member (peer-sibling-order) — re-read the whole group.
    for scope in &dirty_scopes {
        queue.extend(children_of_scope(&tree, *scope));
    }

    // A subtree that died and came back since the last read has the same live
    // nodes, but a delete also purges their content.
    let mut seen: HashSet<loro::TreeID> = HashSet::new();
    while let Some(node) = subtrees.pop() {
        if seen.insert(node) {
            subtrees.extend(tree.children(node).into_iter().flatten());
        }
    }
    queue.extend(seen.drain());

    let mut settled = true;
    let mut affected: HashSet<String> = HashSet::new();
    while let Some(node) = queue.pop() {
        if !seen.insert(node) {
            continue;
        }
        let (was, is) = if is_node_alive(&tree, node)? {
            let LiveNode::Settled(sid) = classify(&tree, node) else {
                settled = false;
                continue;
            };
            let id = EntityUri::block(&sid).to_string();
            (tid_index.insert(node, id.clone()), Some(id))
        } else {
            (tid_index.remove(&node), None)
        };
        // Its children name it as their parent.
        if was != is {
            queue.extend(tree.children(node).into_iter().flatten());
        }
        affected.extend(was.into_iter().chain(is));
    }

    let mut group_keys: HashMap<loro::TreeParentId, HashMap<loro::TreeID, Option<String>>> =
        HashMap::new();
    let mut changed: HashMap<String, Option<SnapshotBlock>> = HashMap::new();
    for id in affected {
        let carriers = crate::stable_id_index::live_carriers(doc, bare_id(&id));
        let Some(node) = row_carrier(&tree, carriers) else {
            changed.insert(id, None);
            continue;
        };
        match read_one_node_snapshot(&tree, node, &mut group_keys, unreadable) {
            Some((id, snap)) => {
                changed.insert(id, Some(snap));
            }
            None => settled = false,
        }
    }

    Ok((changed, settled))
}

/// Build a `TreeID -> stable id` index over all live nodes. (Re)seeds the
/// incremental projector's index on a full reseed pass so subsequent deletes
/// map even after Loro drops a deleted node's meta.
pub fn build_tid_index(doc: &loro::LoroDoc) -> HashMap<loro::TreeID, String> {
    let tree = doc.get_tree(TREE_NAME);
    let mut index = HashMap::new();
    for node in tree.get_nodes(false) {
        if matches!(
            node.parent,
            loro::TreeParentId::Deleted | loro::TreeParentId::Unexist
        ) {
            continue;
        }
        match classify(&tree, node.id) {
            LiveNode::Settled(sid) => {
                index.insert(node.id, EntityUri::block(&sid).to_string());
            }
            // The index maps a live node to the id a later delete must retract.
            // A node whose STABLE_ID has not landed was never projected, so it
            // has nothing to retract — but this scan runs once per reseed, not
            // per lookup, so the window is cheap enough to disclose.
            LiveNode::HalfBorn => warn_half_born(
                "build_tid_index",
                node.id,
                &format!("{:?}", tree.parent(node.id)),
            ),
            // Gone between enumeration and this read: nothing to index, and
            // nothing survives that a delete could later name.
            LiveNode::MetaUnreadable => {}
        }
    }
    index
}

/// A doc's Lamport height: 1 + the max lamport of any applied op, computed
/// from public API only (frontiers + `ChangeMeta`). This scalar is the ONLY
/// value the E-solid shadow-mesh oracle reads from the SUT (clock sync at
/// fork/sync boundaries); see `multi_peer::clock_parity_spike` for the parity
/// proof and the negative control showing the padding is load-bearing.
pub fn doc_lamport_height(doc: &loro::LoroDoc) -> u32 {
    doc.oplog_frontiers()
        .iter()
        .map(|id| {
            let c = doc.get_change(id).expect("frontier change present");
            c.lamport + (id.counter - c.id.counter) as u32 + 1
        })
        .max()
        .unwrap_or(0)
}

/// Whether `node` is in `tree` and neither it nor an ancestor is deleted: the
/// nodes that `get_nodes(false)` lists. Loro puts only the root of a deleted
/// subtree below `Deleted`.
fn is_node_alive(tree: &loro::LoroTree, node: loro::TreeID) -> anyhow::Result<bool> {
    if !tree.contains(node) {
        return Ok(false);
    }
    let deleted = tree
        .is_node_deleted(&node)
        .map_err(|e| anyhow::anyhow!("reading whether {node:?} is deleted: {e}"))?;
    Ok(!deleted)
}

/// The node whose fields are the row of the id that the live nodes `carriers`
/// carry: the smallest, as the stable-id index resolves it. A mount is a
/// placement record, not a block: the share projection owns its row.
fn row_carrier(
    tree: &loro::LoroTree,
    carriers: impl IntoIterator<Item = loro::TreeID>,
) -> Option<loro::TreeID> {
    carriers
        .into_iter()
        .filter(|&node| !is_mount_node(tree, node))
        .min()
}

/// Compute the depth of a node from its parent chain.
/// Depth 1 = tree root (implicit depth 0 = virtual document root).
fn compute_depth(tree: &loro::LoroTree, parent: loro::TreeParentId) -> usize {
    let mut d = 1;
    let mut current = parent;
    while let loro::TreeParentId::Node(pid) = current {
        d += 1;
        current = tree.parent(pid).unwrap_or(loro::TreeParentId::Root);
    }
    d
}

/// Collect all alive blocks from a shared tree, grafting them into the personal
/// tree hierarchy. Shared tree roots get `mount_parent` as their parent (the
/// mount node's parent in the personal tree), making them appear inline. Deeper
/// nodes keep their internal relationships.
fn collect_shared_tree_blocks(
    shared_tree: &loro::LoroTree,
    mount_parent: EntityUri,
    mount_depth: usize,
    traversal: &holon_api::repository::Traversal,
    result: &mut Vec<Block>,
) {
    for tree_node in shared_tree.get_nodes(false) {
        if matches!(
            tree_node.parent,
            loro::TreeParentId::Deleted | loro::TreeParentId::Unexist
        ) {
            continue;
        }

        // Compute depth relative to mount point: shared root is at mount_depth,
        // children at mount_depth+1, etc.
        let internal_depth = compute_depth(shared_tree, tree_node.parent);
        let total_depth = mount_depth + internal_depth - 1;

        if !traversal.includes_level(total_depth) {
            continue;
        }

        // Shared tree roots get the mount node's parent as their parent_id.
        // That parent is a node in the PERSONAL tree, so its uri comes in
        // pre-resolved — reading it out of `shared_tree` would fail.
        let block = match tree_node.parent {
            loro::TreeParentId::Node(pid) => {
                read_block_from_tree(shared_tree, tree_node.id, Some(pid))
            }
            _ => read_block_from_tree_with_parent(shared_tree, tree_node.id, mount_parent.clone()),
        };
        result.push(block);
    }
}

/// `block`, read from `node`, as its row: a block-share mount carries the
/// fields of the row it projects as.
fn as_row(tree: &loro::LoroTree, node: loro::TreeID, mut block: Block) -> anyhow::Result<Block> {
    if let Some(info) = read_mount_info(tree, node)?
        && mount_is_block_share(&info)?
    {
        crate::shared_tree::fill_block_share_mount_row(&mut block, info.shared_tree_id.as_str());
    }
    Ok(block)
}

/// Read each live `(slot, node)` of one doc into `out[slot]`. A tombstoned
/// node stays `None`: a caller naming a deleted block asked for what is no
/// longer there.
fn read_alive_into(
    doc: &LoroDocument,
    nodes: &[(usize, loro::TreeID)],
    out: &mut [Option<Block>],
) -> Result<(), ApiError> {
    let read = doc
        .with_read(|doc| {
            let tree = doc.get_tree(TREE_NAME);
            nodes
                .iter()
                .map(|&(_, tid)| {
                    is_node_alive(&tree, tid)?
                        .then(|| {
                            as_row(
                                &tree,
                                tid,
                                read_block_from_tree(&tree, tid, get_node_parent(&tree, tid)),
                            )
                        })
                        .transpose()
                })
                .collect::<anyhow::Result<Vec<_>>>()
        })
        .map_err(|e| ApiError::InternalError {
            message: format!("Failed to get blocks: {e:#}"),
        })?;
    for (&(slot, _), block) in nodes.iter().zip(read) {
        out[slot] = block;
    }
    Ok(())
}

/// One sibling level of a tree: the settled children's block uris. A half-born
/// child is withheld rather than erred; unreadable meta on a live child is
/// corruption and fails loud.
fn children_of_node(
    tree: &loro::LoroTree,
    parent: loro::TreeID,
    parent_id: &str,
) -> Result<Vec<String>, ApiError> {
    let mut result = Vec::new();
    for tid in tree.children(parent).unwrap_or_default() {
        match classify(tree, tid) {
            LiveNode::Settled(sid) => result.push(EntityUri::block(&sid).to_string()),
            LiveNode::HalfBorn => warn_half_born("list_children", tid, parent_id),
            LiveNode::MetaUnreadable => {
                return Err(ApiError::InternalError {
                    message: format!("child {tid:?} of {parent_id} has no readable meta"),
                });
            }
        }
    }
    Ok(result)
}

// ============================================================
// LoroBackend
// ============================================================

/// Doc identity, for comparing two resolved targets. Two writes land in the
/// same doc iff their keys are equal.
#[derive(PartialEq, Eq, Debug)]
enum DocKey<'a> {
    Global,
    Layout,
    Shared(&'a str),
}

/// A share whose mount a removal takes off this device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedShare {
    /// What the user knows the share by: the page of a page share, the
    /// mount's own container otherwise.
    pub handle: EntityUri,
    pub shared_tree_id: crate::shared_tree::SharedTreeId,
    pub role: crate::shared_tree::MountRole,
}

impl RemovedShare {
    pub fn exited(&self) -> holon_core::ExitedShare {
        holon_core::ExitedShare {
            handle: self.handle.clone(),
            shared_tree_id: self.shared_tree_id.to_string(),
        }
    }
}

/// Where a resolved write must land. A block's live node lives in exactly one
/// doc: the global tree, the device-local layout tree, or — once pruned at
/// share time — a shared subtree doc. Writing through the wrong doc silently
/// no-ops (or fails `BlockNotFound`), so `resolve_write_target` routes each
/// write to the doc that actually holds the node.
enum WriteTarget {
    Global(loro::TreeID),
    Layout(loro::TreeID),
    Shared {
        shared_tree_id: String,
        doc: Arc<loro::LoroDoc>,
        tree_id: loro::TreeID,
    },
}

impl WriteTarget {
    fn doc_key(&self) -> DocKey<'_> {
        match self {
            WriteTarget::Global(_) => DocKey::Global,
            WriteTarget::Layout(_) => DocKey::Layout,
            WriteTarget::Shared { shared_tree_id, .. } => DocKey::Shared(shared_tree_id),
        }
    }
}

/// Where a *newly created* block must land, resolved by its parent. A child of
/// a shared block is created in the shared doc, not the global doc. Unlike
/// [`WriteTarget`] this carries no TreeID: the parent's TreeID is resolved
/// inside the target doc's tree at write time (via `resolve_parent_tree_id`).
enum ParentWriteTarget {
    Global,
    Layout,
    Shared {
        shared_tree_id: String,
        doc: Arc<loro::LoroDoc>,
    },
}

impl ParentWriteTarget {
    fn doc_key(&self) -> DocKey<'_> {
        match self {
            ParentWriteTarget::Global => DocKey::Global,
            ParentWriteTarget::Layout => DocKey::Layout,
            ParentWriteTarget::Shared { shared_tree_id, .. } => DocKey::Shared(shared_tree_id),
        }
    }
}

/// A resolved parent: the doc the child lands in, plus the parent to resolve
/// INSIDE that doc. The two differ for a mount node — the mount lives in the
/// global tree but stands in for a shared subtree, so a child of the mount
/// belongs under the shared root in the shared doc. Every write that takes a
/// parent (create, batch create, re-parent, positioned move) goes through this
/// one resolution, so structure and content cannot route differently.
struct ParentRoute {
    target: ParentWriteTarget,
    parent: EntityUri,
}

impl ParentRoute {
    fn global(parent: EntityUri) -> Self {
        Self {
            target: ParentWriteTarget::Global,
            parent,
        }
    }

    fn doc_key(&self) -> DocKey<'_> {
        self.target.doc_key()
    }
}

pub struct LoroBackend {
    collab_doc: Arc<LoroDocument>,
    /// The device-local layout doc (`block:__default__` and its descendants).
    /// `None` in the raw-doc constructors used by unit tests and by callers
    /// that address one doc directly; production always attaches it.
    layout_doc: Option<Arc<LoroDocument>>,
    subscribers: ChangeSubscribers<Block>,
    event_log: Arc<Mutex<EventRing<Change<Block>>>>,
    shared_trees: Option<Arc<dyn SharedTreeStore>>,
    mount_cache: MountCache,
    condition_bus: Option<Arc<holon_conditions::ConditionBus>>,
    clock: std::sync::Arc<dyn holon_api::Clock>,
}

impl Clone for LoroBackend {
    fn clone(&self) -> Self {
        Self {
            collab_doc: self.collab_doc.clone(),
            layout_doc: self.layout_doc.clone(),
            subscribers: self.subscribers.clone(),
            event_log: self.event_log.clone(),
            shared_trees: self.shared_trees.clone(),
            mount_cache: self.mount_cache.clone(),
            condition_bus: self.condition_bus.clone(),
            clock: self.clock.clone(),
        }
    }
}

impl LoroBackend {
    /// Share `cache` with every other backend over the same global tree.
    pub fn with_mount_cache(mut self, cache: MountCache) -> Self {
        self.mount_cache = cache;
        self
    }

    /// Where the backend discloses what it finds but must not repair.
    pub fn with_condition_bus(mut self, bus: Arc<holon_conditions::ConditionBus>) -> Self {
        self.condition_bus = Some(bus);
        self
    }

    fn disclose_duplicate_mounts(
        &self,
        doc: &loro::LoroDoc,
        shared_tree_id: &str,
        report: MountReport<'_>,
    ) {
        use holon_conditions::condition_bus::Condition;
        use holon_conditions::condition_bus::ConditionKey;
        use holon_conditions::condition_bus::ConditionKind;
        let (canonical, duplicates) = match report {
            MountReport::Duplicated { canonical, others } => (canonical, others),
            MountReport::Resolved { live_mounts } => {
                tracing::info!(
                    shared_tree_id,
                    live_mounts,
                    "shared tree no longer has more than one live mount"
                );
                if let Some(bus) = &self.condition_bus {
                    bus.clear(&ConditionKey {
                        subject: shared_tree_id.to_string(),
                        kind: ConditionKind::DUPLICATE_MOUNT,
                    });
                }
                return;
            }
        };
        let tree = doc.get_tree(TREE_NAME);
        let name = |node: loro::TreeID| match classify(&tree, node) {
            LiveNode::Settled(sid) => EntityUri::block(&sid).to_string(),
            LiveNode::HalfBorn | LiveNode::MetaUnreadable => format!("{node:?}"),
        };
        let canonical = name(canonical);
        let duplicates: Vec<String> = duplicates.iter().map(|&node| name(node)).collect();
        tracing::error!(
            shared_tree_id,
            %canonical,
            ?duplicates,
            "shared tree has more than one live mount; the smallest TreeID is used"
        );
        if let Some(bus) = &self.condition_bus {
            bus.emit(Condition {
                subject: shared_tree_id.to_string(),
                reason: ConditionKind::DuplicateMount {
                    canonical,
                    duplicates,
                },
            });
        }
    }

    pub fn from_document(
        collab_doc: Arc<LoroDocument>,
        clock: std::sync::Arc<dyn holon_api::Clock>,
    ) -> Self {
        Self {
            collab_doc,
            layout_doc: None,
            subscribers: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            event_log: Arc::new(Mutex::new(EventRing::new(DEFAULT_EVENT_RING_CAPACITY))),
            shared_trees: None,
            mount_cache: MountCache::default(),
            condition_bus: None,
            clock,
        }
    }

    /// Attach the device-local layout doc. Reads probe it before the global
    /// tree and creates route into it by parent (see
    /// [`Self::resolve_write_target`] /
    /// [`Self::resolve_write_target_for_parent`]).
    pub fn with_layout_doc(mut self, layout_doc: Arc<LoroDocument>) -> Self {
        self.layout_doc = Some(layout_doc);
        self
    }

    /// Attach a shared tree store for mount-node traversal.
    /// When set, get_block/get_all_blocks/list_children transparently follow
    /// mount nodes into shared tree LoroDocs.
    pub fn with_shared_trees(mut self, store: Arc<dyn SharedTreeStore>) -> Self {
        self.shared_trees = Some(store);
        self
    }

    pub fn set_shared_trees(&mut self, store: Arc<dyn SharedTreeStore>) {
        self.shared_trees = Some(store);
    }

    pub fn doc_id(&self) -> &str {
        self.collab_doc.doc_id()
    }

    /// A cheap monotone version of the collab doc, the one doc
    /// [`Self::projected_blocks`] reads: the sum of its oplog version-vector
    /// counters. It grows on every applied op, local or imported, also on an
    /// import whose Lamport stamps lie below the doc's own, which
    /// [`doc_lamport_height`] misses. Pollers use it to skip a full tree walk
    /// while nothing has changed.
    pub fn change_version(&self) -> Result<u64, ApiError> {
        self.collab_doc
            .with_read(|doc| {
                // A checkout changes the state but not the oplog counters.
                assert!(
                    !doc.is_detached(),
                    "change_version: doc '{}' is checked out to an old version",
                    self.collab_doc.doc_id()
                );
                Ok(doc
                    .oplog_vv()
                    .values()
                    .map(|counter| {
                        u64::try_from(*counter).expect("a version-vector counter is never negative")
                    })
                    .sum())
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("change_version: {e:#}"),
            })
    }

    pub fn collab_for_test(&self) -> Arc<LoroDocument> {
        self.collab_doc.clone()
    }

    fn now_millis(&self) -> i64 {
        self.clock.now_millis()
    }

    pub(crate) fn emit_change(&self, change: Change<Block>) {
        self.event_log.lock().unwrap().push(change.clone());
        let batch = vec![change];
        let subscribers = self.subscribers.clone();
        tokio::spawn(async move {
            let mut subscribers = subscribers.lock().await;
            deliver_to_subscribers(&mut subscribers, batch).await;
        });
    }

    // -- Schema initialization --

    pub async fn initialize_schema(collab_doc: &LoroDocument) -> Result<(), ApiError> {
        collab_doc
            .with_write(WriteOrigin::SchemaInit, |doc| {
                let tree = doc.get_tree(TREE_NAME);
                tree.enable_fractional_index(0);

                let meta = doc.get_map("_meta");
                meta.insert("_schema_version", loro::LoroValue::from(2i64))?;

                Ok(())
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to initialize schema: {}", e),
            })
    }

    // -- Extra public methods used by callers --

    pub async fn find_block_by_uuid(&self, uuid: &str) -> Result<Option<String>, ApiError> {
        self.collab_doc
            .with_read(|doc| {
                let tree = doc.get_tree(TREE_NAME);
                for tree_node in tree.get_nodes(false) {
                    if matches!(
                        tree_node.parent,
                        loro::TreeParentId::Deleted | loro::TreeParentId::Unexist
                    ) {
                        continue;
                    }
                    let meta = tree.get_meta(tree_node.id)?;
                    let properties = read_properties_from_meta(&meta);
                    if let Some(Value::String(prop_uuid)) = properties.get("ID")
                        && prop_uuid == uuid
                    {
                        return Ok(Some(tree_id_to_uri(tree_node.id).to_string()));
                    }
                }
                Ok(None)
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to find block by UUID: {}", e),
            })
    }

    /// The attached layout doc. Every caller reaches it through a
    /// `WriteTarget::Layout` / `ParentWriteTarget::Layout` this backend itself
    /// minted, and only an attached layout doc can mint one — so a `None` here
    /// is a routing bug, not a configuration a caller can hit.
    fn layout_doc(&self) -> &Arc<LoroDocument> {
        self.layout_doc
            .as_ref()
            .expect("a Layout write target was resolved without an attached layout doc")
    }

    /// A writable wrapper over the layout doc. `from_existing` re-wraps the
    /// SAME inner `Arc<LoroDoc>`, so the wrapper shares the layout doc's
    /// boundary lock — the rationale `target_doc` gives for its global arm.
    fn layout_writer(&self) -> LoroDocument {
        let layout = self.layout_doc();
        // ALLOW(loro_doc_escape): re-wrapped under the same boundary lock.
        LoroDocument::from_existing(layout.doc(), layout.doc_id())
    }

    /// The layout doc's live node for `id`, if the layout doc holds one.
    fn resolve_layout(&self, id: &str) -> Option<WriteTarget> {
        let layout = self.layout_doc.as_ref()?;
        // ALLOW(entity_uri_from_raw): backend string-id resolve surface
        // (accepts both id formats)
        let needle = EntityUri::from_raw(id).id().to_string();
        layout
            .with_read(|doc| Ok(crate::stable_id_index::lookup(doc, &needle)))
            // ALLOW(ok): `Option<WriteTarget>` is this probe's contract — the
            // `with_read` error is a lock diagnostic the callers already treat
            // as "not in the layout doc" and then resolve elsewhere.
            .ok()
            .flatten()
            .map(WriteTarget::Layout)
    }

    /// Does `id` name a live node in ANY doc this backend routes over — the
    /// global tree, the layout doc, or a shared subtree?
    ///
    /// The authority predicate for "is this block under Loro's control", as
    /// distinct from `resolve_to_tree_id`, which answers only for the global
    /// tree. A create-idempotence guard asking the global-only question would
    /// mint a second node for a block the layout doc already holds.
    pub async fn is_live_anywhere(&self, id: &str) -> bool {
        self.is_live_anywhere_sync(id)
    }

    /// Synchronous twin of [`Self::is_live_anywhere`].
    pub fn is_live_anywhere_sync(&self, id: &str) -> bool {
        !matches!(
            self.resolve_write_target_sync(id),
            Err(ApiError::BlockNotFound { .. })
        )
    }

    /// Does a DELETED node carrying `id` exist in the global or layout tree?
    ///
    /// The complement of [`Self::is_live_anywhere_sync`]: both answer "not
    /// live", but a tombstone means the authority once held the block and let
    /// it go, while neither means the authority never knew it. Scans
    /// `get_nodes(true)` (deleted included) under the doc-boundary lock:
    /// O(tree).
    pub fn has_tombstoned_node(&self, id: &EntityUri) -> Result<bool, ApiError> {
        let docs = std::iter::once(&self.collab_doc).chain(self.layout_doc.as_ref());
        for wrapper in docs {
            let found = wrapper
                .with_read(|doc| {
                    let tree = doc.get_tree(TREE_NAME);
                    for node in tree.get_nodes(true) {
                        let meta = tree
                            .get_meta(node.id)
                            .map_err(|e| anyhow::anyhow!("get_meta({:?}): {e}", node.id))?;
                        if crate::settled_read::read_stable_id(&meta).as_deref() != Some(id.id()) {
                            continue;
                        }
                        if tree
                            .is_node_deleted(&node.id)
                            .map_err(|e| anyhow::anyhow!("is_node_deleted({:?}): {e}", node.id))?
                        {
                            return Ok(true);
                        }
                    }
                    Ok(false)
                })
                .map_err(|e| ApiError::InternalError {
                    message: format!("has_tombstoned_node({id}): {e:#}"),
                })?;
            if found {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Route a write for block `id` to the doc that holds its live node.
    ///
    /// Layout doc first (a bounded walk that settles the device-local ids),
    /// then the global tree, then — on a global miss or a stale tombstoned
    /// candidate — the shared subtree docs. A shared block's stable id is
    /// absent from the global tree (its subtree was pruned at share time), so
    /// the global resolver returns `None`; TreeIDs are globally unique
    /// (peer+counter), so a stale global TreeID is still a valid key to probe
    /// the shared docs with.
    async fn resolve_write_target(&self, id: &str) -> Result<WriteTarget, ApiError> {
        self.resolve_write_target_sync(id)
    }

    /// Synchronous twin of [`Self::resolve_write_target`]: the whole resolve is
    /// a cache probe plus tree walks under the doc lock, never I/O.
    fn resolve_write_target_sync(&self, id: &str) -> Result<WriteTarget, ApiError> {
        self.under_main_guard(|| self.resolve_write_target_guarded(id))
    }

    /// Run a lookup that asks the main document and then the shares while the
    /// main document cannot change: a page that moves between the two is
    /// found in one of them.
    fn under_main_guard<R>(
        &self,
        lookup: impl FnOnce() -> Result<R, ApiError>,
    ) -> Result<R, ApiError> {
        self.collab_doc
            .with_read(|_| Ok(lookup()))
            .map_err(|e| ApiError::InternalError {
                message: format!("look up a block in the main document and the shares: {e:#}"),
            })?
    }

    fn resolve_write_target_guarded(&self, id: &str) -> Result<WriteTarget, ApiError> {
        if let Some(target) = self.resolve_layout(id) {
            return Ok(target);
        }
        // ALLOW(entity_uri_from_raw): backend string-id resolve surface
        let stable_id = EntityUri::from_raw(id).id().to_string();
        if let Some(tree_id) = self.find_tree_id_by_stable_id_sync(&stable_id) {
            return Ok(WriteTarget::Global(tree_id));
        }
        if let Some(tree_id) = self.resolve_to_tree_id_sync(id) {
            let alive_global = self
                .collab_doc
                .with_read(|doc| is_node_alive(&doc.get_tree(TREE_NAME), tree_id))
                .map_err(|e| ApiError::InternalError {
                    message: format!("resolve_write_target: read global tree failed: {e:#}"),
                })?;
            if alive_global {
                return Ok(WriteTarget::Global(tree_id));
            }
            if let Some(target) = self.scan_shared_for_tree_id(tree_id)? {
                return Ok(target);
            }
        }

        if let Some(target) = self.shared_target_by_stable_id(id)? {
            return Ok(target);
        }

        Err(ApiError::BlockNotFound { id: id.to_string() })
    }

    /// The doc and node that hold `id`, by the same route every write takes,
    /// so a cell's container lives where the structural writes land.
    pub(crate) fn resolve_node(
        &self,
        id: &str,
    ) -> Result<(Arc<loro::LoroDoc>, loro::TreeID), ApiError> {
        let target = self.resolve_write_target_sync(id)?;
        let (doc, tree_id) = self.target_doc(&target);
        // ALLOW(loro_doc_escape): the cell backings' retained container
        // handles read single containers of already-born blocks.
        Ok((doc.doc(), tree_id))
    }

    /// One sibling level inside a non-global doc (a shared subtree, or the
    /// layout). A half-born child is withheld rather than erred, exactly as the
    /// global path does.
    fn children_in_doc(
        &self,
        doc: &Arc<loro::LoroDoc>,
        parent: loro::TreeID,
        parent_id: &str,
    ) -> Result<Vec<String>, ApiError> {
        children_of_node(&doc.get_tree(TREE_NAME), parent, parent_id)
    }

    /// Every live block in the layout doc, at the depths `traversal` admits.
    /// Empty when no layout doc is attached.
    fn layout_blocks(
        &self,
        traversal: &holon_api::repository::Traversal,
    ) -> Result<Vec<Block>, ApiError> {
        let Some(layout) = self.layout_doc.as_ref() else {
            return Ok(Vec::new());
        };
        layout
            .with_read(|doc| {
                let tree = doc.get_tree(TREE_NAME);
                let mut blocks = Vec::new();
                for tree_node in tree.get_nodes(false) {
                    if matches!(
                        tree_node.parent,
                        loro::TreeParentId::Deleted | loro::TreeParentId::Unexist
                    ) {
                        continue;
                    }
                    if !traversal.includes_level(compute_depth(&tree, tree_node.parent)) {
                        continue;
                    }
                    let parent_tid = match tree_node.parent {
                        loro::TreeParentId::Node(pid) => Some(pid),
                        _ => None,
                    };
                    blocks.push(read_block_from_tree(&tree, tree_node.id, parent_tid));
                }
                Ok(blocks)
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to read the layout doc's blocks: {e:#}"),
            })
    }

    /// The layout doc's children of `parent`, read under its boundary lock.
    fn children_in_layout(
        &self,
        parent: loro::TreeID,
        parent_id: &str,
    ) -> Result<Vec<String>, ApiError> {
        self.layout_doc()
            .with_read(|doc| {
                children_of_node(&doc.get_tree(TREE_NAME), parent, parent_id)
                    .map_err(|e| anyhow::anyhow!("{e:?}"))
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("list_children({parent_id}) in the layout doc: {e:#}"),
            })
    }

    /// The shared doc holding `id`, or `None` when the global tree does (or
    /// nothing does). Same probe order as [`Self::resolve_write_target`], but
    /// "found nowhere" is not an error: readers that own a richer failure
    /// message (or a legitimate empty answer) resolve their own way afterwards.
    async fn shared_read_target(
        &self,
        id: &str,
    ) -> Result<Option<(Arc<loro::LoroDoc>, loro::TreeID)>, ApiError> {
        let target = match self.resolve_write_target(id).await {
            Ok(target) => target,
            Err(ApiError::BlockNotFound { .. }) => return Ok(None),
            Err(e) => return Err(e),
        };
        Ok(match target {
            WriteTarget::Global(_) | WriteTarget::Layout(_) => None,
            WriteTarget::Shared { doc, tree_id, .. } => Some((doc, tree_id)),
        })
    }

    /// Find the shared doc whose tree holds `tree_id` as a live node.
    fn scan_shared_for_tree_id(
        &self,
        tree_id: loro::TreeID,
    ) -> Result<Option<WriteTarget>, ApiError> {
        let Some(store) = self.shared_trees.as_ref() else {
            return Ok(None);
        };
        for shared_tree_id in store.shared_tree_ids() {
            let Some(doc) = store.get_shared_doc(&shared_tree_id) else {
                continue;
            };
            let alive = is_node_alive(&doc.get_tree(TREE_NAME), tree_id).map_err(|e| {
                ApiError::InternalError {
                    message: format!("reading shared tree {shared_tree_id} failed: {e:#}"),
                }
            })?;
            if alive {
                return Ok(Some(WriteTarget::Shared {
                    shared_tree_id,
                    doc,
                    tree_id,
                }));
            }
        }
        Ok(None)
    }

    /// The first loaded shared doc whose stable-id index holds `id`, at that
    /// doc's canonical carrier.
    fn shared_target_by_stable_id(&self, id: &str) -> Result<Option<WriteTarget>, ApiError> {
        let Some(store) = self.shared_trees.as_ref() else {
            return Ok(None);
        };
        #[cfg(test)]
        crate::iroh_advertiser::holds::at_share_lookup(&self.collab_doc);
        // ALLOW(entity_uri_from_raw): backend string-id resolve surface
        // (accepts both id formats)
        let uri = EntityUri::from_raw(id);
        for shared_tree_id in store.shared_tree_ids() {
            let Some(doc) = store.get_shared_doc(&shared_tree_id) else {
                continue;
            };
            let tree_id = LoroDocument::from_existing(doc.clone(), shared_tree_id.clone())
                .find_by_stable_id(uri.id())
                .map_err(|e| ApiError::InternalError {
                    message: format!("look up {id} in shared tree {shared_tree_id}: {e:#}"),
                })?;
            if let Some(tree_id) = tree_id {
                return Ok(Some(WriteTarget::Shared {
                    shared_tree_id,
                    doc,
                    tree_id,
                }));
            }
        }
        Ok(None)
    }

    /// Wrap the resolved target's doc in a `LoroDocument` for writing. Both
    /// arms use `from_existing` to reuse the already-configured inner
    /// `Arc<LoroDoc>` (the shared doc's text styles were latched at accept;
    /// re-`configure` via `LoroDocument::new` would corrupt them). A bare
    /// `doc.commit()` inside `with_write` fires the shared doc's
    /// already-attached save/sync/projection workers, so routed writes need
    /// no extra outbound plumbing.
    fn target_doc(&self, target: &WriteTarget) -> (LoroDocument, loro::TreeID) {
        match target {
            WriteTarget::Global(tree_id) => (
                LoroDocument::from_existing(self.collab_doc.doc(), self.collab_doc.doc_id()),
                *tree_id,
            ),
            WriteTarget::Layout(tree_id) => (self.layout_writer(), *tree_id),
            WriteTarget::Shared {
                shared_tree_id,
                doc,
                tree_id,
            } => (
                LoroDocument::from_existing(doc.clone(), shared_tree_id.clone()),
                *tree_id,
            ),
        }
    }

    /// Wrap the doc that owns a to-be-created child (the parent's doc) for
    /// writing. The global arm reuses `collab_doc`; the shared arm reuses the
    /// already-configured shared `Arc<LoroDoc>` (same `from_existing` rationale
    /// as [`Self::target_doc`]).
    fn parent_doc(&self, target: &ParentWriteTarget) -> LoroDocument {
        match target {
            ParentWriteTarget::Global => {
                LoroDocument::from_existing(self.collab_doc.doc(), self.collab_doc.doc_id())
            }
            ParentWriteTarget::Layout => self.layout_writer(),
            ParentWriteTarget::Shared {
                shared_tree_id,
                doc,
            } => LoroDocument::from_existing(doc.clone(), shared_tree_id.clone()),
        }
    }

    /// Is the resolved node a mount node (a pointer into a shared subtree)?
    /// Mounts are not editable content — editing or deleting one is an unshare
    /// concern; moving it is placement — so content writers reject them.
    fn target_is_mount(&self, target: &WriteTarget) -> Result<bool, ApiError> {
        match target {
            WriteTarget::Global(tree_id) => self
                .collab_doc
                .with_read(|doc| Ok(is_mount_node(&doc.get_tree(TREE_NAME), *tree_id)))
                .map_err(|e| ApiError::InternalError {
                    message: format!("mount-node check (global) failed: {e}"),
                }),
            // The layout doc holds the bundled UI shell alone; a mount there
            // would be a shared subtree grafted into device-local state, which
            // nothing can create.
            WriteTarget::Layout(_) => Ok(false),
            WriteTarget::Shared { doc, tree_id, .. } => {
                Ok(is_mount_node(&doc.get_tree(TREE_NAME), *tree_id))
            }
        }
    }

    /// The global-tree mount that PLACES `target`, when `target` is the root of
    /// a page share. A page share keeps the page's identity on both peers: the
    /// page's fields live in the shared doc, while where it hangs is this
    /// device's own mount node (the Overlay proposal's placement record). So
    /// the page's parent is read from, and a move of the page is written to,
    /// the mount — never the shared doc.
    ///
    /// `None` for every other target, including a block share's root, which
    /// sits under the synthetic container its mount projects as.
    fn placement_mount(&self, target: &WriteTarget) -> Result<Option<loro::TreeID>, ApiError> {
        Ok(self.placing_mount(target)?.map(|(mount, _)| mount))
    }

    /// [`Self::placement_mount`] with the mount's record. Whether the root is a
    /// page is the share kind recorded on the mount when the share was made,
    /// never the root's current `Page` tag.
    fn placing_mount(
        &self,
        target: &WriteTarget,
    ) -> Result<Option<(loro::TreeID, crate::shared_tree::MountInfo)>, ApiError> {
        let WriteTarget::Shared {
            shared_tree_id,
            doc,
            tree_id,
        } = target
        else {
            return Ok(None);
        };
        if get_node_parent(&doc.get_tree(TREE_NAME), *tree_id).is_some() {
            return Ok(None);
        }
        let placed = self
            .collab_doc
            .with_read(|global| {
                let tree = global.get_tree(TREE_NAME);
                Ok(crate::shared_tree::find_mount_node(&tree, shared_tree_id)
                    .map(|mount| read_mount_info(&tree, mount).map(|info| (mount, info)))
                    .transpose()?)
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("placement_mount: read global tree failed: {e}"),
            })?;
        let Some((mount, info)) = placed else {
            let recorded = crate::shared_tree::read_share_record(doc).map_err(|e| {
                ApiError::InvalidOperation {
                    message: format!("shared tree {shared_tree_id}'s share record: {e:#}"),
                }
            })?;
            return match recorded {
                Some(crate::shared_tree::ShareKind::Page { root }) => {
                    Err(ApiError::InvalidOperation {
                        message: format!(
                            "shared tree {shared_tree_id} shares page {root}, but no mount in this \
                             device's tree places it — the share is loaded without its placement \
                             record"
                        ),
                    })
                }
                _ => Ok(None),
            };
        };
        let info = info.ok_or_else(|| ApiError::InvalidOperation {
            message: format!("mount {mount:?} of shared tree {shared_tree_id} has no mount record"),
        })?;
        let kind = info.kind().map_err(|e| ApiError::InvalidOperation {
            message: format!("{e:#}"),
        })?;
        Ok(match kind {
            crate::shared_tree::ShareKind::Page { .. } => Some((mount, info)),
            crate::shared_tree::ShareKind::Block => None,
        })
    }

    /// Whether removing `id` is refused for a share or takes a share off this
    /// device.
    pub async fn removal_touches_share(&self, id: &str) -> Result<bool, ApiError> {
        let target = match self.resolve_write_target(id).await {
            Ok(target) => target,
            Err(ApiError::BlockNotFound { .. }) => return Ok(false),
            Err(e) => return Err(e),
        };
        Ok(!self.shares_removed_with(&target, id)?.is_empty())
    }

    /// Whether `id` is the root of a page share on this device, of either
    /// side. Only a delete removes one: a recipient's leaves the share, an
    /// owner's revokes it.
    pub async fn is_page_share_root(&self, id: &str) -> Result<bool, ApiError> {
        match self.resolve_write_target(id).await {
            Ok(target) => Ok(self.placing_mount(&target)?.is_some()),
            Err(ApiError::BlockNotFound { .. }) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The side of the share `info` records, which only a mount written before
    /// sides were recorded lacks.
    fn mount_role(
        info: &crate::shared_tree::MountInfo,
        handle: &EntityUri,
    ) -> Result<crate::shared_tree::MountRole, ApiError> {
        info.role.ok_or_else(|| ApiError::InvalidOperation {
            message: format!(
                "{handle} is shared. Unshare it first, which keeps it on this device. Holon does \
                 not delete it now, because this device has no record whether it owns the share \
                 or joined it."
            ),
        })
    }

    /// Fail when the layout or shared doc holding `target` holds a mount at or
    /// under it: mounts are created in the global tree only, and a share never
    /// holds another share.
    fn assert_no_mount_outside_global(
        &self,
        target: &WriteTarget,
        id: &str,
    ) -> Result<(), ApiError> {
        let (mounts, doc) = match target {
            WriteTarget::Global(_) => return Ok(()),
            WriteTarget::Layout(node) => (
                self.layout_doc()
                    .with_read(|doc| {
                        Ok(crate::shared_tree::mounts_in_subtree(
                            &doc.get_tree(TREE_NAME),
                            *node,
                        ))
                    })
                    .map_err(|e| ApiError::InternalError {
                        message: format!("read the layout doc under {id}: {e:#}"),
                    })?,
                "the layout doc".to_string(),
            ),
            WriteTarget::Shared {
                shared_tree_id,
                doc,
                tree_id,
            } => (
                crate::shared_tree::mounts_in_subtree(&doc.get_tree(TREE_NAME), *tree_id),
                format!("shared tree {shared_tree_id}"),
            ),
        };
        match mounts.first() {
            None => Ok(()),
            Some((_, info)) => Err(ApiError::InternalError {
                message: format!(
                    "{id} in {doc} is or holds a mount of shared tree {}, but mounts live in the \
                     global tree only",
                    info.shared_tree_id
                ),
            }),
        }
    }

    /// Every share whose mount a removal of `id` takes off this device: the
    /// share placing `id` when `id` is a shared page, else every mount at or
    /// under `id` in the global tree, of either kind and on either side.
    fn shares_removed_with(
        &self,
        target: &WriteTarget,
        id: &str,
    ) -> Result<Vec<RemovedShare>, ApiError> {
        self.assert_no_mount_outside_global(target, id)?;
        if let Some((_, info)) = self.placing_mount(target)? {
            // ALLOW(entity_uri_from_raw): id &str backend API param (accepts
            // both id formats)
            let handle = EntityUri::from_raw(id);
            let role = Self::mount_role(&info, &handle)?;
            return Ok(vec![RemovedShare {
                handle,
                shared_tree_id: info.shared_tree_id,
                role,
            }]);
        }
        let WriteTarget::Global(root) = target else {
            return Ok(Vec::new());
        };
        self.collab_doc
            .with_read(|doc| {
                let tree = doc.get_tree(TREE_NAME);
                let mut shares = Vec::new();
                for (node, info) in crate::shared_tree::mounts_in_subtree(&tree, *root) {
                    let handle = match info.kind()? {
                        crate::shared_tree::ShareKind::Page { root: page } => {
                            EntityUri::block(page)
                        }
                        crate::shared_tree::ShareKind::Block => {
                            block_uri_from_meta(&tree.get_meta(node)?, node)
                        }
                    };
                    let role = Self::mount_role(&info, &handle)?;
                    shares.push(RemovedShare {
                        handle,
                        shared_tree_id: info.shared_tree_id,
                        role,
                    });
                }
                Ok(shares)
            })
            .map_err(|e| ApiError::InvalidOperation {
                message: format!("the shares removed with {id}: {e:#}"),
            })
    }

    /// Delete `id`, taking every share whose mount the delete removes off this
    /// device first: a received share is left (the owner's data stays), a
    /// share this device made is revoked (its recipients lose it). Returns the
    /// shares exited. The ONE way a mount leaves this device;
    /// `delete_block` refuses to remove one.
    ///
    /// The exits cannot be undone, so every check that can refuse runs before
    /// the first of them. An error after one names what was already exited.
    pub async fn delete_exiting_shares(
        &self,
        id: &str,
        root: crate::shared_tree::ExitRoot,
    ) -> Result<Vec<RemovedShare>, ApiError> {
        let target = match self.resolve_write_target(id).await {
            Ok(target) => target,
            Err(ApiError::BlockNotFound { .. }) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let shares = self.shares_removed_with(&target, id)?;
        if shares.is_empty() {
            self.delete_block(id).await?;
            return Ok(shares);
        }
        let exit = self.share_exit(id, &shares)?;
        for (exited, share) in shares.iter().enumerate() {
            if let Err(e) = exit.exit(&share.shared_tree_id, root).await {
                return Err(Self::stopped_after_exits(
                    id,
                    &shares[..exited],
                    format!("exit the share of {}: {e:#}", share.handle),
                ));
            }
        }
        if let Err(e) = self.delete_block(id).await {
            return Err(Self::stopped_after_exits(id, &shares, e.to_string()));
        }
        Ok(shares)
    }

    /// The error of a [`Self::delete_exiting_shares`] that stopped after
    /// exiting `exited`.
    fn stopped_after_exits(id: &str, exited: &[RemovedShare], cause: String) -> ApiError {
        if exited.is_empty() {
            return ApiError::InternalError { message: cause };
        }
        let names: Vec<&str> = exited.iter().map(|s| s.handle.as_str()).collect();
        ApiError::InternalError {
            message: format!(
                "deleting {id} took the share(s) of {} off this device, which cannot be undone, \
                 but {id} itself was not deleted: {cause}; delete {id} again to finish",
                names.join(", ")
            ),
        }
    }

    /// The side of the share `id` is a handle on: a shared page, or a mount of
    /// either kind. `None` when `id` is no share's handle.
    pub async fn share_handle(
        &self,
        id: &str,
    ) -> Result<Option<crate::shared_tree::MountRole>, ApiError> {
        let target = match self.resolve_write_target(id).await {
            Ok(target) => target,
            Err(ApiError::BlockNotFound { .. }) => return Ok(None),
            Err(e) => return Err(e),
        };
        // ALLOW(entity_uri_from_raw): id &str backend API param (accepts both
        // id formats)
        let handle = EntityUri::from_raw(id);
        self.assert_no_mount_outside_global(&target, id)?;
        if let Some((_, info)) = self.placing_mount(&target)? {
            return Self::mount_role(&info, &handle).map(Some);
        }
        let WriteTarget::Global(node) = target else {
            return Ok(None);
        };
        let info = self
            .collab_doc
            .with_read(|doc| Ok(read_mount_info(&doc.get_tree(TREE_NAME), node)?))
            .map_err(|e| ApiError::InternalError {
                message: format!("is {id} a share's mount: {e:#}"),
            })?;
        info.map(|info| Self::mount_role(&info, &handle))
            .transpose()
    }

    /// Refuse removing `id` when it is or holds a share's mount: removing one
    /// takes the share off this device, which only
    /// [`Self::delete_exiting_shares`] does.
    fn refuse_removing_shares(&self, target: &WriteTarget, id: &str) -> Result<(), ApiError> {
        let shares = self.shares_removed_with(target, id)?;
        if shares.is_empty() {
            return Ok(());
        }
        let names: Vec<&str> = shares.iter().map(|s| s.handle.as_str()).collect();
        Err(ApiError::InvalidOperation {
            message: format!(
                "{id} is or holds a share ({}), so this op cannot remove it; delete {id} to \
                 leave a share you received or revoke one you made",
                names.join(", ")
            ),
        })
    }

    /// The share backend that takes `shares` off this device.
    fn share_exit(
        &self,
        id: &str,
        shares: &[RemovedShare],
    ) -> Result<Arc<dyn crate::shared_tree::ShareExit>, ApiError> {
        self.shared_trees
            .as_ref()
            .and_then(|store| store.exit())
            .ok_or_else(|| ApiError::InvalidOperation {
                message: format!(
                    "removing {id} takes the share of {} off this device, but no share backend \
                     is attached to exit it through",
                    shares[0].handle
                ),
            })
    }

    /// Where a mount sits in the global tree: its parent's uri and its stable
    /// id.
    fn mount_placement(&self, mount: loro::TreeID) -> Result<(EntityUri, EntityUri), ApiError> {
        self.collab_doc
            .with_read(|doc| {
                let tree = doc.get_tree(TREE_NAME);
                Ok((
                    node_parent_uri(&tree, mount)?,
                    block_uri_from_meta(&tree.get_meta(mount)?, mount),
                ))
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("mount_placement: read global tree failed: {e}"),
            })
    }

    /// The node a structural move of `id` relocates, and the uri that node
    /// answers to in its own doc: `id` itself, or — for a page-share root — the
    /// mount that places it. A mount itself moves: moving it is placement.
    async fn resolve_move_subject(
        &self,
        id: &EntityUri,
    ) -> Result<(WriteTarget, EntityUri), ApiError> {
        let target = self.resolve_write_target(id.as_str()).await?;
        match self.placement_mount(&target)? {
            Some(mount) => {
                let (_, mount_uri) = self.mount_placement(mount)?;
                Ok((WriteTarget::Global(mount), mount_uri))
            }
            None => Ok((target, id.clone())),
        }
    }

    /// Resolve a write target for a content/field edit and reject writes to a
    /// mount node. Centralized here so every routed content writer inherits the
    /// mount guard; reads call [`Self::resolve_write_target`] directly and may
    /// still resolve a mount node (reads of a mount are harmless).
    async fn resolve_write_target_checked(&self, id: &str) -> Result<WriteTarget, ApiError> {
        let target = self.resolve_write_target(id).await?;
        if self.target_is_mount(&target)? {
            return Err(ApiError::InvalidOperation {
                message: "This is the place of a shared block. Edit the block in Holon. A change \
                          in its file is still in the file."
                    .to_string(),
            });
        }
        Ok(target)
    }

    /// Resolve the doc a to-be-created child must land in, by its parent —
    /// except for the layout ROOT, which is the one block no parent can place:
    /// `block:__default__` is parented at the tree root, so `child` is what
    /// says it belongs in the layout doc. Its descendants then follow their
    /// parent there like any other child.
    ///
    /// `no_parent`/sentinel → the global doc (roots live globally). A mount
    /// node → the shared doc it stands for, with the shared root as the
    /// effective parent (see [`Self::route_through_mount`]). Otherwise probe
    /// the parent's owning doc exactly as [`Self::resolve_write_target`] does
    /// (layout, then global, then shared by stale TreeID, then shared by stable
    /// id). A parent found nowhere falls back to Global: it may be seeded later
    /// in the same batch, and `resolve_parent_tree_id`'s tree-walk covers that
    /// (or errors loudly there).
    async fn resolve_write_target_for_parent(
        &self,
        parent: &EntityUri,
        child: Option<&EntityUri>,
    ) -> Result<ParentRoute, ApiError> {
        self.resolve_write_target_for_parent_sync(parent, child)
    }

    /// Synchronous twin of [`Self::resolve_write_target_for_parent`].
    fn resolve_write_target_for_parent_sync(
        &self,
        parent: &EntityUri,
        child: Option<&EntityUri>,
    ) -> Result<ParentRoute, ApiError> {
        self.under_main_guard(|| self.resolve_parent_route_guarded(parent, child))
    }

    fn resolve_parent_route_guarded(
        &self,
        parent: &EntityUri,
        child: Option<&EntityUri>,
    ) -> Result<ParentRoute, ApiError> {
        let child_is_layout_root =
            child.is_some_and(|c| c.as_str() == holon_api::DEFAULT_DOC_BLOCK_ID);
        if self.layout_doc.is_some() && child_is_layout_root {
            return Ok(ParentRoute {
                target: ParentWriteTarget::Layout,
                parent: parent.clone(),
            });
        }
        if parent.is_no_parent() || parent.is_sentinel() {
            return Ok(ParentRoute::global(parent.clone()));
        }
        if self.resolve_layout(parent.as_str()).is_some() {
            return Ok(ParentRoute {
                target: ParentWriteTarget::Layout,
                parent: parent.clone(),
            });
        }
        if let Some(tree_id) = self.resolve_to_tree_id_sync(parent.as_str()) {
            let alive_global = self
                .collab_doc
                .with_read(|doc| is_node_alive(&doc.get_tree(TREE_NAME), tree_id))
                .map_err(|e| ApiError::InternalError {
                    message: format!(
                        "resolve_write_target_for_parent: read global tree failed: {e:#}"
                    ),
                })?;
            if alive_global {
                return match self.route_through_mount(parent, tree_id)? {
                    Some(route) => Ok(route),
                    None => Ok(ParentRoute::global(parent.clone())),
                };
            }
            if let Some(WriteTarget::Shared {
                shared_tree_id,
                doc,
                ..
            }) = self.scan_shared_for_tree_id(tree_id)?
            {
                return Ok(ParentRoute {
                    target: ParentWriteTarget::Shared {
                        shared_tree_id,
                        doc,
                    },
                    parent: parent.clone(),
                });
            }
        }
        if let Some(WriteTarget::Shared {
            shared_tree_id,
            doc,
            ..
        }) = self.shared_target_by_stable_id(parent.as_str())?
        {
            return Ok(ParentRoute {
                target: ParentWriteTarget::Shared {
                    shared_tree_id,
                    doc,
                },
                parent: parent.clone(),
            });
        }
        // No tree holds this node alive, and a failed write keeps the nodes it
        // made before it failed.
        if uri_to_tree_id(parent).is_some() {
            return Err(ApiError::BlockNotFound {
                id: parent.to_string(),
            });
        }
        // ALLOW(fallback): parent not resolvable yet ⇒ global create; a
        // genuinely missing parent errors loudly at `resolve_parent_tree_id`
        // inside the write.
        Ok(ParentRoute::global(parent.clone()))
    }

    /// If `tree_id` is a mount node in the global tree, route the write into
    /// the shared doc it points at, under that share's root. A mount is the
    /// stand-in the global tree keeps for a subtree that was pruned into a
    /// shared doc, so its children live in the share — writing them to the
    /// global doc loses them for every peer, permanently and silently.
    ///
    /// Both failure modes are loud rather than routed to the global doc: a
    /// mount whose metadata does not parse, and a mount whose shared doc is
    /// not loaded.
    fn route_through_mount(
        &self,
        parent: &EntityUri,
        tree_id: loro::TreeID,
    ) -> Result<Option<ParentRoute>, ApiError> {
        let info = self
            .collab_doc
            .with_read(|doc| {
                let tree = doc.get_tree(TREE_NAME);
                Ok(if is_mount_node(&tree, tree_id) {
                    Some(read_mount_info(&tree, tree_id)?)
                } else {
                    None
                })
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("route_through_mount: read global tree failed: {e}"),
            })?;
        let Some(info) = info else {
            return Ok(None);
        };
        let info = info.ok_or_else(|| ApiError::InvalidOperation {
            message: format!(
                "block {parent} is a mount node whose mount metadata does not parse — refusing to \
                 write its child to the global doc"
            ),
        })?;
        let doc = self
            .shared_trees
            .as_ref()
            .and_then(|store| store.get_shared_doc(&info.shared_tree_id))
            .ok_or_else(|| ApiError::InvalidOperation {
                message: format!(
                    "block {parent} mounts shared tree {}, whose document is not loaded — \
                     refusing to write its child to the global doc, where no peer would ever see \
                     it",
                    info.shared_tree_id
                ),
            })?;
        Ok(Some(ParentRoute {
            target: ParentWriteTarget::Shared {
                shared_tree_id: info.shared_tree_id.into(),
                doc,
            },
            parent: EntityUri::block_from_tree_id(info.shared_root.peer, info.shared_root.counter),
        }))
    }

    pub async fn update_block_text(&self, id: &str, new_text: &str) -> Result<(), ApiError> {
        let target = self.resolve_write_target_checked(id).await?;
        let (write_doc, tree_id) = self.target_doc(&target);

        write_doc
            .with_write(WriteOrigin::BlockOps, |doc| {
                let tree = doc.get_tree(TREE_NAME);
                let meta = tree.get_meta(tree_id)?;

                let content_type: ContentType = meta
                    .get_typed(CONTENT_TYPE, |val| val.as_string().map(|s| s.to_string()))
                    .unwrap_or_else(|| "text".to_string())
                    .parse()
                    .expect("Invalid content_type");

                let field = if content_type == ContentType::Source {
                    SOURCE_CODE
                } else {
                    CONTENT_RAW
                };
                update_text_field(doc, &meta, field, new_text)?;
                meta.insert("updated_at", loro::LoroValue::from(self.now_millis()))?;
                doc.commit();
                Ok(())
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to update block text: {}", e),
            })?;

        // `get_block` now resolves shared stable ids through
        // `resolve_write_target`, so a uniform re-read works for both global
        // and shared targets.
        let block = self.get_block(id).await?;
        self.emit_change(Change::Updated {
            id: id.to_string(),
            data: block,
            origin: ChangeOrigin::local_with_current_span(),
        });
        Ok(())
    }

    /// Write what a person changed when they typed `typed` over `before`, at
    /// its place in the stored text. Letters and marks another device put there
    /// stay. `replays`: an undo or redo, so both are texts that were stored.
    pub async fn splice_block_text(
        &self,
        id: &str,
        before: &holon_api::MarkedText,
        typed: &holon_api::MarkedText,
        replays: bool,
    ) -> Result<SplicedText, ApiError> {
        let target = self.resolve_write_target_checked(id).await?;
        let (write_doc, tree_id) = self.target_doc(&target);

        let (spliced, changed) = write_doc
            .with_write(WriteOrigin::BlockOps, |doc| {
                let meta = doc.get_tree(TREE_NAME).get_meta(tree_id)?;
                let is_source = meta.get_typed(CONTENT_TYPE, |val| {
                    val.as_string().map(|s| s.as_str() == "source")
                }) == Some(true);
                let key = if is_source { SOURCE_CODE } else { CONTENT_RAW };
                let text = crate::mergeable_child::ensure_text(&meta, key)?;
                let old = holon_api::MarkedText {
                    text: text.to_string(),
                    marks: read_marks_from_text(&text),
                };
                let trimmed = before.text != old.text
                    && holon_api::content_canonical::canonicalize_stored_content(
                        &before.text,
                        is_source,
                    ) == old.text;
                let changes = if replays {
                    crate::typed_splice::stored_changes(&before.text, &typed.text)
                } else {
                    holon_core::cell::compute_text_delta(&before.text, &typed.text)
                };
                let edits =
                    crate::typed_splice::typed_edits(changes, &before.text, &old.text, trimmed);
                crate::doc_lock::mutate_guarded(doc, "a typed text splice", || {
                    crate::typed_splice::apply(&text, &edits)
                })?;
                let mut new = holon_api::MarkedText {
                    text: text.to_string(),
                    marks: read_marks_from_text(&text),
                };
                let mut changed = !edits.is_empty();
                // The marks of a source block's text are refused by the write
                // of the marks alone, after its letters landed.
                if !is_source || edits.is_empty() {
                    let marks = crate::typed_splice::typed_marks(before, typed, &old, &new)?;
                    anyhow::ensure!(
                        !is_source || marks.is_empty(),
                        "source blocks cannot carry inline marks"
                    );
                    if marks != new.marks {
                        crate::doc_lock::mutate_guarded(doc, "a typed mark write", || {
                            set_marks(&text, &marks)
                        })?;
                        new.marks = marks;
                        changed = true;
                    }
                }
                if changed {
                    meta.insert("updated_at", loro::LoroValue::from(self.now_millis()))?;
                    doc.commit();
                }
                Ok((SplicedText { old, new }, changed))
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to write the typed text of block {id}: {e:#}"),
            })?;

        if changed {
            let block = self.get_block(id).await?;
            self.emit_change(Change::Updated {
                id: id.to_string(),
                data: block,
                origin: ChangeOrigin::local_with_current_span(),
            });
        }
        Ok(spliced)
    }

    /// Write `content` onto a node the caller has established is content-less
    /// — an auto-created
    /// [`create_placeholder_root`](Self::create_placeholder_root)
    /// standing in for a parent reached before its own create.
    ///
    /// Goes through the same `write_content_to_meta` the create path uses, so
    /// every `BlockContent` variant (source language, image path, inline marks)
    /// lands exactly as it would have on a first-class create. Nothing is
    /// clobbered: the node held no content to lose.
    pub async fn complete_placeholder_content(
        &self,
        id: &str,
        content: &BlockContent,
    ) -> Result<(), ApiError> {
        let target = self.resolve_write_target_checked(id).await?;
        let (write_doc, tree_id) = self.target_doc(&target);

        write_doc
            .with_write(WriteOrigin::BlockOps, |doc| {
                let tree = doc.get_tree(TREE_NAME);
                let meta = tree.get_meta(tree_id)?;
                write_content_to_meta(doc, &meta, content)?;
                meta.insert("updated_at", loro::LoroValue::from(self.now_millis()))?;
                doc.commit();
                Ok(())
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to complete placeholder content: {}", e),
            })?;

        let block = self.get_block(id).await?;
        self.emit_change(Change::Updated {
            id: id.to_string(),
            data: block,
            origin: ChangeOrigin::local_with_current_span(),
        });
        Ok(())
    }

    /// Replace a block's text and marks by what `merge` makes of the current
    /// ones; `None` leaves the block as it is. The read, the merge and the
    /// write happen under one hold of the write lock, so no key press lands
    /// between them.
    ///
    /// Only the difference from the current text becomes Loro ops, so a
    /// concurrent edit of another device merges with it at import.
    pub async fn merge_block_text(
        &self,
        id: &str,
        merge: &mut holon_core::cell_registry::ContentMerge<'_>,
    ) -> Result<(), ApiError> {
        let target = self.resolve_write_target_checked(id).await?;
        let (write_doc, tree_id) = self.target_doc(&target);

        let changed = write_doc
            .with_write(WriteOrigin::BlockOps, |doc| {
                let meta = doc.get_tree(TREE_NAME).get_meta(tree_id)?;
                let is_source = meta.get_typed(CONTENT_TYPE, |val| {
                    val.as_string().map(|s| s.as_str() == "source")
                });
                let key = if is_source == Some(true) {
                    SOURCE_CODE
                } else {
                    CONTENT_RAW
                };
                let text = crate::mergeable_child::ensure_text(&meta, key)?;
                let current = holon_api::MarkedText {
                    text: text.to_string(),
                    marks: read_marks_from_text(&text),
                };
                let Some(merged) = merge(&current)?.filter(|merged| *merged != current) else {
                    return Ok(false);
                };
                update_text_field(doc, &meta, key, &merged.text)?;
                crate::doc_lock::mutate_guarded(doc, "a block mark merge", || {
                    set_marks(&text, &merged.marks)
                })?;
                meta.insert("updated_at", loro::LoroValue::from(self.now_millis()))?;
                doc.commit();
                Ok(true)
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to merge the text of block {id}: {e:#}"),
            })?;

        if changed {
            let block = self.get_block(id).await?;
            self.emit_change(Change::Updated {
                id: id.to_string(),
                data: block,
                origin: ChangeOrigin::local_with_current_span(),
            });
        }
        Ok(())
    }

    /// Write the text and marks of `target_id` and make or remove `other`, in
    /// one commit. Everything that can refuse is asked before the first write.
    pub async fn rewrite_lines(
        &self,
        target_id: &EntityUri,
        text: &str,
        marks: &[holon_api::MarkSpan],
        other: &holon_core::cell_registry::OtherLine<'_>,
    ) -> Result<(), ApiError> {
        use holon_core::cell_registry::OtherLine;
        enum Other {
            Put(Box<NewBlockWithProperties>, Option<loro::TreeID>),
            Remove(loro::TreeID, Vec<loro::TreeID>),
        }
        refuse_spans_past_the_end(target_id.as_str(), text, marks)?;
        let target = self
            .resolve_write_target_checked(target_id.as_str())
            .await?;
        let (write_doc, target_node) = self.target_doc(&target);
        let two_documents = || ApiError::InvalidOperation {
            message: format!("{target_id} and the other line of the step are in two documents"),
        };
        let step = match other {
            OtherLine::Put { line, to } => {
                let parent = self
                    .resolve_write_target_for_parent(&to.parent, Some(&line.id))
                    .await?;
                if parent.doc_key() != target.doc_key() {
                    return Err(two_documents());
                }
                let predecessor = match &to.after {
                    Some(after) => {
                        let anchor = self.resolve_write_target(after.as_str()).await?;
                        Some(match self.placement_mount(&anchor)? {
                            Some(mount) => mount,
                            None => self.target_doc(&anchor).1,
                        })
                    }
                    None => None,
                };
                let mut properties = line.create_params();
                properties
                    .retain(|key, _| !crate::loro_block_operations::create_handles_field(key));
                properties.extend(line.properties.clone());
                let request = NewBlockWithProperties {
                    parent_id: parent.parent.clone(),
                    id: line.id.clone(),
                    content: line.to_block_content(),
                    properties,
                    edges: holon_api::BlockEdges::of(line),
                };
                Other::Put(Box::new(request), predecessor)
            }
            OtherLine::Remove { id, below } => {
                let removed = self.resolve_write_target_checked(id.as_str()).await?;
                self.refuse_removing_shares(&removed, id.as_str())?;
                if removed.doc_key() != target.doc_key() {
                    return Err(two_documents());
                }
                let mut moved = Vec::new();
                for line in *below {
                    let (line, _) = self.resolve_move_subject(line).await?;
                    if line.doc_key() != target.doc_key() {
                        return Err(two_documents());
                    }
                    moved.push(self.target_doc(&line).1);
                }
                Other::Remove(self.target_doc(&removed).1, moved)
            }
        };
        let now = self.now_millis();
        write_doc
            .with_write(WriteOrigin::BlockOps, |doc| {
                let tree = doc.get_tree(TREE_NAME);
                let meta = tree.get_meta(target_node)?;
                refuse_marks_on_source(&meta, marks)?;
                match &step {
                    Other::Put(request, predecessor) => {
                        let (_, node) = write_new_node(doc, &tree, request, now)?;
                        match predecessor {
                            Some(predecessor) => tree.mov_after(node, *predecessor)?,
                            None => match resolve_parent_tree_id(doc, &request.parent_id)? {
                                Some(parent) => tree.mov_to(node, parent, 0)?,
                                None => tree.mov_to(node, loro::TreeParentId::Root, 0)?,
                            },
                        }
                    }
                    Other::Remove(node, below) => {
                        // A failed write keeps the writes before it.
                        for named in below.iter().chain([node, &target_node]) {
                            if tree.is_node_deleted(named)? {
                                anyhow::bail!("{named:?} was removed since the step began");
                            }
                        }
                        for line in below {
                            tree.mov(*line, target_node)?;
                            tree.get_meta(*line)?
                                .insert("updated_at", loro::LoroValue::from(now))?;
                        }
                        let roots = crate::deleted_container_purge::subtree_roots(&tree, *node)?;
                        tree.delete(*node)?;
                        crate::deleted_container_purge::purge_roots(doc, &roots)?;
                    }
                }
                write_marked_text(doc, &meta, text, marks)?;
                meta.insert("updated_at", loro::LoroValue::from(now))?;
                doc.commit();
                Ok(())
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to rewrite {target_id} and another line: {e:#}"),
            })?;

        let origin = ChangeOrigin::local_with_current_span;
        if let OtherLine::Remove { below, .. } = other {
            for line in *below {
                self.emit_change(Change::Updated {
                    id: line.to_string(),
                    data: self.get_block(line.as_str()).await?,
                    origin: origin(),
                });
            }
        }
        self.emit_change(match other {
            OtherLine::Put { line, .. } => Change::Created {
                data: self.get_block(line.id.as_str()).await?,
                origin: origin(),
            },
            OtherLine::Remove { id, .. } => Change::Deleted {
                id: id.to_string(),
                origin: origin(),
            },
        });
        self.emit_change(Change::Updated {
            id: target_id.to_string(),
            data: self.get_block(target_id.as_str()).await?,
            origin: origin(),
        });
        Ok(())
    }

    /// Update a block's text AND its inline marks together.
    ///
    /// Replaces the `LoroText` content via `update_text_field` (same as
    /// `update_block_text`) and then re-applies the mark set via Loro
    /// Peritext's `mark` API. Marks are addressed by Unicode-scalar offsets
    /// (matches `MarkSpan::start`/`end` and Loro's default `mark` flavor).
    ///
    /// **Mark replacement semantics**: this is "wholesale replace", not
    /// "diff and apply". The full mark set in `marks` becomes the new mark
    /// state. Existing marks of the same `key` outside the new ranges are
    /// removed via `unmark` over the full text range first.
    ///
    /// Source/Image blocks reject mark application — they always carry
    /// `marks = None` in SQL. This is enforced by checking `content_type`.
    pub async fn update_block_marked(
        &self,
        id: &str,
        new_text: &str,
        marks: &[holon_api::MarkSpan],
    ) -> Result<(), ApiError> {
        let target = self.resolve_write_target_checked(id).await?;
        let (write_doc, tree_id) = self.target_doc(&target);
        let marks_owned: Vec<holon_api::MarkSpan> = marks.to_vec();

        refuse_spans_past_the_end(id, new_text, marks)?;

        write_doc
            .with_write(WriteOrigin::BlockOps, |doc| {
                let tree = doc.get_tree(TREE_NAME);
                let meta = tree.get_meta(tree_id)?;
                write_marked_text(doc, &meta, new_text, &marks_owned)?;
                meta.insert("updated_at", loro::LoroValue::from(self.now_millis()))?;
                doc.commit();
                Ok(())
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to update block marked: {}", e),
            })?;

        let block = self.get_block(id).await?;
        self.emit_change(Change::Updated {
            id: id.to_string(),
            data: block,
            origin: ChangeOrigin::local_with_current_span(),
        });
        Ok(())
    }

    /// Apply a single inline mark over `range` without touching other marks.
    ///
    /// Range is in Unicode-scalar offsets (matching `MarkSpan::start`/`end` and
    /// Loro's default `mark` flavor). Unlike `update_block_marked`, which
    /// wholesale-replaces the mark set, this is the incremental command used
    /// by interactive editors — Cmd+B over a selection adds Bold without
    /// nuking pre-existing Italic/Code/Link marks elsewhere in the block.
    ///
    /// Source blocks reject mark application (same carve-out as
    /// `update_block_marked`).
    pub async fn apply_inline_mark(
        &self,
        id: &str,
        range: std::ops::Range<usize>,
        mark: &holon_api::InlineMark,
    ) -> Result<(), ApiError> {
        let target = self.resolve_write_target_checked(id).await?;
        let (write_doc, tree_id) = self.target_doc(&target);
        let mark_owned = mark.clone();

        write_doc
            .with_write(WriteOrigin::BlockOps, |doc| {
                let tree = doc.get_tree(TREE_NAME);
                let meta = tree.get_meta(tree_id)?;

                let content_type: ContentType = meta
                    .get_typed(CONTENT_TYPE, |val| val.as_string().map(|s| s.to_string()))
                    .unwrap_or_else(|| "text".to_string())
                    .parse()
                    .expect("Invalid content_type");
                if content_type == ContentType::Source {
                    return Err(anyhow::anyhow!(
                        "apply_inline_mark: source blocks cannot carry inline marks"
                    ));
                }

                let text = crate::mergeable_child::ensure_text(&meta, CONTENT_RAW)?;
                let key = mark_owned.loro_key();
                let value: loro::LoroValue = mark_to_loro_value(&mark_owned);
                crate::doc_lock::mutate_guarded(doc, "an inline-mark write", || {
                    text.mark(range.clone(), key, value)
                        .map_err(|e| anyhow::anyhow!("LoroText mark {key}: {:?}", e))
                })?;

                meta.insert("updated_at", loro::LoroValue::from(self.now_millis()))?;
                doc.commit();
                Ok(())
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to apply inline mark: {}", e),
            })?;

        let block = self.get_block(id).await?;
        self.emit_change(Change::Updated {
            id: id.to_string(),
            data: block,
            origin: ChangeOrigin::local_with_current_span(),
        });
        Ok(())
    }

    /// Remove a single inline mark identified by `key` over `range`.
    ///
    /// Marks with other keys are unaffected. An existing mark of the same
    /// `key` that overlaps `range` is split or shortened by Loro's `unmark`
    /// — the disjoint portions remain. `key` is the stable Loro key returned
    /// by `InlineMark::loro_key()` (e.g. `"bold"`, `"italic"`, `"link"`).
    pub async fn remove_inline_mark(
        &self,
        id: &str,
        range: std::ops::Range<usize>,
        key: &str,
    ) -> Result<(), ApiError> {
        let target = self.resolve_write_target_checked(id).await?;
        let (write_doc, tree_id) = self.target_doc(&target);
        let key_owned = key.to_string();

        write_doc
            .with_write(WriteOrigin::BlockOps, |doc| {
                let tree = doc.get_tree(TREE_NAME);
                let meta = tree.get_meta(tree_id)?;

                let text = crate::mergeable_child::ensure_text(&meta, CONTENT_RAW)?;
                crate::doc_lock::mutate_guarded(doc, "an inline-mark removal", || {
                    text.unmark(range.clone(), &key_owned)
                        .map_err(|e| anyhow::anyhow!("LoroText unmark {key_owned}: {:?}", e))
                })?;

                meta.insert("updated_at", loro::LoroValue::from(self.now_millis()))?;
                doc.commit();
                Ok(())
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to remove inline mark: {}", e),
            })?;

        let block = self.get_block(id).await?;
        self.emit_change(Change::Updated {
            id: id.to_string(),
            data: block,
            origin: ChangeOrigin::local_with_current_span(),
        });
        Ok(())
    }

    /// Get a stable Loro `Cursor` at scalar offset `pos` in this block's
    /// `LoroText`. The returned cursor anchors to the character boundary
    /// according to `side` and tracks the anchor across remote text edits
    /// (Phase 0.1 spike S8/S9 confirmed: cursor pos shifts when bytes are
    /// inserted to its left, stays fixed across mark-only changes).
    ///
    /// Returns `None` if the text is empty (no anchor character to bind to).
    pub async fn text_cursor_at(
        &self,
        id: &str,
        pos: usize,
        side: loro::cursor::Side,
    ) -> Result<Option<loro::cursor::Cursor>, ApiError> {
        let tree_id = self.require_tree_id(id).await?;

        self.collab_doc
            .with_read(|doc| {
                let tree = doc.get_tree(TREE_NAME);
                let meta = tree.get_meta(tree_id)?;
                let text = crate::mergeable_child::ensure_text(&meta, CONTENT_RAW)?;
                Ok(text.get_cursor(pos, side))
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to get text cursor: {}", e),
            })
    }

    /// Resolve a previously-acquired cursor to its current scalar position.
    ///
    /// Errors when the cursor's anchor character was deleted concurrently
    /// AND the relative-position history has been cleared (per Loro's
    /// `CannotFindRelativePosition` taxonomy). Frontends should treat that
    /// as "selection lost" and fall back to caret = 0 or some other
    /// safe default rather than panicking.
    pub async fn text_cursor_pos(&self, cursor: &loro::cursor::Cursor) -> Result<usize, ApiError> {
        let cursor_owned = cursor.clone();
        self.collab_doc
            .with_read(move |doc| {
                let result = doc
                    .get_cursor_pos(&cursor_owned)
                    .map_err(|e| anyhow::anyhow!("get_cursor_pos: {:?}", e))?;
                Ok(result.current.pos)
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to resolve cursor position: {}", e),
            })
    }

    /// Insert `s` at Unicode-scalar offset `pos` in this block's text.
    ///
    /// Incremental complement to `update_block_text`'s wholesale replace.
    /// Marks adjust according to their `ExpandType` policy (configured once
    /// at LoroDoc creation, see `styled_loro_doc`):
    /// `ExpandType::After` keys (Bold/Italic/Code/Strike/Underline/Sub/Super)
    /// extend when typed-into at the right boundary; `ExpandType::None` keys
    /// (Link/Verbatim) do not.
    ///
    /// Source blocks reject text inserts via this path — they use a separate
    /// SOURCE_CODE field. Use `update_block_text` for source blocks.
    pub async fn insert_text(&self, id: &str, pos: usize, s: &str) -> Result<(), ApiError> {
        let target = self.resolve_write_target_checked(id).await?;
        let (write_doc, tree_id) = self.target_doc(&target);
        let s_owned = s.to_string();

        write_doc
            .with_write(WriteOrigin::BlockOps, |doc| {
                let tree = doc.get_tree(TREE_NAME);
                let meta = tree.get_meta(tree_id)?;

                let content_type: ContentType = meta
                    .get_typed(CONTENT_TYPE, |val| val.as_string().map(|s| s.to_string()))
                    .unwrap_or_else(|| "text".to_string())
                    .parse()
                    .expect("Invalid content_type");
                if content_type == ContentType::Source {
                    return Err(anyhow::anyhow!(
                        "insert_text: source blocks edit SOURCE_CODE via update_block_text"
                    ));
                }

                let text = crate::mergeable_child::ensure_text(&meta, CONTENT_RAW)?;
                crate::doc_lock::mutate_guarded(doc, "a block text insert", || {
                    text.insert(pos, &s_owned)
                        .map_err(|e| anyhow::anyhow!("LoroText insert at {pos}: {:?}", e))
                })?;
                meta.insert("updated_at", loro::LoroValue::from(self.now_millis()))?;
                doc.commit();
                Ok(())
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to insert text: {}", e),
            })?;

        let block = self.get_block(id).await?;
        self.emit_change(Change::Updated {
            id: id.to_string(),
            data: block,
            origin: ChangeOrigin::local_with_current_span(),
        });
        Ok(())
    }

    /// Delete `len` Unicode scalars starting at `pos` in this block's text.
    ///
    /// Incremental complement to `update_block_text`. Marks that fully fall
    /// inside the deleted range are removed; marks that span the boundary
    /// shrink to the surviving portion (Loro Peritext semantics).
    pub async fn delete_text(&self, id: &str, pos: usize, len: usize) -> Result<(), ApiError> {
        let target = self.resolve_write_target_checked(id).await?;
        let (write_doc, tree_id) = self.target_doc(&target);

        write_doc
            .with_write(WriteOrigin::BlockOps, |doc| {
                let tree = doc.get_tree(TREE_NAME);
                let meta = tree.get_meta(tree_id)?;

                let content_type: ContentType = meta
                    .get_typed(CONTENT_TYPE, |val| val.as_string().map(|s| s.to_string()))
                    .unwrap_or_else(|| "text".to_string())
                    .parse()
                    .expect("Invalid content_type");
                if content_type == ContentType::Source {
                    return Err(anyhow::anyhow!(
                        "delete_text: source blocks edit SOURCE_CODE via update_block_text"
                    ));
                }

                let text = crate::mergeable_child::ensure_text(&meta, CONTENT_RAW)?;
                crate::doc_lock::mutate_guarded(doc, "a block text delete", || {
                    text.delete(pos, len)
                        .map_err(|e| anyhow::anyhow!("LoroText delete {len} at {pos}: {:?}", e))
                })?;
                meta.insert("updated_at", loro::LoroValue::from(self.now_millis()))?;
                doc.commit();
                Ok(())
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to delete text: {}", e),
            })?;

        let block = self.get_block(id).await?;
        self.emit_change(Change::Updated {
            id: id.to_string(),
            data: block,
            origin: ChangeOrigin::local_with_current_span(),
        });
        Ok(())
    }

    /// Like the `create_block` trait method, but writes `properties` into the
    /// new node's meta **in the same Loro commit** as the node, content, and
    /// STABLE_ID. This keeps the Loro authority *complete at creation*: a block
    /// born with drawer properties (org ingestion) carries them in Loro, so the
    /// outbound projector reflects them to SQL instead of round-tripping an
    /// empty `properties` over the row the create wrote (the `props_check` /
    /// "Value::Object serialization" divergence). The trait `create_block`
    /// delegates here with an empty map.
    pub async fn create_block_with_properties(
        &self,
        parent_id: EntityUri,
        content: BlockContent,
        id: Option<EntityUri>,
        properties: &HashMap<String, Value>,
        edges: &holon_api::BlockEdges,
    ) -> Result<Block, ApiError> {
        self.create_block_with_properties_sync(parent_id, content, id, properties, edges)
    }

    /// The body of [`Self::create_block_with_properties`], as a plain `fn`.
    ///
    /// Creating a node is synchronous work — a resolve and a write under the
    /// doc lock, which is a `parking_lot::RwLock`. The async twin above is a
    /// wrapper, so there is one implementation and no `now_or_never` anywhere.
    ///
    /// What genuinely lags is the SQL row, which the outbound projector emits
    /// afterwards; the NODE is there when this returns. That is what lets a
    /// keystroke create the block it is about to write, in order, on one
    /// thread.
    pub fn create_block_with_properties_sync(
        &self,
        parent_id: EntityUri,
        content: BlockContent,
        id: Option<EntityUri>,
        properties: &HashMap<String, Value>,
        edges: &holon_api::BlockEdges,
    ) -> Result<Block, ApiError> {
        let now = self.now_millis();
        let stable_id = match &id {
            Some(uri) => uri.id().to_string(),
            None => uuid::Uuid::new_v4().to_string(),
        };

        // Route the create by parent: a child of a shared block is born in the
        // shared doc.
        let parent_route = self.resolve_write_target_for_parent_sync(&parent_id, id.as_ref())?;
        let write_doc = self.parent_doc(&parent_route.target);
        // The child's URI drives the typed `ParentNotFound` if the parent is
        // absent: use the caller-supplied id, else the freshly-minted stable
        // id. ALLOW(entity_uri_block_panics_on_bad_input): this arm runs only
        // when `id` is None, where `stable_id` is the UUID minted just above
        let child_uri = id.clone().unwrap_or_else(|| EntityUri::block(&stable_id));
        let request = NewBlockWithProperties {
            parent_id: parent_route.parent.clone(),
            id: child_uri.clone(),
            content: content.clone(),
            properties: properties.clone(),
            edges: edges.clone(),
        };
        let created_block = write_doc
            .with_write(WriteOrigin::BlockOps, |doc| {
                let tree = doc.get_tree(TREE_NAME);
                let (block, _) = write_new_node(doc, &tree, &request, now)?;
                doc.commit();
                Ok(block)
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to create block: {}", e),
            })?;

        self.emit_change(Change::Created {
            data: created_block.clone(),
            origin: ChangeOrigin::local_with_current_span(),
        });

        Ok(created_block)
    }

    /// [`create_block_with_properties`](Self::create_block_with_properties) for
    /// MANY blocks: one Loro commit per destination doc instead of one per
    /// block. Each node is written by the same
    /// [`write_new_node`] the single-block path uses, so the resulting meta is
    /// byte-identical; only the commit boundary and the id-cache timing differ.
    ///
    /// The id cache is populated INSIDE the loop, so a block whose parent was
    /// created earlier in the same batch resolves through the cache instead of
    /// the O(nodes) tree walk — without that, an intra-batch parent chain would
    /// re-introduce per-block quadratic resolution.
    ///
    /// Requests are grouped by destination doc (a Loro commit cannot span
    /// docs), preserving each group's request order. Returns the created blocks
    /// in REQUEST order.
    pub async fn create_blocks_with_properties(
        &self,
        requests: Vec<NewBlockWithProperties>,
    ) -> Result<Vec<Block>, ApiError> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        let now = self.now_millis();
        // Group by destination doc, keeping each request's index so the caller
        // gets its blocks back in request order.
        let mut groups: Vec<(ParentWriteTarget, Vec<(usize, NewBlockWithProperties)>)> = Vec::new();
        // A request whose parent is created by THIS batch lands in the same doc
        // as that parent, by construction — so inherit its group. Resolving
        // such a parent against the tree would MISS (it does not exist yet) and
        // pay a full node walk per request: the very quadratic this batch
        // removes.
        let mut group_of_id: HashMap<String, usize> = HashMap::new();
        for (idx, mut request) in requests.into_iter().enumerate() {
            if let Some(slot) = group_of_id.get(request.parent_id.id()).copied() {
                group_of_id.insert(request.id.id().to_string(), slot);
                groups[slot].1.push((idx, request));
                continue;
            }
            let route = self
                .resolve_write_target_for_parent(&request.parent_id, Some(&request.id))
                .await?;
            // A mount parent is rewritten to the shared root it stands for, so
            // the node resolves inside the doc it now lands in.
            request.parent_id = route.parent;
            let target = route.target;
            let slot = match groups
                .iter()
                .position(|(t, _)| t.doc_key() == target.doc_key())
            {
                Some(slot) => slot,
                None => {
                    groups.push((target, Vec::new()));
                    groups.len() - 1
                }
            };
            group_of_id.insert(request.id.id().to_string(), slot);
            groups[slot].1.push((idx, request));
        }

        let mut placed: Vec<Option<Block>> = Vec::new();
        for (target, members) in groups {
            let write_doc = self.parent_doc(&target);
            let written = write_doc
                .with_write(WriteOrigin::BlockOps, |doc| {
                    let tree = doc.get_tree(TREE_NAME);
                    let mut out: Vec<(usize, Block)> = Vec::new();
                    for (idx, request) in &members {
                        let (block, _) = write_new_node(doc, &tree, request, now)?;
                        out.push((*idx, block));
                    }
                    doc.commit();
                    Ok(out)
                })
                .map_err(|e| ApiError::InternalError {
                    message: format!("Failed to create {} block(s): {e:#}", members.len()),
                })?;
            for (idx, block) in written {
                if placed.len() <= idx {
                    placed.resize(idx + 1, None);
                }
                placed[idx] = Some(block);
            }
        }
        let created: Vec<Block> = placed
            .into_iter()
            .map(|b| {
                b.ok_or_else(|| ApiError::InternalError {
                    message: "create_blocks_with_properties: a request produced no block".into(),
                })
            })
            .collect::<Result<_, ApiError>>()?;
        for block in &created {
            self.emit_change(Change::Created {
                data: block.clone(),
                origin: ChangeOrigin::local_with_current_span(),
            });
        }
        Ok(created)
    }

    pub async fn update_block_properties(
        &self,
        id: &str,
        properties: &HashMap<String, Value>,
    ) -> Result<(), ApiError> {
        let target = self.resolve_write_target_checked(id).await?;
        let (write_doc, tree_id) = self.target_doc(&target);

        write_doc
            .with_write(WriteOrigin::BlockOps, |doc| {
                let tree = doc.get_tree(TREE_NAME);
                let meta = tree.get_meta(tree_id)?;
                // Merge: write only the provided keys so a concurrent peer's
                // edit to a *different* property survives (H3). No read-modify-
                // write of the whole set — that would re-stamp untouched keys.
                merge_properties_into_meta(&meta, properties)?;
                meta.insert("updated_at", loro::LoroValue::from(self.now_millis()))?;
                doc.commit();
                Ok(())
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to update block properties: {}", e),
            })?;

        let block = self.get_block(id).await?;
        self.emit_change(Change::Updated {
            id: id.to_string(),
            data: block,
            origin: ChangeOrigin::local_with_current_span(),
        });
        Ok(())
    }

    /// Write `properties` as the block's EXACT property set — keys absent from
    /// the map are removed. `update_block_properties` merges and therefore can
    /// never clear a stale key (e.g. `todo_keywords` after the `#+TODO:` header
    /// was deleted from the org file); callers holding the authoritative full
    /// set use this instead.
    pub async fn replace_block_properties(
        &self,
        id: &str,
        properties: &HashMap<String, Value>,
    ) -> Result<(), ApiError> {
        let target = self.resolve_write_target_checked(id).await?;
        let (write_doc, tree_id) = self.target_doc(&target);

        write_doc
            .with_write(WriteOrigin::BlockOps, |doc| {
                let tree = doc.get_tree(TREE_NAME);
                let meta = tree.get_meta(tree_id)?;
                // Authoritative full set (org re-parse): keys absent from the
                // new set are deleted, including down to the empty set.
                replace_properties_in_meta(&meta, properties)?;
                meta.insert("updated_at", loro::LoroValue::from(self.now_millis()))?;
                doc.commit();
                Ok(())
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to replace block properties: {}", e),
            })?;

        let block = self.get_block(id).await?;
        self.emit_change(Change::Updated {
            id: id.to_string(),
            data: block,
            origin: ChangeOrigin::local_with_current_span(),
        });
        Ok(())
    }

    pub async fn update_block_fields(
        &self,
        id: &str,
        fields: &[(String, Value, Value)],
    ) -> Result<(), ApiError> {
        let target = self.resolve_write_target_checked(id).await?;
        let (write_doc, tree_id) = self.target_doc(&target);

        write_doc
            .with_write(WriteOrigin::BlockOps, |doc| {
                let tree = doc.get_tree(TREE_NAME);
                let meta = tree.get_meta(tree_id)?;
                // Touch only the named fields (per-key convergence, H3): a
                // concurrent peer editing a different field is not clobbered.
                apply_field_changes_to_meta(&meta, fields)?;
                meta.insert("updated_at", loro::LoroValue::from(self.now_millis()))?;
                doc.commit();
                Ok(())
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to update block fields: {}", e),
            })?;

        let block = self.get_block(id).await?;
        self.emit_change(Change::Updated {
            id: id.to_string(),
            data: block,
            origin: ChangeOrigin::local_with_current_span(),
        });
        Ok(())
    }

    pub async fn update_parent_id(&self, id: &str, new_parent_id: String) -> Result<(), ApiError> {
        // In the LoroTree model, changing parent_id means moving the node.
        // ALLOW(entity_uri_from_raw): new_parent_id String from cell-registry
        // field write Value
        let requested_parent_uri = EntityUri::from_raw(&new_parent_id);

        // Reject a cross-doc re-parent (into/out of a shared subtree) before
        // any mutation; same-doc re-parents route to the owning doc.
        // ALLOW(entity_uri_from_raw): id &str backend API param (accepts both
        // id formats)
        let moved = EntityUri::from_raw(id);
        let (source_target, _) = self.resolve_move_subject(&moved).await?;
        let parent_route = self
            .resolve_write_target_for_parent(&requested_parent_uri, Some(&moved))
            .await?;
        // A mount destination means "under the shared root it stands for".
        let new_parent_uri = parent_route.parent.clone();
        if source_target.doc_key() != parent_route.doc_key() {
            return Err(ApiError::InvalidOperation {
                message: format!(
                    "cross-boundary move of a shared subtree is not supported yet: block {id} \
                     lives in doc {:?} but new parent {new_parent_id} lives in doc {:?}",
                    source_target.doc_key(),
                    parent_route.doc_key()
                ),
            });
        }
        let (write_doc, tree_id) = self.target_doc(&source_target);

        write_doc
            .with_write(WriteOrigin::BlockOps, |doc| {
                let tree = doc.get_tree(TREE_NAME);
                let new_parent = resolve_parent_tree_id(doc, &new_parent_uri)?;
                // No-op when the parent is unchanged: `tree.mov` APPENDS the
                // node to the END of the new parent's children, so an
                // unchanged-parent "move" (e.g. an org re-ingest update op
                // that carries parent_id verbatim) silently re-keys the
                // node's fractional index and reorders siblings. Sibling
                // order is owned by `place()`/`mov_after`; a same-parent
                // field write must not touch it.
                if get_node_parent(&tree, tree_id) == new_parent {
                    return Ok(());
                }
                tree.mov(tree_id, new_parent)?;
                let meta = tree.get_meta(tree_id)?;
                meta.insert("updated_at", loro::LoroValue::from(self.now_millis()))?;
                doc.commit();
                Ok(())
            })
            .map_err(|e| {
                reparent_write_error(
                    e,
                    &moved,
                    &requested_parent_uri,
                    "Failed to update parent_id",
                )
            })?;
        Ok(())
    }

    /// Phase 3.4 positioned move. Drives Loro's built-in fractional-index
    /// machinery (`tree.mov_after` / `tree.mov_to`) instead of writing a
    /// shadow `sort_key` meta key. Callers that previously paired
    /// `set_field("parent_id", …)` with `set_field("sort_key", …)` now
    /// dispatch through this single call: the `target` ends up as a child
    /// of `new_parent_id`, placed immediately after `predecessor_id` when
    /// it is `Some(_)`, or as the first child when it is `None`.
    ///
    /// Block.sort_key is no longer stored separately; it is projected on
    /// read from `tree.fractional_index(target)` (see
    /// `read_block_from_tree`).
    pub async fn update_block_position(
        &self,
        target_id: &str,
        new_parent_id: &str,
        predecessor_id: Option<&str>,
    ) -> Result<(), ApiError> {
        // ALLOW(entity_uri_from_raw): id/parent_id &str backend API param
        // (accepts both id formats)
        let requested_parent_uri = EntityUri::from_raw(new_parent_id);

        // Reject a cross-doc positioned move before any mutation; same-doc
        // moves route to the owning doc.
        // ALLOW(entity_uri_from_raw): target_id &str backend API param (accepts
        // both id formats)
        let moved = EntityUri::from_raw(target_id);
        let (source_target, _) = self.resolve_move_subject(&moved).await?;
        let parent_route = self
            .resolve_write_target_for_parent(&requested_parent_uri, Some(&moved))
            .await?;
        // A mount destination means "under the shared root it stands for".
        let new_parent_uri = parent_route.parent.clone();
        if source_target.doc_key() != parent_route.doc_key() {
            return Err(ApiError::InvalidOperation {
                message: format!(
                    "cross-boundary move of a shared subtree is not supported yet: block \
                     {target_id} lives in doc {:?} but new parent {new_parent_id} lives in doc \
                     {:?}",
                    source_target.doc_key(),
                    parent_route.doc_key()
                ),
            });
        }
        let (write_doc, target) = self.target_doc(&source_target);
        // Predecessor must resolve within the same owning doc.
        // `resolve_write_target` hands back that doc's TreeID (TreeIDs are
        // globally unique).
        let predecessor = match predecessor_id {
            Some(p) => {
                let anchor = self.resolve_write_target(p).await?;
                Some(match self.placement_mount(&anchor)? {
                    Some(mount) => mount,
                    None => self.target_doc(&anchor).1,
                })
            }
            None => None,
        };

        let noop = write_doc
            .with_read(|doc| {
                let tree = doc.get_tree(TREE_NAME);
                let current_parent_tid = get_node_parent(&tree, target);
                let want_parent_uri = &new_parent_uri;
                // If the parent can't be resolved yet (not in the tree), treat
                // as a real move — fall through to the actual mov_after which
                // will error if the parent truly doesn't exist.
                let want_parent_tid = match resolve_parent_tree_id(doc, want_parent_uri) {
                    Ok(tid) => tid,
                    Err(_) => return Ok::<bool, anyhow::Error>(false),
                };

                // If the parent changed, definitely not a no-op.
                if current_parent_tid != want_parent_tid {
                    return Ok::<bool, anyhow::Error>(false);
                }

                // Parent matches — check predecessor.
                let siblings: Vec<loro::TreeID> = match current_parent_tid {
                    Some(p) => tree.children(p).unwrap_or_default(),
                    None => tree.roots(),
                };
                let my_idx = siblings.iter().position(|&s| s == target);
                let current_pred = my_idx.and_then(|i| {
                    if i == 0 {
                        None
                    } else {
                        siblings.get(i - 1).copied()
                    }
                });

                // Resolve want predecessor to TreeID for comparison.
                let want_pred_tid = predecessor;
                Ok(current_pred == want_pred_tid)
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to check block position: {}", e),
            })?;

        if noop {
            return Ok(());
        }

        write_doc
            .with_write(WriteOrigin::BlockOps, |doc| {
                let tree = doc.get_tree(TREE_NAME);
                match predecessor {
                    Some(pred_id) => {
                        tree.mov_after(target, pred_id)?;
                    }
                    None => {
                        let new_parent = resolve_parent_tree_id(doc, &new_parent_uri)?;
                        match new_parent {
                            Some(p) => tree.mov_to(target, p, 0)?,
                            None => tree.mov_to(target, loro::TreeParentId::Root, 0)?,
                        }
                    }
                }
                let meta = tree.get_meta(target)?;
                meta.insert("updated_at", loro::LoroValue::from(self.now_millis()))?;
                doc.commit();
                Ok(())
            })
            .map_err(|e| {
                reparent_write_error(
                    e,
                    &moved,
                    &requested_parent_uri,
                    "Failed to update block position",
                )
            })?;

        let block = self.get_block(target_id).await?;
        self.emit_change(Change::Updated {
            id: target_id.to_string(),
            data: block,
            origin: ChangeOrigin::local_with_current_span(),
        });
        Ok(())
    }

    // -- Edge fields (set-valued, junction-projected) --

    /// Replace a set-valued **edge field** (`tags` / `requires` /
    /// `advice_suppressed`) on a tree node's meta under its own `key`, so the
    /// Loro→SQL projector reads it into the matching junction table. Values are
    /// stored as a JSON string array (the same shape every edge field uses —
    /// tag strings or id strings), so ONE generic writer serves every member of
    /// [`holon_api::EdgeField`] without a per-field branch. An empty set
    /// deletes the key entirely.
    pub async fn set_block_edge_field(
        &self,
        tree_id_str: &str,
        key: &str,
        values: &[String],
    ) -> anyhow::Result<()> {
        if key == holon_api::EdgeField::Tags.column() {
            reject_unrepresentable_tags("set_block_edge_field", tree_id_str, values)?;
        }
        let target = self
            .resolve_write_target_checked(tree_id_str)
            .await
            .map_err(|e| anyhow::anyhow!("set_block_edge_field({key}): {e}"))?;
        let (write_doc, tree_id) = self.target_doc(&target);
        let serialized = serde_json::to_string(values)?;
        write_doc.with_write(WriteOrigin::BlockOps, |doc| {
            let tree = doc.get_tree(TREE_NAME);
            let meta = tree.get_meta(tree_id)?;
            if values.is_empty() {
                meta.delete(key)?;
            } else {
                meta.insert(key, loro::LoroValue::from(serialized.as_str()))?;
            }
            doc.commit();
            Ok(())
        })
    }

    // -- Tags (page marker + user tags) --

    /// Replace the `tags` list on a tree node. The literal `"Page"` tag in
    /// the list marks the block as a page (formerly `is_document`).
    /// An empty `tags` list deletes the meta key entirely.
    pub async fn set_block_tags(&self, tree_id_str: &str, tags: &[String]) -> anyhow::Result<()> {
        reject_unrepresentable_tags("set_block_tags", tree_id_str, tags)?;
        let target = self
            .resolve_write_target_checked(tree_id_str)
            .await
            .map_err(|e| anyhow::anyhow!("set_block_tags: {e}"))?;
        let (write_doc, tree_id) = self.target_doc(&target);

        let serialized = serde_json::to_string(tags)?;

        write_doc.with_write(WriteOrigin::BlockOps, |doc| {
            let tree = doc.get_tree(TREE_NAME);
            let meta = tree.get_meta(tree_id)?;
            if tags.is_empty() {
                meta.delete("tags")?;
            } else {
                meta.insert("tags", loro::LoroValue::from(serialized.as_str()))?;
            }
            doc.commit();
            Ok(())
        })
    }

    /// Set the `requires` edge field (org-edna dependencies) on a block's Loro
    /// meta. Mirrors [`set_block_tags`](Self::set_block_tags): stored under a
    /// dedicated `requires` meta key as a JSON list, read back by
    /// `read_block_from_tree`, projected to the `block_requires` junction.
    pub async fn set_block_requires(
        &self,
        tree_id_str: &str,
        requires: &[EntityUri],
    ) -> anyhow::Result<()> {
        let target = self
            .resolve_write_target_checked(tree_id_str)
            .await
            .map_err(|e| anyhow::anyhow!("set_block_requires: {e}"))?;
        let (write_doc, tree_id) = self.target_doc(&target);

        let serialized = serde_json::to_string(requires)?;

        write_doc.with_write(WriteOrigin::BlockOps, |doc| {
            let tree = doc.get_tree(TREE_NAME);
            let meta = tree.get_meta(tree_id)?;
            if requires.is_empty() {
                meta.delete("requires")?;
            } else {
                meta.insert("requires", loro::LoroValue::from(serialized.as_str()))?;
            }
            doc.commit();
            Ok(())
        })
    }

    /// Set the `advice_suppressed` edge field (advice-suppression exclusion
    /// set, ADR 0021) on a block's Loro meta. Mirrors
    /// [`set_block_requires`](Self::set_block_requires): a dedicated
    /// `advice_suppressed` meta key holding a JSON list, read back by
    /// `read_block_from_tree`, projected to the `advice_suppressed` junction.
    pub async fn set_block_advice_suppressed(
        &self,
        tree_id_str: &str,
        advice_suppressed: &[EntityUri],
    ) -> anyhow::Result<()> {
        let target = self
            .resolve_write_target_checked(tree_id_str)
            .await
            .map_err(|e| anyhow::anyhow!("set_block_advice_suppressed: {e}"))?;
        let (write_doc, tree_id) = self.target_doc(&target);

        let serialized = serde_json::to_string(advice_suppressed)?;

        write_doc.with_write(WriteOrigin::BlockOps, |doc| {
            let tree = doc.get_tree(TREE_NAME);
            let meta = tree.get_meta(tree_id)?;
            if advice_suppressed.is_empty() {
                meta.delete("advice_suppressed")?;
            } else {
                meta.insert(
                    "advice_suppressed",
                    loro::LoroValue::from(serialized.as_str()),
                )?;
            }
            doc.commit();
            Ok(())
        })
    }

    /// Set the `source_language` meta field on a source block's Loro node.
    /// Needed by the org re-ingest update path: an `index.org` swap can change
    /// a `#+BEGIN_SRC` block's language (e.g. `holon_prql` → `holon_gql`);
    /// routing that write SQL-direct in Loro mode silently forks the
    /// authority (the projector overwrites it back on the next snapshot).
    pub async fn set_source_language(&self, tree_id_str: &str, lang: &str) -> anyhow::Result<()> {
        let target = self
            .resolve_write_target_checked(tree_id_str)
            .await
            .map_err(|e| anyhow::anyhow!("set_source_language: {e}"))?;
        let (write_doc, tree_id) = self.target_doc(&target);

        write_doc.with_write(WriteOrigin::BlockOps, |doc| {
            let tree = doc.get_tree(TREE_NAME);
            let meta = tree.get_meta(tree_id)?;
            meta.insert(SOURCE_LANGUAGE, loro::LoroValue::from(lang))?;
            meta.insert("updated_at", loro::LoroValue::from(self.now_millis()))?;
            doc.commit();
            Ok(())
        })
    }

    // -- Stable ID (block business identity) --

    // -- Diff-based CDC after remote sync --

    /// Snapshot all alive blocks keyed by stable ID. Call before
    /// `doc.import(delta)`.
    pub async fn snapshot_blocks(&self) -> HashMap<String, SnapshotBlock> {
        self.collab_doc
            .with_read(|doc| Ok(snapshot_blocks_from_doc(doc)))
            .unwrap_or_default()
    }

    /// Every block the Loro→SQL projection would write, with its sort key,
    /// read from one commit-boundary state: a concurrent structural write
    /// lands wholly before or wholly after it. The doc lock covers only the
    /// fork; the walk reads the private copy. It reads only the collab doc,
    /// never a mounted shared tree: [`Self::change_version`] versions exactly
    /// that doc.
    pub fn projected_blocks(&self) -> Result<Vec<SnapshotBlock>, ApiError> {
        let copy = self
            .collab_doc
            .fork_committed()
            .map_err(|e| ApiError::InternalError {
                message: format!("projected_blocks: {e:#}"),
            })?;
        Ok(snapshot_blocks_from_doc(&copy).into_values().collect())
    }

    /// The live doc's Lamport height — the E-solid oracle's clock-sync
    /// scalar (see `multi_peer::lamport_height` / `clock_parity_spike`).
    pub async fn lamport_height(&self) -> Result<u32, ApiError> {
        self.collab_doc
            .with_read(|doc| Ok(doc_lamport_height(doc)))
            .map_err(|e| ApiError::InternalError {
                message: format!("lamport_height: {e}"),
            })
    }

    /// The live doc's oplog frontiers as a [`Version`].
    pub async fn head_version(&self) -> Result<Version, ApiError> {
        self.collab_doc
            .with_read(|doc| Ok(encode_version(&doc.oplog_frontiers())))
            .map_err(|e| ApiError::InternalError {
                message: format!("head_version: {e}"),
            })
    }

    /// Is `a` in `b`'s past? `Err` when either version is not in this doc's
    /// history, which includes a version older than a compaction trimmed.
    pub async fn is_ancestor(&self, a: &Version, b: &Version) -> Result<bool, ApiError> {
        let a = decode_version(a)?;
        let b = decode_version(b)?;
        self.collab_doc
            .with_read(|doc| {
                doc.cmp_frontiers(&a, &b)
                    .map_err(|e| anyhow::anyhow!("cmp_frontiers: {e}"))
            })
            .map(|ord| {
                matches!(
                    ord,
                    Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
                )
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("is_ancestor: {e}"),
            })
    }

    /// What this tree's history says about stable id `id`.
    ///
    /// A deleted node keeps its TreeID across a compacted snapshot
    /// (`LoroDocument::export_compact_snapshot`) but loses its meta, and with
    /// it the stable id — so after compaction a deleted id answers `Never`.
    /// Scans the deleted nodes as well as the live ones: O(nodes including
    /// tombstones).
    pub async fn ever_seen(&self, id: &EntityUri) -> Result<Seen, ApiError> {
        if self.is_live_anywhere(id.as_str()).await {
            return Ok(Seen::Live);
        }
        if self.has_tombstoned_node(id)? {
            return Ok(Seen::Deleted(self.head_version().await?));
        }
        Ok(Seen::Never)
    }

    /// The value the properties map of block `id` holds under `key`, before
    /// [`Self::get_block`] lifts it into a typed slot; `None` when it is not
    /// set.
    pub async fn stored_property(&self, id: &str, key: &str) -> Result<Option<Value>, ApiError> {
        self.read_placed_block(id, |tree, node, _| {
            Ok(read_scalar_field_from_meta(&tree.get_meta(node)?, key))
        })
        .await
    }

    /// The block at `id`, routed the way writes route, with the parent this
    /// device places it under: a placed page share's root answers its mount's
    /// parent ([`Self::placement_mount`]), as SQL does. `finish` reads more
    /// from the node under the same read.
    async fn read_placed_block<R>(
        &self,
        id: &str,
        finish: impl FnOnce(&loro::LoroTree, loro::TreeID, Block) -> anyhow::Result<R>,
    ) -> Result<R, ApiError> {
        let target = self.resolve_write_target(id).await?;
        let placed_under = match self.placement_mount(&target)? {
            Some(mount) => Some(self.mount_placement(mount)?.0),
            None => None,
        };
        let (read_doc, tree_id) = self.target_doc(&target);
        read_doc
            .with_read(|doc| {
                let tree = doc.get_tree(TREE_NAME);
                let block = match placed_under {
                    Some(parent) => read_block_from_tree_with_parent(&tree, tree_id, parent),
                    None => read_block_from_tree(&tree, tree_id, get_node_parent(&tree, tree_id)),
                };
                finish(&tree, tree_id, block)
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("read block {id}: {e:#}"),
            })
    }

    /// The page whose org file stores `id` (D197.a), each doc walked under ONE
    /// read: a block share answers its mount, a page share the shared page.
    pub fn owning_page(&self, id: &str) -> Result<holon_core::OwningPage, ApiError> {
        use holon_core::OwningPage;
        // ALLOW(entity_uri_from_raw): backend string-id surface
        if EntityUri::from_raw(id).is_no_parent() {
            return Ok(OwningPage::NoOwner);
        }
        let target = match self.resolve_write_target_sync(id) {
            Ok(target) => target,
            Err(ApiError::BlockNotFound { .. }) => return Ok(OwningPage::Absent),
            Err(e) => return Err(e),
        };
        let fail = |e: anyhow::Error| ApiError::InternalError {
            message: format!("owning_page({id}): {e:#}"),
        };
        let (doc, start) = self.target_doc(&target);
        let end = doc
            .with_read(|doc| walk_to_page(&doc.get_tree(TREE_NAME), start))
            .map_err(fail)?;
        match (end, &target) {
            (WalkEnd::Page(page), _) => Ok(OwningPage::Page(page)),
            (WalkEnd::TooDeep, _) => Ok(OwningPage::Broken(holon_core::ChainBreak::TooDeep)),
            (WalkEnd::Root, WriteTarget::Global(_) | WriteTarget::Layout(_)) => {
                Ok(OwningPage::NoOwner)
            }
            (WalkEnd::Root, WriteTarget::Shared { shared_tree_id, .. }) => self
                .collab_doc
                .with_read(|doc| {
                    let mount =
                        mount_node_of(doc, &self.mount_cache, shared_tree_id, |id, report| {
                            self.disclose_duplicate_mounts(doc, id, report)
                        })?;
                    let tree = doc.get_tree(TREE_NAME);
                    Ok(match mount {
                        Some(mount) => OwningPage::Page(Box::new(block_at(&tree, mount))),
                        None => OwningPage::Broken(holon_core::ChainBreak::OrphanedShare {
                            shared_tree_id: shared_tree_id.clone(),
                        }),
                    })
                })
                .map_err(fail),
            (WalkEnd::Mount { info, mount }, WriteTarget::Global(_)) => {
                let Some(shared) = self.loaded_shared_doc(&info.shared_tree_id) else {
                    return Ok(OwningPage::Broken(
                        holon_core::ChainBreak::SharedSubtreeNotMaterialized {
                            shared_tree_id: info.shared_tree_id.into(),
                        },
                    ));
                };
                let shared_page = shared
                    .with_read(|doc| {
                        let tree = doc.get_tree(TREE_NAME);
                        if node_is_page(&tree, info.shared_root)? {
                            return Ok(Some(block_at(&tree, info.shared_root)));
                        }
                        Ok(None)
                    })
                    .map_err(fail)?;
                Ok(OwningPage::Page(match shared_page {
                    Some(page) => Box::new(page),
                    None => mount,
                }))
            }
            (WalkEnd::Mount { info, .. }, WriteTarget::Layout(_) | WriteTarget::Shared { .. }) => {
                Err(fail(anyhow::anyhow!(
                    "the chain reaches a mount of shared tree {} outside the global doc; \
                     share_subtree refuses nested shares (ADR 0028 A7)",
                    info.shared_tree_id
                )))
            }
        }
    }

    /// The layout doc's root blocks, in tree order. Empty without a layout doc.
    pub fn layout_root_ids(&self) -> Result<Vec<String>, ApiError> {
        let Some(layout) = self.layout_doc.as_ref() else {
            return Ok(Vec::new());
        };
        layout
            .with_read(|doc| {
                let tree = doc.get_tree(TREE_NAME);
                let mut ids = Vec::new();
                for root in tree.roots() {
                    match classify(&tree, root) {
                        LiveNode::Settled(sid) => ids.push(EntityUri::block(&sid).to_string()),
                        LiveNode::HalfBorn => warn_half_born("layout_root_ids", root, "root"),
                        LiveNode::MetaUnreadable => {
                            anyhow::bail!("layout root {root:?} has no readable meta")
                        }
                    }
                }
                Ok(ids)
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("layout roots: {e:#}"),
            })
    }

    /// The loaded doc of shared tree `shared_tree_id`, under its boundary lock.
    fn loaded_shared_doc(&self, shared_tree_id: &str) -> Option<LoroDocument> {
        let doc = self
            .shared_trees
            .as_ref()
            .and_then(|store| store.get_shared_doc(shared_tree_id))?;
        // ALLOW(loro_doc_escape): re-wrapped under the same boundary lock.
        Some(LoroDocument::from_existing(doc, shared_tree_id.to_string()))
    }

    /// The Loro tree's fractional index for `id` — the adapter's internal
    /// ordering encoding the projector writes to SQL `sort_key` (ADR 0005).
    /// `None` when the node carries no index yet. Tie-disambiguated the same
    /// way as the snapshot projection (`effective_sibling_sort_keys`) so the
    /// org-scan order writeback can never overwrite a disambiguated key with
    /// the raw tied fi.
    pub async fn block_sort_key(&self, id: &str) -> Result<Option<String>, ApiError> {
        let (read_doc, tree_id) = match self.resolve_layout(id) {
            Some(target) => self.target_doc(&target),
            None => {
                let target = self.resolve_write_target(id).await?;
                // A placed page sits where its mount does.
                match self.placement_mount(&target)? {
                    Some(mount) => self.target_doc(&WriteTarget::Global(mount)),
                    None => self.target_doc(&target),
                }
            }
        };
        read_doc
            .with_read(|doc| {
                let tree = doc.get_tree(TREE_NAME);
                if tree.fractional_index(tree_id).is_none() {
                    return Ok(None);
                }
                Ok(node_sort_key(&tree, tree_id))
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("block_sort_key({id}): {e}"),
            })
    }

    /// Compare current state against a pre-import snapshot, emit CDC events
    /// for all Created, Updated, and Deleted blocks, and return the changes.
    ///
    /// Call after `doc.import(delta)` with the snapshot from
    /// `snapshot_blocks()`.
    pub async fn diff_and_emit_after_import(
        &self,
        before: HashMap<String, SnapshotBlock>,
    ) -> Vec<Change<Block>> {
        let after = self.snapshot_blocks().await;

        let remote_origin = ChangeOrigin::Remote {
            operation_id: None,
            trace_id: None,
        };

        let mut changes = Vec::new();

        // Deleted: in before, not in after
        for id in before.keys() {
            if !after.contains_key(id) {
                let change = Change::Deleted {
                    id: id.clone(),
                    origin: remote_origin.clone(),
                };
                self.emit_change(change.clone());
                changes.push(change);
            }
        }

        // Created or Updated
        for (id, snap) in &after {
            match before.get(id) {
                None => {
                    let change = Change::Created {
                        data: snap.block.clone(),
                        origin: remote_origin.clone(),
                    };
                    self.emit_change(change.clone());
                    changes.push(change);
                }
                Some(old) if diff_blocks_changed(old, snap) => {
                    let change = Change::Updated {
                        id: id.clone(),
                        data: snap.block.clone(),
                        origin: remote_origin.clone(),
                    };
                    self.emit_change(change.clone());
                    changes.push(change);
                }
                _ => {} // unchanged
            }
        }

        changes
    }

    /// The canonical live node carrying `stable_id` in the global tree.
    pub async fn find_tree_id_by_stable_id(&self, stable_id: &str) -> Option<loro::TreeID> {
        self.find_tree_id_by_stable_id_sync(stable_id)
    }

    /// The body of [`Self::find_tree_id_by_stable_id`]. Plain `fn` because it
    /// is plain work: an index probe under the doc lock, which
    /// is a `parking_lot::RwLock`. A caller that must not yield — the frontend
    /// creating a node on the keystroke path — needs this shape, and the async
    /// twin above is the wrapper, not the implementation.
    pub fn find_tree_id_by_stable_id_sync(&self, stable_id: &str) -> Option<loro::TreeID> {
        self.collab_doc
            .with_read(|doc| Ok(crate::stable_id_index::lookup(doc, stable_id)))
            // ALLOW(ok): a read-lock timeout answers "not found"; the resolver
            // callers (resolve_to_tree_id) keep the Option signature.
            .ok()
            .flatten()
    }

    /// Does `parent_id` mount a share whose document failed to load at boot?
    pub async fn mounts_failed_share(&self, parent_id: &str) -> Result<bool, ApiError> {
        let (Some(store), Some(tree_id)) = (
            self.shared_trees.as_ref(),
            self.resolve_to_tree_id(parent_id).await,
        ) else {
            return Ok(false);
        };
        let info = self
            .collab_doc
            .with_read(|doc| Ok(scan_mount_info(&doc.get_tree(TREE_NAME), tree_id)))
            .map_err(|e| ApiError::InternalError {
                message: format!("mounts_failed_share({parent_id}): read global tree failed: {e}"),
            })?;
        Ok(info.is_some_and(|info| store.load_failed(&info.shared_tree_id)))
    }

    /// Resolve a block ID string to a TreeID.
    /// Accepts both `block:{peer}:{counter}` (TreeID format) and `block:{uuid}`
    /// (stable ID). Uses cache for stable ID lookups.
    pub async fn resolve_to_tree_id(&self, id_str: &str) -> Option<loro::TreeID> {
        self.resolve_to_tree_id_sync(id_str)
    }

    /// Synchronous twin of [`Self::resolve_to_tree_id`].
    pub fn resolve_to_tree_id_sync(&self, id_str: &str) -> Option<loro::TreeID> {
        // Fast path: try parsing as TreeID directly
        if let Some(tid) = str_to_tree_id(id_str) {
            return Some(tid);
        }
        // Slow path: resolve via stable ID
        // ALLOW(entity_uri_from_raw): id/parent_id &str backend API param
        // (accepts both id formats)
        let uri = EntityUri::from_raw(id_str);
        if uri.is_block() || uri.is_sentinel() {
            return self.find_tree_id_by_stable_id_sync(uri.id());
        }
        None
    }

    /// Resolve a block ID string to TreeID, returning ApiError::BlockNotFound
    /// on failure.
    async fn require_tree_id(&self, id: &str) -> Result<loro::TreeID, ApiError> {
        self.resolve_to_tree_id(id)
            .await
            .ok_or_else(|| ApiError::BlockNotFound { id: id.to_string() })
    }

    // -- External ID mapping (foreign entity references) --

    /// Set the external ID on a tree node's metadata.
    /// This links a Loro node to a foreign entity (e.g., Todoist task).
    /// NOT used for block identity — use `STABLE_ID` for that.
    pub async fn set_external_id(
        &self,
        tree_id_str: &str,
        external_id: &str,
    ) -> anyhow::Result<()> {
        let target = self
            .resolve_write_target_checked(tree_id_str)
            .await
            .map_err(|e| anyhow::anyhow!("set_external_id: {e}"))?;
        let (write_doc, tree_id) = self.target_doc(&target);

        let ext_id = external_id.to_string();
        // STABLE_ID stores the raw ID (without block: prefix) since
        // block_uri_from_meta calls EntityUri::block() which adds the prefix.
        let raw_id = external_id
            .strip_prefix("block:")
            .unwrap_or(external_id)
            .to_string();
        write_doc.with_write(WriteOrigin::BlockOps, |doc| {
            crate::stable_id_index::write_stable_id(doc, tree_id, &raw_id)?;
            doc.get_tree(TREE_NAME)
                .get_meta(tree_id)?
                .insert(EXTERNAL_ID, loro::LoroValue::from(ext_id.as_str()))?;
            doc.commit();
            Ok(())
        })
    }

    /// Create a root-level placeholder node without emitting events.
    /// Used by reverse sync to represent document blocks that aren't in the
    /// EventBus. The `stable_id` becomes the node's STABLE_ID and is
    /// returned as a `block:` URI.
    pub async fn create_placeholder_root(&self, stable_id: &str) -> anyhow::Result<String> {
        let sid = stable_id.to_string();
        self.collab_doc.with_write(WriteOrigin::BlockOps, |doc| {
            let node = doc.get_tree(TREE_NAME).create(None)?;
            crate::stable_id_index::write_stable_id(doc, node, &sid)?;
            doc.commit();
            Ok(EntityUri::block(&sid).to_string())
        })
    }

    /// Find a tree node's ID string by its external (SQL) ID.
    /// Returns the `block:{peer}:{counter}` string, or None if not found.
    pub async fn find_tree_id_by_external_id(&self, external_id: &str) -> Option<String> {
        let ext_id_owned = external_id.to_string();
        self.collab_doc
            .with_read(|doc| {
                let tree = doc.get_tree(TREE_NAME);
                for tree_node in tree.get_nodes(false) {
                    if matches!(
                        tree_node.parent,
                        loro::TreeParentId::Deleted | loro::TreeParentId::Unexist
                    ) {
                        continue;
                    }
                    if let Ok(meta) = tree.get_meta(tree_node.id) {
                        let ext_id = meta
                            .get_typed(EXTERNAL_ID, |val| val.as_string().map(|s| s.to_string()));
                        if ext_id.as_deref() == Some(&ext_id_owned) {
                            return Ok(Some(tree_id_to_uri(tree_node.id).to_string()));
                        }
                    }
                }
                Ok(None)
            })
            .ok() // ALLOW(ok): deleted/moved tree node
            .flatten()
    }

    /// Given a Loro TreeID URI string (`block:{peer}:{counter}`), return
    /// the external_id (SQL UUID) stored on that node, if any.
    pub async fn get_external_id(&self, tree_id_str: &str) -> Option<String> {
        let tree_id = str_to_tree_id(tree_id_str)?;

        self.collab_doc
            .with_read(|doc| {
                let tree = doc.get_tree(TREE_NAME);
                let meta = tree.get_meta(tree_id)?;
                let ext_id =
                    meta.get_typed(EXTERNAL_ID, |val| val.as_string().map(|s| s.to_string()));
                Ok(ext_id)
            })
            .ok() // ALLOW(ok): deleted/moved tree node
            .flatten()
    }
}

// -- Lifecycle --

#[async_trait]
impl Lifecycle for LoroBackend {
    async fn create_new(
        doc_id: String,
        clock: std::sync::Arc<dyn holon_api::Clock>,
    ) -> Result<Self, ApiError>
    where
        Self: Sized,
    {
        let collab_doc = LoroDocument::new(doc_id).map_err(|e| ApiError::InternalError {
            message: format!("Failed to create document: {}", e),
        })?;
        let collab_doc = Arc::new(collab_doc);
        Self::initialize_schema(&collab_doc).await?;
        Ok(Self {
            collab_doc,
            layout_doc: None,
            subscribers: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            event_log: Arc::new(Mutex::new(EventRing::new(DEFAULT_EVENT_RING_CAPACITY))),
            shared_trees: None,
            mount_cache: MountCache::default(),
            condition_bus: None,
            clock,
        })
    }

    async fn open_existing(
        doc_id: String,
        clock: std::sync::Arc<dyn holon_api::Clock>,
    ) -> Result<Self, ApiError>
    where
        Self: Sized,
    {
        Self::create_new(doc_id, clock).await
    }

    async fn dispose(&self) -> Result<(), ApiError> {
        Ok(())
    }
}

// -- ChangeNotifications --

#[async_trait]
impl ChangeNotifications<Block> for LoroBackend {
    async fn watch_changes_since(
        &self,
        position: StreamPosition,
    ) -> Pin<Box<dyn Stream<Item = std::result::Result<Vec<Change<Block>>, ApiError>> + Send>> {
        let mut replay_items = Vec::new();

        if let StreamPosition::Version(ref watermark) = position {
            // Watermark replay from the bounded ring (see `event_ring`):
            // exactly the changes with seq >= watermark. A watermark that has
            // been evicted fails loud — the subscriber must re-sync from
            // `Beginning` — instead of silently replaying partial history.
            let replay = crate::event_ring::watermark_from_token(watermark).and_then(|w| {
                self.event_log
                    .lock()
                    .unwrap()
                    .replay_since(w)
                    .map_err(|expired| ApiError::InternalError {
                        message: expired.to_string(),
                    })
            });
            match replay {
                Ok(events) => replay_items.extend(events),
                Err(e) => {
                    tracing::error!("[LoroBackend] watch_changes_since: {e}");
                    let error_stream = tokio_stream::iter(vec![Err(e)]);
                    let (_tx, rx) =
                        mpsc::channel::<std::result::Result<Vec<Change<Block>>, ApiError>>(100);
                    return Box::pin(error_stream.chain(ReceiverStream::new(rx)));
                }
            }
        }

        if matches!(position, StreamPosition::Beginning) {
            match self
                .collab_doc
                .with_read(|doc| {
                    let tree = doc.get_tree(TREE_NAME);
                    let mut blocks = Vec::new();
                    for tree_node in tree.get_nodes(false) {
                        if matches!(
                            tree_node.parent,
                            loro::TreeParentId::Deleted | loro::TreeParentId::Unexist
                        ) {
                            continue;
                        }
                        let parent_tid = match tree_node.parent {
                            loro::TreeParentId::Node(pid) => Some(pid),
                            _ => None,
                        };
                        let block = read_block_from_tree(&tree, tree_node.id, parent_tid);
                        blocks.push(block);
                    }
                    anyhow::Ok(blocks)
                })
                .map_err(|e| ApiError::InternalError {
                    message: format!("Failed to get current blocks: {}", e),
                })
                .and_then(|mut blocks| {
                    // The replay is this device's whole block set, so the
                    // device-local layout doc belongs in it alongside the
                    // replicated tree.
                    blocks.extend(self.layout_blocks(&holon_api::repository::Traversal::ALL)?);
                    Ok(blocks)
                }) {
                Ok(current_blocks) => {
                    for block in current_blocks {
                        replay_items.push(Change::Created {
                            data: block,
                            origin: ChangeOrigin::Remote {
                                operation_id: None,
                                trace_id: None,
                            },
                        });
                    }
                }
                Err(e) => {
                    let error_stream = tokio_stream::iter(vec![Err(e)]);
                    let (_tx, rx) =
                        mpsc::channel::<std::result::Result<Vec<Change<Block>>, ApiError>>(100);
                    let live_stream = ReceiverStream::new(rx);
                    return Box::pin(error_stream.chain(live_stream));
                }
            }
        }

        let (tx, rx) = mpsc::channel::<std::result::Result<Vec<Change<Block>>, ApiError>>(100);
        {
            let mut subscribers = self.subscribers.lock().await;
            subscribers.push(tx);
        }

        let replay_batch = if replay_items.is_empty() {
            vec![]
        } else {
            vec![replay_items]
        };
        let replay_stream = tokio_stream::iter(replay_batch.into_iter().map(Ok));
        let live_stream = ReceiverStream::new(rx);
        Box::pin(replay_stream.chain(live_stream))
    }

    async fn get_current_version(&self) -> std::result::Result<Vec<u8>, ApiError> {
        // Watermark into the change ring (was: a full-history Loro snapshot
        // export per call — document-sized and semantically unused). Mirrors
        // `MemoryBackend::get_current_version`.
        Ok(self
            .event_log
            .lock()
            .unwrap()
            .next_seq()
            .to_le_bytes()
            .to_vec())
    }
}

// -- CoreOperations --

impl LoroBackend {
    /// `parent_id`'s children in the rows' tree, the tree the SQL `block` rows
    /// and every write-authority reader see: a block-share mount is listed as
    /// itself and lists its shared root; a page-share mount stands for its
    /// page. Structural ops read [`Self::list_children_through_mount`].
    pub async fn list_row_children(&self, parent_id: &str) -> Result<Vec<String>, ApiError> {
        self.list_children_as(parent_id, MountRead::Rows).await
    }

    /// `parent_id`'s children with every mount read THROUGH: a mount answers
    /// its shared root's children, and a page lists a mounted share's root in
    /// the mount's place. For structural ops, which write into the shared doc
    /// the mount routes to; other readers use [`Self::list_row_children`].
    pub async fn list_children_through_mount(
        &self,
        parent_id: &str,
    ) -> Result<Vec<String>, ApiError> {
        self.list_children_as(parent_id, MountRead::Through).await
    }

    /// The block `id` as its SQL row: a block-share root hangs under its
    /// mount, a block inside a share carries the share's id, and a
    /// block-share mount carries its row's fields.
    pub async fn get_row_block(&self, id: &str) -> Result<Block, ApiError> {
        let mut block = self.get_block(id).await?;
        if let Some(mount) = self.block_share_mount_of(id).await? {
            block.parent_id = mount;
        }
        let tid = match self.resolve_write_target(id).await? {
            WriteTarget::Global(tid) => tid,
            WriteTarget::Shared { shared_tree_id, .. } => {
                crate::shared_tree::stamp_shared_row(&mut block, shared_tree_id.as_str());
                return Ok(block);
            }
            WriteTarget::Layout(_) => return Ok(block),
        };
        self.collab_doc
            .with_read(|doc| as_row(&doc.get_tree(TREE_NAME), tid, block))
            .map_err(|e| ApiError::InternalError {
                message: format!("get_row_block({id}): {e:#}"),
            })
    }

    /// The mount of the block share whose root is `id`; `None` for any other
    /// block.
    async fn block_share_mount_of(&self, id: &str) -> Result<Option<EntityUri>, ApiError> {
        let WriteTarget::Shared {
            shared_tree_id,
            doc,
            tree_id,
        } = self.resolve_write_target(id).await?
        else {
            return Ok(None);
        };
        if get_node_parent(&doc.get_tree(TREE_NAME), tree_id).is_some() {
            return Ok(None);
        }
        self.collab_doc
            .with_read(|global| {
                let tree = global.get_tree(TREE_NAME);
                let Some(mount) = crate::shared_tree::find_mount_node(&tree, &shared_tree_id)
                else {
                    return Ok(None);
                };
                let info = read_mount_info(&tree, mount)?.ok_or_else(|| {
                    anyhow::anyhow!(
                        "mount {mount:?} of shared tree {shared_tree_id} has no mount record"
                    )
                })?;
                Ok(match mount_is_block_share(&info)? {
                    true => Some(block_uri_from_meta(&tree.get_meta(mount)?, mount)),
                    false => None,
                })
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("block_share_mount_of({id}): {e:#}"),
            })
    }

    async fn list_children_as(
        &self,
        parent_id: &str,
        at_mount: MountRead,
    ) -> Result<Vec<String>, ApiError> {
        let shared_trees = self.shared_trees.clone();

        // Read through, the mount stands in for the shared root, so ITS
        // children are the shared root's children: the write path reads the
        // mount id that way (`route_through_mount`).
        let mount_route = match self.resolve_to_tree_id(parent_id).await {
            Some(tree_id) => {
                // ALLOW(entity_uri_from_raw): id/parent_id &str backend API
                // param
                let parent_uri = EntityUri::from_raw(parent_id);
                self.route_through_mount(&parent_uri, tree_id)?
                    .map(|route| (route, tree_id))
            }
            None => None,
        };
        if let Some((route, mount)) = mount_route {
            let ParentWriteTarget::Shared { doc, .. } = route.target else {
                unreachable!("route_through_mount only ever resolves to a shared doc");
            };
            if at_mount == MountRead::Rows && self.is_block_share_mount(mount)? {
                return shared_roots(&doc, parent_id).map_err(|e| ApiError::InternalError {
                    message: format!("list the shared root under mount {parent_id}: {e:#}"),
                });
            }
            let shared_root =
                uri_to_tree_id(&route.parent).expect("mount info carries the shared root's TreeID");
            return self.children_in_doc(&doc, shared_root, parent_id);
        }

        // A parent inside a shared subtree lives in that share's doc, not in
        // the global tree it was pruned from. Reading its children from the
        // global tree finds nothing — and `delete_subtree` / `move_block` walk
        // children, so an unrouted read makes every structural op on shared
        // content fail.
        if let Some(WriteTarget::Layout(tree_id)) = self.resolve_layout(parent_id) {
            return self.children_in_layout(tree_id, parent_id);
        }

        if let Some((doc, tree_id)) = self.shared_read_target(parent_id).await? {
            return self.children_in_doc(&doc, tree_id, parent_id);
        }

        self.collab_doc
            .with_read(|doc| {
                let tree = doc.get_tree(TREE_NAME);

                // ALLOW(entity_uri_from_raw): id/parent_id &str backend API
                // param (accepts both id formats)
                let parent_uri = EntityUri::from_raw(parent_id);
                // `Ok(None)` ⇒ no_parent/sentinel ⇒ the tree roots.
                let children_tids = match resolve_parent_tree_id(doc, &parent_uri)? {
                    None => tree.roots(),
                    Some(tree_id) => tree.children(tree_id).unwrap_or_default(),
                };

                let mut result = Vec::new();
                for tid in &children_tids {
                    if at_mount == MountRead::Rows
                        && is_mount_node(&tree, *tid)
                        && scan_mount_info(&tree, *tid).is_none()
                    {
                        anyhow::bail!(
                            "mount node {tid:?} under {parent_id} has no readable mount record, so \
                             its shared tree is unknown"
                        );
                    }
                    if is_mount_node(&tree, *tid)
                        && let (Some(store), Some(info)) =
                            (&shared_trees, scan_mount_info(&tree, *tid))
                        && (at_mount == MountRead::Through || !mount_is_block_share(&info)?)
                        && let Some(shared_doc) = store.get_shared_doc(&info.shared_tree_id)
                    {
                        let shared_tree = shared_doc.get_tree(TREE_NAME);
                        for shared_root in shared_tree.roots() {
                            let sid = match classify(&shared_tree, shared_root) {
                                LiveNode::Settled(sid) => sid,
                                LiveNode::HalfBorn => {
                                    warn_half_born("list_children", shared_root, parent_id);
                                    continue;
                                }
                                LiveNode::MetaUnreadable => {
                                    return Err(anyhow::anyhow!(
                                        "shared tree root {shared_root:?} has no readable meta"
                                    ));
                                }
                            };
                            result.push(EntityUri::block(&sid).to_string());
                        }
                        continue;
                    }
                    // A half-born child is withheld, never an `Err`: callers
                    // poll `children` until the ids they expect appear, so
                    // absence is recoverable while an error aborts their
                    // ingest. Withholding it also withholds its subtree — this
                    // answer is one sibling level, and a caller that descends
                    // does so through an id it never received.
                    let sid = match classify(&tree, *tid) {
                        LiveNode::Settled(sid) => sid,
                        LiveNode::HalfBorn => {
                            warn_half_born("list_children", *tid, parent_id);
                            continue;
                        }
                        LiveNode::MetaUnreadable => {
                            return Err(anyhow::anyhow!("child {tid:?} has no readable meta"));
                        }
                    };
                    result.push(EntityUri::block(&sid).to_string());
                }
                Ok(result)
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to list children: {}", e),
            })
    }
    fn is_block_share_mount(&self, mount: loro::TreeID) -> Result<bool, ApiError> {
        self.collab_doc
            .with_read(|doc| {
                let tree = doc.get_tree(TREE_NAME);
                let info = read_mount_info(&tree, mount)?
                    .ok_or_else(|| anyhow::anyhow!("mount {mount:?} has no mount record"))?;
                mount_is_block_share(&info)
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("is_block_share_mount({mount:?}): {e:#}"),
            })
    }
}

/// How a children read answers a share mount.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MountRead {
    /// The rows' tree: [`LoroBackend::list_row_children`].
    Rows,
    /// Through the mount: [`LoroBackend::list_children_through_mount`].
    Through,
}

fn mount_is_block_share(info: &crate::shared_tree::MountInfo) -> anyhow::Result<bool> {
    Ok(matches!(info.kind()?, crate::shared_tree::ShareKind::Block))
}

/// The settled roots of a shared doc, as `block:` uris; `parent_id` names the
/// reader in the half-born warning.
fn shared_roots(doc: &loro::LoroDoc, parent_id: &str) -> anyhow::Result<Vec<String>> {
    let tree = doc.get_tree(TREE_NAME);
    let mut out = Vec::new();
    for root in tree.roots() {
        match classify(&tree, root) {
            LiveNode::Settled(sid) => out.push(EntityUri::block(&sid).to_string()),
            LiveNode::HalfBorn => warn_half_born("list_children", root, parent_id),
            LiveNode::MetaUnreadable => {
                anyhow::bail!("shared tree root {root:?} has no readable meta")
            }
        }
    }
    Ok(out)
}

#[async_trait]
impl CoreOperations for LoroBackend {
    async fn get_block(&self, id: &str) -> Result<Block, ApiError> {
        // A shared block's stable id is absent from the global tree (pruned at
        // share time), so a global-only resolver would return `BlockNotFound`.
        self.read_placed_block(id, |_, _, block| Ok(block)).await
    }

    async fn get_all_blocks(
        &self,
        traversal: holon_api::repository::Traversal,
    ) -> Result<Vec<Block>, ApiError> {
        self.under_main_guard(|| {
            // Collect mount node info from personal tree so we can follow them
            // after
            let shared_trees = self.shared_trees.clone();

            let (mut result, mounts) = self
                .collab_doc
                .with_read(|doc| {
                    let tree = doc.get_tree(TREE_NAME);
                    let mut blocks = Vec::new();
                    let mut mount_infos = Vec::new();

                    for tree_node in tree.get_nodes(false) {
                        if matches!(
                            tree_node.parent,
                            loro::TreeParentId::Deleted | loro::TreeParentId::Unexist
                        ) {
                            continue;
                        }

                        let depth = compute_depth(&tree, tree_node.parent);

                        if !traversal.includes_level(depth) {
                            continue;
                        }

                        // Check if this is a mount node — skip it and record
                        // info for later
                        if is_mount_node(&tree, tree_node.id) {
                            if let Some(info) = scan_mount_info(&tree, tree_node.id) {
                                let mount_parent = match tree_node.parent {
                                    loro::TreeParentId::Node(pid) => {
                                        let meta = tree.get_meta(pid)?;
                                        block_uri_from_meta(&meta, pid)
                                    }
                                    _ => EntityUri::no_parent(),
                                };
                                mount_infos.push((info, mount_parent, depth));
                            }
                            continue;
                        }

                        let parent_tid = match tree_node.parent {
                            loro::TreeParentId::Node(pid) => Some(pid),
                            _ => None,
                        };
                        let block = read_block_from_tree(&tree, tree_node.id, parent_tid);
                        blocks.push(block);
                    }

                    Ok((blocks, mount_infos))
                })
                .map_err(|e| ApiError::InternalError {
                    message: format!("Failed to get all blocks: {}", e),
                })?;

            // The device-local layout lives in its own doc; it is part of THIS
            // device's block set even though it is outside the replication set.
            result.extend(self.layout_blocks(&traversal)?);

            #[cfg(test)]
            crate::iroh_advertiser::holds::at_share_lookup(&self.collab_doc);
            // Follow mount nodes into shared trees
            if let Some(store) = &shared_trees {
                for (mount_info, mount_parent, mount_depth) in &mounts {
                    if let Some(shared_doc) = store.get_shared_doc(&mount_info.shared_tree_id) {
                        let shared_tree = shared_doc.get_tree(TREE_NAME);
                        collect_shared_tree_blocks(
                            &shared_tree,
                            mount_parent.clone(),
                            *mount_depth,
                            &traversal,
                            &mut result,
                        );
                    }
                }
            }

            Ok(result)
        })
    }

    async fn list_children(&self, parent_id: &str) -> Result<Vec<String>, ApiError> {
        self.list_children_through_mount(parent_id).await
    }

    async fn create_block(
        &self,
        parent_id: EntityUri,
        content: BlockContent,
        id: Option<EntityUri>,
    ) -> Result<Block, ApiError> {
        self.create_block_with_properties(
            parent_id,
            content,
            id,
            &HashMap::new(),
            &holon_api::BlockEdges::default(),
        )
        .await
    }

    async fn update_block(&self, id: &str, content: BlockContent) -> Result<(), ApiError> {
        let target = self.resolve_write_target_checked(id).await?;
        let (write_doc, tree_id) = self.target_doc(&target);
        let block_before = self.get_block(id).await?;
        let content_clone = content.clone();

        write_doc
            .with_write(WriteOrigin::BlockOps, |doc| {
                let tree = doc.get_tree(TREE_NAME);
                let meta = tree.get_meta(tree_id)?;
                write_content_to_meta(doc, &meta, &content)?;
                meta.insert("updated_at", loro::LoroValue::from(self.now_millis()))?;
                doc.commit();
                Ok(())
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to update block: {}", e),
            })?;

        let mut updated_block = block_before;
        updated_block.set_block_content(content_clone);

        self.emit_change(Change::Updated {
            id: id.to_string(),
            data: updated_block,
            origin: ChangeOrigin::local_with_current_span(),
        });
        Ok(())
    }

    /// Delete a block from the Loro tree. Idempotent: already-deleted and
    /// never-seeded blocks are a no-op success (no `Change::Deleted` emitted —
    /// the concurrent deleter or prior operation already handled it).
    async fn delete_block(&self, id: &str) -> Result<(), ApiError> {
        // Route to the doc that actually holds the live node (global or a
        // shared subtree). `BlockNotFound` means already-gone (never seeded or
        // concurrently deleted) — idempotent success, no emit (R-2).
        let target = match self.resolve_write_target(id).await {
            Ok(target) => target,
            Err(ApiError::BlockNotFound { .. }) => return Ok(()),
            Err(e) => return Err(e),
        };
        // Every route that reaches here would pair the removal with an
        // inverse that cannot bring an exited share back.
        self.refuse_removing_shares(&target, id)?;
        let (write_doc, tree_id) = self.target_doc(&target);

        let mut did_delete = false;
        write_doc
            .with_write(WriteOrigin::BlockOps, |doc| {
                let tree = doc.get_tree(TREE_NAME);
                // A block's mergeable children are ROOT containers, which
                // `tree.delete` leaves alive holding the block's content. Name
                // them while the subtree still exists, purge them once it is
                // gone.
                let roots = crate::deleted_container_purge::subtree_roots(&tree, tree_id)?;
                match tree.delete(tree_id) {
                    Ok(()) => {
                        crate::deleted_container_purge::purge_roots(doc, &roots)?;
                        doc.commit();
                        did_delete = true;
                        Ok(())
                    }
                    Err(loro::LoroError::TreeError(
                        loro::LoroTreeError::TreeNodeNotExist(_)
                        | loro::LoroTreeError::TreeNodeDeletedOrNotExist(_),
                    )) => Ok(()),
                    Err(e) => Err(e.into()),
                }
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to delete block: {}", e),
            })?;

        if did_delete {
            self.emit_change(Change::Deleted {
                id: id.to_string(),
                origin: ChangeOrigin::local_with_current_span(),
            });
        }
        Ok(())
    }

    async fn move_block(
        &self,
        id: &EntityUri,
        new_parent: EntityUri,
        after: Option<EntityUri>,
    ) -> Result<(), ApiError> {
        // Route by the doc that owns the source node, and reject a cross-doc
        // relocation up front (before any mutation). A move whose source and
        // destination-parent resolve to different docs (into/out of a shared
        // subtree, or between two shared subtrees) is not expressible as a
        // single Loro `mov`. Same-doc moves route to the owning doc.
        let (source_target, subject) = self.resolve_move_subject(id).await?;
        let parent_route = self
            .resolve_write_target_for_parent(&new_parent, Some(id))
            .await?;
        if source_target.doc_key() != parent_route.doc_key() {
            return Err(ApiError::InvalidOperation {
                message: format!(
                    "cross-boundary move of a shared subtree is not supported yet: block {id} \
                     lives in doc {:?} but new parent {new_parent} lives in doc {:?}",
                    source_target.doc_key(),
                    parent_route.doc_key()
                ),
            });
        }
        // A mount destination means "under the shared root it stands for".
        let new_parent = parent_route.parent.clone();
        // An anchor that is a placed page sits where its mount does.
        let after = match after {
            Some(anchor) => {
                let anchor_target = self.resolve_write_target(anchor.as_str()).await?;
                Some(match self.placement_mount(&anchor_target)? {
                    Some(mount) => self.mount_placement(mount)?.1,
                    None => anchor,
                })
            }
            None => None,
        };

        let block_before = self.get_block(id.as_str()).await?;
        let (write_doc, tree_id) = self.target_doc(&source_target);

        // Domain-level precondition (ADR 0005): the primary cycle / structure
        // guard, run before adapter dispatch. `tree.mov` below re-checks cycles
        // natively as defense-in-depth.
        write_doc
            .with_read(|doc| {
                let tree = doc.get_tree(TREE_NAME);
                Ok(BlockMutation::Move {
                    id: subject.clone(),
                    new_parent: new_parent.clone(),
                    after: after.clone(),
                }
                .validate(&LoroTreeView::build(&tree)?))
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("move_block precondition read failed: {e}"),
            })?
            .map_err(ApiError::from)?;

        write_doc
            .with_write(WriteOrigin::BlockOps, |doc| {
                let tree = doc.get_tree(TREE_NAME);
                let new_parent_tree_id = resolve_parent_tree_id(doc, &new_parent)?;

                // LoroTree.mov re-checks cycles natively (defense-in-depth).
                tree.mov(tree_id, new_parent_tree_id)?;

                if let Some(after_uri) = &after {
                    let after_tid = resolve_parent_tree_id(doc, after_uri)?
                        .ok_or_else(|| anyhow::anyhow!("after-anchor {after_uri} is the root"))?;
                    tree.mov_after(tree_id, after_tid)?;
                }

                let meta = tree.get_meta(tree_id)?;
                meta.insert("updated_at", loro::LoroValue::from(self.now_millis()))?;
                doc.commit();
                Ok(())
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to move block: {}", e),
            })?;

        let mut moved_block = block_before;
        moved_block.parent_id = new_parent;

        self.emit_change(Change::Updated {
            id: id.to_string(),
            data: moved_block,
            origin: ChangeOrigin::local_with_current_span(),
        });
        Ok(())
    }

    /// The blocks of `ids` as their rows, in input order: a block-share mount
    /// carries its row's fields, a block inside a shared doc reads as
    /// [`LoroBackend::get_row_block`]; an id no doc holds is an error; a
    /// tombstoned block is left out.
    async fn get_blocks(&self, ids: Vec<String>) -> Result<Vec<Block>, ApiError> {
        let mut global = Vec::new();
        let mut layout = Vec::new();
        let mut shared = Vec::new();
        for (at, id) in ids.iter().enumerate() {
            match self.resolve_write_target(id).await? {
                WriteTarget::Global(tid) => global.push((at, tid)),
                WriteTarget::Layout(tid) => layout.push((at, tid)),
                WriteTarget::Shared { .. } => shared.push(at),
            }
        }
        let mut out: Vec<Option<Block>> = vec![None; ids.len()];
        if !global.is_empty() {
            read_alive_into(&self.collab_doc, &global, &mut out)?;
        }
        if !layout.is_empty() {
            read_alive_into(self.layout_doc(), &layout, &mut out)?;
        }
        for at in shared {
            out[at] = Some(self.get_row_block(&ids[at]).await?);
        }
        Ok(out.into_iter().flatten().collect())
    }

    async fn create_blocks(&self, blocks: Vec<NewBlock>) -> Result<Vec<Block>, ApiError> {
        let now = self.now_millis();

        if blocks.is_empty() {
            return Ok(Vec::new());
        }

        // Route the whole batch by parent. Every block must land in the SAME
        // doc: a batch straddling the global doc and a shared subtree (or two
        // shared subtrees) is rejected loudly — a Loro commit can't span docs,
        // and intra-batch parent chains (a block whose parent is a sibling
        // created earlier in the same batch, not yet in any tree) make
        // per-block regrouping ambiguous. Interim: single-doc batches only.
        let mut blocks = blocks;
        let mut owning: Option<ParentWriteTarget> = None;
        for nb in &mut blocks {
            if let Some(after) = &nb.after
                && uri_to_tree_id(after).is_some()
            {
                self.resolve_write_target(after.as_str()).await?;
            }
            let route = self
                .resolve_write_target_for_parent(&nb.parent_id, nb.id.as_ref())
                .await?;
            // A mount parent is rewritten to the shared root it stands for, so
            // the node resolves inside the doc it now lands in.
            nb.parent_id = route.parent;
            let target = route.target;
            match &owning {
                None => owning = Some(target),
                Some(prev) if prev.doc_key() == target.doc_key() => {}
                Some(prev) => {
                    return Err(ApiError::InvalidOperation {
                        message: format!(
                            "create_blocks: batch straddles two docs ({:?} vs {:?}); cross-doc \
                             batch creation into a shared subtree is not supported",
                            prev.doc_key(),
                            target.doc_key()
                        ),
                    });
                }
            }
        }
        let owning = owning.expect("non-empty batch resolves at least one parent target");
        let write_doc = self.parent_doc(&owning);
        let created_blocks = write_doc
            .with_write(WriteOrigin::BlockOps, |doc| {
                let tree = doc.get_tree(TREE_NAME);
                let mut created = Vec::new();

                for new_block in blocks {
                    let stable_id = match &new_block.id {
                        Some(uri) => uri.id().to_string(),
                        None => uuid::Uuid::new_v4().to_string(),
                    };
                    let child_uri = new_block
                        .id
                        .clone()
                        // ALLOW(entity_uri_block_panics_on_bad_input): this arm
                        // runs only when `new_block.id` is None, where
                        // `stable_id` is the UUID minted just above
                        .unwrap_or_else(|| EntityUri::block(&stable_id));
                    let parent_tree_id =
                        resolve_parent_tree_id_for_create(doc, &new_block.parent_id, &child_uri)?;
                    let node = tree.create(parent_tree_id)?;
                    crate::stable_id_index::write_stable_id(doc, node, &stable_id)?;
                    let meta = tree.get_meta(node)?;
                    write_content_to_meta(doc, &meta, &new_block.content)?;
                    meta.insert("created_at", loro::LoroValue::from(now))?;
                    meta.insert("updated_at", loro::LoroValue::from(now))?;

                    // Handle `after` positioning
                    if let Some(after_uri) = &new_block.after
                        && let Some(after_tid) = uri_to_tree_id(after_uri)
                    {
                        tree.mov_after(node, after_tid)?;
                    }

                    let block_id = EntityUri::block(&stable_id);
                    let parent_uri = match parent_tree_id {
                        Some(pid) => {
                            let parent_meta = tree.get_meta(pid)?;
                            block_uri_from_meta(&parent_meta, pid)
                        }
                        None => new_block.parent_id.clone(),
                    };

                    let mut block =
                        Block::from_block_content(block_id, parent_uri, new_block.content);
                    block.created_at = now;
                    block.updated_at = now;
                    created.push(block);
                }

                doc.commit();
                Ok(created)
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to create blocks: {}", e),
            })?;

        for block in &created_blocks {
            self.emit_change(Change::Created {
                data: block.clone(),
                origin: ChangeOrigin::local_with_current_span(),
            });
        }

        Ok(created_blocks)
    }

    async fn delete_blocks(&self, ids: Vec<String>) -> Result<(), ApiError> {
        let mut seen = std::collections::HashSet::new();
        let unique_ids: Vec<_> = ids
            .into_iter()
            .filter(|id| seen.insert(id.clone()))
            .collect();
        let mut resolved = Vec::with_capacity(unique_ids.len());
        for id in &unique_ids {
            let tid = self.require_tree_id(id).await?;
            self.refuse_removing_shares(&WriteTarget::Global(tid), id)?;
            resolved.push(tid);
        }

        self.collab_doc
            .with_write(WriteOrigin::BlockOps, move |doc| {
                let tree = doc.get_tree(TREE_NAME);
                // Name every doomed subtree's root containers before ANY
                // delete: one id in the batch may be an ancestor of another,
                // and a deleted node no longer names its roots.
                let mut roots = Vec::new();
                for tid in &resolved {
                    roots.extend(crate::deleted_container_purge::subtree_roots(&tree, *tid)?);
                }
                for tid in &resolved {
                    tree.delete(*tid)?;
                }
                crate::deleted_container_purge::purge_roots(doc, &roots)?;
                doc.commit();
                Ok(())
            })
            .map_err(|e| ApiError::InternalError {
                message: format!("Failed to delete blocks: {}", e),
            })?;

        for id in unique_ids {
            self.emit_change(Change::Deleted {
                id,
                origin: ChangeOrigin::local_with_current_span(),
            });
        }

        Ok(())
    }
}

// -- P2POperations (stubs) --

#[async_trait]
impl P2POperations for LoroBackend {
    async fn get_node_id(&self) -> String {
        "local-only".to_string()
    }

    async fn connect_to_peer(&self, _: String) -> Result<(), ApiError> {
        Err(ApiError::NetworkError {
            message: "P2P sync requires the iroh advertiser (not wired to LoroBackend)".to_string(),
        })
    }

    async fn accept_connections(&self) -> Result<(), ApiError> {
        Err(ApiError::NetworkError {
            message: "P2P sync requires the iroh advertiser (not wired to LoroBackend)".to_string(),
        })
    }
}

#[cfg(test)]
mod h3_property_convergence_tests {
    use loro::ExportMode;
    use loro::LoroDoc;

    use super::*;

    /// serde_json's default float parser is a fast approximation that lands up
    /// to 1 ULP from the float that was written; the workspace turns on
    /// `float_roundtrip` so a stored number is not silently changed on the way
    /// back out.
    #[test]
    fn a_stored_float_property_comes_back_to_the_last_bit() {
        let drifter = -57093562.380749084_f64;
        let encoded = encode_property_value("quantity", &Value::Float(drifter)).unwrap();
        let json = encoded
            .as_string()
            .expect("a property is stored as a JSON string");
        let Value::Float(back) = decode_property_json("quantity", json.as_str()) else {
            panic!("quantity must decode as a float: {json:?}");
        };
        assert_eq!(back.to_bits(), drifter.to_bits(), "got {back:?}");
    }

    /// Bidirectional delta exchange — the deterministic equivalent of two peers
    /// reaching the same merged state.
    fn sync_pair(a: &LoroDoc, b: &LoroDoc) {
        let a_delta = a.export(ExportMode::updates(&b.oplog_vv())).unwrap();
        if !a_delta.is_empty() {
            b.import(&a_delta).unwrap();
        }
        let b_delta = b.export(ExportMode::updates(&a.oplog_vv())).unwrap();
        if !b_delta.is_empty() {
            a.import(&b_delta).unwrap();
        }
    }

    fn seed_node(doc: &LoroDoc, props: &HashMap<String, Value>) -> loro::TreeID {
        let tree = doc.get_tree(TREE_NAME);
        let node = tree.create(None).unwrap();
        let meta = tree.get_meta(node).unwrap();
        replace_properties_in_meta(&meta, props).unwrap();
        doc.commit();
        node
    }

    fn read_props(doc: &LoroDoc, node: loro::TreeID) -> HashMap<String, Value> {
        let tree = doc.get_tree(TREE_NAME);
        let meta = tree.get_meta(node).unwrap();
        read_properties_from_meta(&meta)
    }

    fn s(v: &str) -> Value {
        Value::String(v.to_string())
    }

    /// H3 core: two peers concurrently set *different* properties. Per-property
    /// LoroMap keys merge so both survive. The pre-H3 single-JSON-blob would
    /// have dropped one peer's whole change to blob-level LWW.
    #[test]
    fn concurrent_distinct_properties_both_survive() {
        let base = LoroDoc::new();
        let node = seed_node(&base, &HashMap::from([("STATUS".to_string(), s("open"))]));

        let peer_a = base.fork();
        let peer_b = base.fork();

        let meta_a = peer_a.get_tree(TREE_NAME).get_meta(node).unwrap();
        apply_field_changes_to_meta(&meta_a, &[("TODO".to_string(), Value::Null, s("DONE"))])
            .unwrap();
        peer_a.commit();

        let meta_b = peer_b.get_tree(TREE_NAME).get_meta(node).unwrap();
        apply_field_changes_to_meta(&meta_b, &[("PRIORITY".to_string(), Value::Null, s("A"))])
            .unwrap();
        peer_b.commit();

        sync_pair(&peer_a, &peer_b);

        for doc in [&peer_a, &peer_b] {
            let props = read_props(doc, node);
            assert_eq!(props.get("STATUS"), Some(&s("open")), "untouched key kept");
            assert_eq!(props.get("TODO"), Some(&s("DONE")), "peer A's change kept");
            assert_eq!(props.get("PRIORITY"), Some(&s("A")), "peer B's change kept");
        }
    }

    /// A pre-H3 block carries the legacy single-blob string. It reads back
    /// correctly, and the first write migrates it to the nested map and drops
    /// the legacy key (self-healing — no lingering dual representation).
    #[test]
    fn legacy_blob_is_read_then_migrated_on_write() {
        let doc = LoroDoc::new();
        let tree = doc.get_tree(TREE_NAME);
        let node = tree.create(None).unwrap();
        let meta = tree.get_meta(node).unwrap();
        let json =
            serde_json::to_string(&HashMap::from([("TODO".to_string(), s("TODO"))])).unwrap();
        meta.insert(PROPERTIES, loro::LoroValue::from(json.as_str()))
            .unwrap();
        doc.commit();

        assert_eq!(
            read_properties_from_meta(&meta).get("TODO"),
            Some(&s("TODO"))
        );

        merge_properties_into_meta(&meta, &HashMap::from([("PRIORITY".to_string(), s("B"))]))
            .unwrap();
        doc.commit();

        assert!(
            meta.get(PROPERTIES).is_none(),
            "legacy blob deleted after migrating write"
        );
        let props = read_properties_from_meta(&meta);
        assert_eq!(
            props.get("TODO"),
            Some(&s("TODO")),
            "legacy value carried into nested map"
        );
        assert_eq!(props.get("PRIORITY"), Some(&s("B")));
    }

    /// `replace_properties_in_meta` is the EXACT-set writer: keys absent from
    /// the new set are deleted, down to the empty set.
    #[test]
    fn replace_deletes_absent_keys() {
        let doc = LoroDoc::new();
        let node = seed_node(
            &doc,
            &HashMap::from([("A".to_string(), s("1")), ("B".to_string(), s("2"))]),
        );
        let meta = doc.get_tree(TREE_NAME).get_meta(node).unwrap();

        replace_properties_in_meta(&meta, &HashMap::from([("A".to_string(), s("9"))])).unwrap();
        doc.commit();
        let props = read_properties_from_meta(&meta);
        assert_eq!(props.get("A"), Some(&s("9")), "kept key updated");
        assert_eq!(props.get("B"), None, "absent key deleted");

        replace_properties_in_meta(&meta, &HashMap::new()).unwrap();
        doc.commit();
        assert!(
            read_properties_from_meta(&meta).is_empty(),
            "empty set clears all"
        );
    }

    /// Regression (intent-divergence): reserved block COLUMNS (`updated_at`,
    /// `created_at`, `id`, …) must NEVER survive as generic properties. Org
    /// ingest lifts drawer keys like `:UPDATED_AT:` into `block.properties`,
    /// which land in the Loro PROPERTIES_MAP. Left in, the Loro-read block's
    /// `properties` carries `{"updated_at": …}` while the SQL-read block's
    /// stays `{}` (SQL routes each to its own column) — so `blocks_differ`
    /// fires, yet `block_diff_params` can't represent it (`updated_at`
    /// collides with the always-emitted bookkeeping `updated_at` via
    /// `or_insert`), producing a bookkeeping-only update that decodes to
    /// zero typed ops and trips the consolidator's `agrees_with_ops`
    /// divergence. The read boundary strips them so Loro's `properties`
    /// agrees with SQL's by construction.
    #[test]
    fn reserved_column_keys_are_stripped_from_properties() {
        let doc = LoroDoc::new();
        let node = seed_node(
            &doc,
            &HashMap::from([
                ("updated_at".to_string(), Value::Integer(1783768599379)),
                ("created_at".to_string(), Value::Integer(1783768500000)),
                ("id".to_string(), s("block:leaked")),
                ("sort_key".to_string(), s("A0")),
                // Edge fields leak in as empty `Array([])` and trip the same
                // divergence — they must be stripped too.
                ("tags".to_string(), Value::Array(vec![])),
                ("requires".to_string(), Value::Array(vec![])),
                ("advice_suppressed".to_string(), Value::Array(vec![])),
                // `collapsed` is deliberately NOT stripped here — it lives in
                // properties and `read_block_from_tree` lifts it to the typed
                // slot.
                ("collapsed".to_string(), Value::Boolean(true)),
                // A genuine domain property must survive untouched.
                ("sequence".to_string(), Value::Integer(1)),
            ]),
        );
        let props = read_props(&doc, node);
        assert_eq!(
            props.get("updated_at"),
            None,
            "reserved `updated_at` stripped"
        );
        assert_eq!(
            props.get("created_at"),
            None,
            "reserved `created_at` stripped"
        );
        assert_eq!(props.get("id"), None, "reserved `id` stripped");
        assert_eq!(props.get("sort_key"), None, "reserved `sort_key` stripped");
        assert_eq!(props.get("tags"), None, "edge `tags` stripped");
        assert_eq!(props.get("requires"), None, "edge `requires` stripped");
        assert_eq!(
            props.get("advice_suppressed"),
            None,
            "edge `advice_suppressed` stripped"
        );
        assert_eq!(
            props.get("collapsed"),
            Some(&Value::Boolean(true)),
            "`collapsed` kept for read_block_from_tree to lift into the typed slot"
        );
        assert_eq!(
            props.get("sequence"),
            Some(&Value::Integer(1)),
            "genuine domain property survives"
        );
    }
}

#[cfg(test)]
mod diff_checkout_race_tests {
    //! RCA lock for the flaky keystone `SplitBlock … update_block_position:
    //! Block not found`. `LoroDoc::diff(a,b)` is NOT a pure read: it checks out
    //! the shared live doc to `a`, then `b`, then restores `old_frontiers`
    //! (loro-internal 1.12.0 `loro.rs`). A concurrent reader of the SAME
    //! `Arc<LoroDoc>` can therefore observe the doc at `a`, missing a node
    //! created after `a`. The OLD incremental projection called `doc.diff` on
    //! the global doc from a spawned worker while split/create ops read the
    //! same doc → the just-created node was transiently absent → `Block not
    //! found`.
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;

    use holon_api::Tags;

    use super::*;
    use crate::LoroDocument;

    async fn make_backend() -> (Arc<LoroDocument>, Arc<LoroBackend>) {
        let doc = Arc::new(LoroDocument::new("diff-race".to_string()).unwrap());
        let backend = Arc::new(LoroBackend::from_document(
            doc.clone(),
            std::sync::Arc::new(holon_api::SystemClock),
        ));
        (doc, backend)
    }

    /// The reserved removal marker must be refused at ANY depth, not only when
    /// the whole property value IS the marker.
    ///
    /// `decode_properties_map` reads every stored property back through
    /// `Value`'s untagged deserializer, so a marker nested inside an object
    /// value is minted as a `Value::Removed` living in stored state. That
    /// breaks the invariant every unfiltered DB-read caller relies on — the
    /// store never holds a removal sentinel — and panics `value_to_json` on the
    /// next Loro→SQL re-projection. Refuse it while the author is present.
    #[tokio::test]
    async fn a_nested_removal_marker_is_refused_by_the_loro_write_leg() {
        let (_doc, backend) = make_backend().await;
        backend
            .create_block_with_properties(
                EntityUri::no_parent(),
                BlockContent::text("host"),
                Some(EntityUri::block("marker-host")),
                &HashMap::new(),
                &holon_api::BlockEdges::default(),
            )
            .await
            .expect("seed block");

        let nested = Value::Object(HashMap::from([(
            holon_api::REMOVED_MARKER_KEY.to_string(),
            Value::Boolean(true),
        )]));
        let props = HashMap::from([(
            "cfg".to_string(),
            Value::Object(HashMap::from([("nested".to_string(), nested)])),
        )]);

        let err = backend
            .update_block_properties("block:marker-host", &props)
            .await
            .expect_err("a nested removal marker must be REFUSED, not stored");
        let msg = format!("{err:?}");
        assert!(
            msg.contains(holon_api::REMOVED_MARKER_KEY),
            "the refusal must name the reserved key: {msg}"
        );
        assert!(
            msg.contains("cfg.nested"),
            "the refusal must name the offending key PATH so the author can find it: {msg}"
        );
    }

    /// The kinds JSON cannot spell must survive the on-disk form, not merely
    /// the in-memory one: S2's whole claim is about what comes back after a
    /// RESTART, so this saves a snapshot, reopens it from the bytes, and reads
    /// through the production projection.
    ///
    /// Before S2 both came back `Value::String` — `Value` is untagged, so
    /// `DateTime`/`Json` serialize as bare JSON strings and the first matching
    /// variant on the way back is `String`.
    #[tokio::test]
    async fn date_time_and_json_keep_their_kind_across_a_restart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("restart.loro");

        let when = Value::DateTime("2026-08-22T10:00:00Z".to_string());
        let doc_json = Value::Json(r#"{"a":1}"#.to_string());
        // A plain string that LOOKS like a timestamp: the envelope must record
        // what the author MEANT, so this one must NOT come back a DateTime.
        let looks_like = Value::String("2026-08-22T10:00:00Z".to_string());
        let props = HashMap::from([
            ("when".to_string(), when.clone()),
            ("doc".to_string(), doc_json.clone()),
            ("plain".to_string(), looks_like.clone()),
        ]);

        let doc = Arc::new(LoroDocument::new("restart".to_string()).unwrap());
        let backend =
            LoroBackend::from_document(doc.clone(), std::sync::Arc::new(holon_api::SystemClock));
        backend
            .create_block_with_properties(
                EntityUri::no_parent(),
                BlockContent::text("host"),
                Some(EntityUri::block("restart-host")),
                &props,
                &holon_api::BlockEdges::default(),
            )
            .await
            .expect("seed block");
        doc.save_to_file(&path).expect("snapshot must save");

        let reopened = Arc::new(
            LoroDocument::load_from_file(&path, "restart".to_string()).expect("snapshot reloads"),
        );
        let block =
            LoroBackend::from_document(reopened, std::sync::Arc::new(holon_api::SystemClock))
                .get_block("block:restart-host")
                .await
                .expect("the reloaded block must read");

        assert_eq!(
            block.properties.get("when"),
            Some(&when),
            "a DateTime must not degrade to String across a restart"
        );
        assert_eq!(
            block.properties.get("doc"),
            Some(&doc_json),
            "a Json document must not degrade to String across a restart"
        );
        assert_eq!(
            block.properties.get("plain"),
            Some(&looks_like),
            "a plain string that looks like a timestamp must stay a String"
        );
    }

    /// An authored object wearing the envelope's marker key is REFUSED at the
    /// write, which is what lets the read decode envelopes strictly.
    #[tokio::test]
    async fn an_authored_kind_envelope_look_alike_is_refused() {
        let (_doc, backend) = make_backend().await;
        backend
            .create_block_with_properties(
                EntityUri::no_parent(),
                BlockContent::text("host"),
                Some(EntityUri::block("envelope-host")),
                &HashMap::new(),
                &holon_api::BlockEdges::default(),
            )
            .await
            .expect("seed block");

        let props = HashMap::from([(
            "cfg".to_string(),
            Value::Object(HashMap::from([(
                "nested".to_string(),
                Value::Object(HashMap::from([(
                    holon_api::kind_envelope::KIND_ENVELOPE_KEY.to_string(),
                    Value::String("date_time".to_string()),
                )])),
            )])),
        )]);

        let err = backend
            .update_block_properties("block:envelope-host", &props)
            .await
            .expect_err("an authored kind envelope must be REFUSED, not stored");
        let msg = format!("{err:?}");
        assert!(
            msg.contains("cfg.nested"),
            "the refusal must name the offending key PATH: {msg}"
        );
    }

    /// The top-level shape stays refused too — same guard, depth 0.
    #[tokio::test]
    async fn a_top_level_removal_marker_is_refused_by_the_loro_write_leg() {
        let (_doc, backend) = make_backend().await;
        backend
            .create_block_with_properties(
                EntityUri::no_parent(),
                BlockContent::text("host"),
                Some(EntityUri::block("marker-host-2")),
                &HashMap::new(),
                &holon_api::BlockEdges::default(),
            )
            .await
            .expect("seed block");

        let props = HashMap::from([(
            "cfg".to_string(),
            Value::Object(HashMap::from([(
                holon_api::REMOVED_MARKER_KEY.to_string(),
                Value::Boolean(true),
            )])),
        )]);

        backend
            .update_block_properties("block:marker-host-2", &props)
            .await
            .expect_err("a top-level removal marker must be REFUSED, not stored");
    }

    async fn seed_parent_and_child(backend: &LoroBackend) {
        let props = HashMap::new();
        let tags = Tags::default();
        backend
            .create_block_with_properties(
                EntityUri::no_parent(),
                BlockContent::text("parent"),
                Some(EntityUri::block("parent")),
                &props,
                &holon_api::BlockEdges {
                    tags: tags.clone(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }

    /// A parent deleted through another handle on the same doc (the shape a
    /// remote / CRDT-merge delete leaves) is never served as a live parent:
    /// loro's `get_meta` answers Ok for a tombstoned node, so a create under it
    /// must fail loud with ParentNotFound instead of attaching under the dead
    /// node.
    #[tokio::test]
    async fn remote_delete_tombstoned_parent_never_served_as_parent() {
        let doc = Arc::new(LoroDocument::new("remote-del".to_string()).unwrap());
        let backend_a =
            LoroBackend::from_document(doc.clone(), std::sync::Arc::new(holon_api::SystemClock));
        let backend_b =
            LoroBackend::from_document(doc.clone(), std::sync::Arc::new(holon_api::SystemClock));

        backend_a
            .create_block_with_properties(
                EntityUri::no_parent(),
                BlockContent::text("parent"),
                Some(EntityUri::block("parent")),
                &HashMap::new(),
                &holon_api::BlockEdges::default(),
            )
            .await
            .unwrap();
        assert!(backend_a.find_tree_id_by_stable_id_sync("parent").is_some());

        backend_b.delete_block("block:parent").await.unwrap();

        let result = backend_a
            .create_block_with_properties(
                EntityUri::block("parent"),
                BlockContent::text("child"),
                Some(EntityUri::block("child")),
                &HashMap::new(),
                &holon_api::BlockEdges::default(),
            )
            .await;
        assert!(
            result.is_err(),
            "create under a remotely-tombstoned parent must fail, not attach the \
             child under a dead node; got {result:?}"
        );
        assert!(backend_a.find_tree_id_by_stable_id_sync("parent").is_none());
    }

    /// PROJECTION-GAP PROBE (2026-07-13): a `set_block_tags` meta-map edit on
    /// an EXISTING node must be captured by the DiffEvent → PendingChange →
    /// `incremental_block_changes` path (the steady-state projector), carrying
    /// the new tags. If `owning_tree_node` can't map the meta-map container
    /// back to its TreeID, the edit is silently dropped and the tags never
    /// project — the composed-keystone `SetEdgeField{Tags}` divergence.
    #[tokio::test]
    async fn incremental_projection_captures_tags_meta_edit() {
        let (doc, backend) = make_backend().await;
        backend
            .create_block_with_properties(
                EntityUri::no_parent(),
                BlockContent::text("hello"),
                Some(EntityUri::block("b1")),
                &HashMap::new(),
                &holon_api::BlockEdges::default(),
            )
            .await
            .unwrap();

        let captured: Arc<std::sync::Mutex<Vec<PendingChange>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let cap2 = captured.clone();
        let raw = doc.doc();
        let _sub = raw.subscribe_root(Arc::new(move |event| {
            let mut facts = extract_pending_changes(&event);
            cap2.lock().unwrap().append(&mut facts);
        }));

        backend
            .set_block_tags("block:b1", &["task".to_string()])
            .await
            .unwrap();

        let pending = captured.lock().unwrap().clone();
        assert!(
            !pending.is_empty(),
            "tags meta edit must produce at least one PendingChange (got none)"
        );
        let mut tid_index = HashMap::new();
        let (changed, settled) = super::incremental_tests::guarded(&raw, || {
            incremental_block_changes(&raw, &pending, &mut tid_index)
        });
        assert!(settled, "incremental pass must settle");
        let b1 = changed
            .get("block:b1")
            .and_then(|o| o.as_ref())
            .expect("b1 must be re-read by the incremental projector after a tags edit");
        assert_eq!(
            b1.block.tags.to_vec(),
            vec!["task".to_string()],
            "incremental projection must carry the tags meta edit; got {:?}",
            b1.block.tags
        );
    }

    /// Regression (keystone `inv-blocks-match-ref/org` RED, 2026-07-12): an
    /// image block created through the Loro backend must read back as
    /// `ContentType::Image`, not collapse to `Text`. Before the
    /// `BlockContent::Image` variant, `write_content_to_meta` stored the block
    /// as `content_type = "text"` (the ingest path built `BlockContent::text`)
    /// and `read_content_from_meta` re-hydrated `image` meta into
    /// `BlockContent::Text` — either loss turned an org `[[file:…]]` child into
    /// a plain Text headline on the disk round-trip (image-ness permanently
    /// lost).
    #[tokio::test]
    async fn image_block_survives_loro_create_read_round_trip() {
        let (_doc, backend) = make_backend().await;
        backend
            .create_block_with_properties(
                EntityUri::no_parent(),
                BlockContent::text("parent"),
                Some(EntityUri::block("parent")),
                &HashMap::new(),
                &holon_api::BlockEdges::default(),
            )
            .await
            .unwrap();

        let created = backend
            .create_block(
                EntityUri::block("parent"),
                BlockContent::image("attachments/foo.png"),
                Some(EntityUri::block("img1")),
            )
            .await
            .unwrap();
        assert_eq!(
            created.content_type,
            ContentType::Image,
            "create echo must carry Image, got {:?}",
            created.content_type
        );
        assert_eq!(created.content, "attachments/foo.png");

        let read = backend.get_block(created.id.as_str()).await.unwrap();
        assert_eq!(
            read.content_type,
            ContentType::Image,
            "Loro read must preserve Image (was collapsing to Text), got {:?}",
            read.content_type
        );
        assert_eq!(read.content, "attachments/foo.png");
    }

    /// MECHANISM PROOF (diagnostic, `#[ignore]`d in CI because it asserts a
    /// race *occurs* and is therefore timing-dependent): hammering
    /// `doc.diff` across an interval whose `from` predates the child checks
    /// the shared live doc back to before the child on every iteration; a
    /// concurrent resolve then intermittently fails with `Block not found`.
    /// Run manually with `--ignored` to observe the keystone flake
    /// mechanism deterministically.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "diagnostic: asserts a timing race occurs; run with --ignored"]
    async fn diff_checkout_races_concurrent_resolve() {
        let (doc, backend) = make_backend().await;
        seed_parent_and_child(&backend).await;
        let f_before_child = doc.doc().oplog_frontiers();
        let props = HashMap::new();
        let tags = Tags::default();
        backend
            .create_block_with_properties(
                EntityUri::block("parent"),
                BlockContent::text("child"),
                Some(EntityUri::block("child")),
                &props,
                &holon_api::BlockEdges {
                    tags: tags.clone(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let f_after_child = doc.doc().oplog_frontiers();

        let raw = doc.doc();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let hammer = std::thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                let _ = raw.diff(&f_before_child, &f_after_child);
            }
        });

        let mut spurious = 0usize;
        for _ in 0..3000 {
            if backend
                .update_block_position("block:child", "block:parent", None)
                .await
                .is_err()
            {
                spurious += 1;
            }
            tokio::task::yield_now().await;
        }
        stop.store(true, Ordering::Relaxed);
        hammer.join().unwrap();

        assert!(
            spurious > 0,
            "expected doc.diff checkout to race the concurrent resolve at least once"
        );
    }

    /// FIX-APPROACH GATE (stable): the event-driven projection reads the
    /// CURRENT tree state (`snapshot_blocks_from_doc_settled` / per-node
    /// reads) instead of `doc.diff`. A current-state read takes no
    /// checkout, so hammering it concurrently with a resolve must NEVER
    /// produce a spurious `Block not found`. Green on this proves the fix
    /// approach eliminates the race; it would be RED if the projection
    /// still checked out. Stable (asserts absence of a race, which holds
    /// deterministically for a checkout-free reader).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn current_state_read_never_races_concurrent_resolve() {
        let (doc, backend) = make_backend().await;
        seed_parent_and_child(&backend).await;
        let props = HashMap::new();
        let tags = Tags::default();
        backend
            .create_block_with_properties(
                EntityUri::block("parent"),
                BlockContent::text("child"),
                Some(EntityUri::block("child")),
                &props,
                &holon_api::BlockEdges {
                    tags: tags.clone(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let raw = doc.doc();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let hammer = std::thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                // The projection's read shape under the fix: snapshot current
                // state. No checkout, so no interval that hides the child.
                let _ = snapshot_blocks_from_doc_settled(&raw);
            }
        });

        let mut spurious = 0usize;
        for _ in 0..3000 {
            if backend
                .update_block_position("block:child", "block:parent", None)
                .await
                .is_err()
            {
                spurious += 1;
            }
            tokio::task::yield_now().await;
        }
        stop.store(true, Ordering::Relaxed);
        hammer.join().unwrap();

        assert_eq!(
            spurious, 0,
            "current-state read must not race a concurrent resolve: {spurious}/3000 spurious \
             Block-not-found — the projection read is checking out the shared doc"
        );
    }
}

/// Unit tests for [`incremental_block_changes`] — the O(changed) fact-driven
/// diff the Loro→SQL projection's fast path drives. Each test builds a raw
/// `LoroDoc` tree (STABLE_ID meta + a fractional index, mirroring the prod
/// create path), enacts a structural batch, then asserts the `(changed,
/// settled)` result against the exact rows a projection pass would emit.
#[cfg(test)]
mod incremental_tests {
    use loro::ContainerTrait;
    use loro::LoroDoc;

    use super::*;

    fn schemed(sid: &str) -> String {
        EntityUri::block(sid).to_string()
    }

    /// A doc whose block tree assigns fractional indices (prod invariant, ADR
    /// 0005) so every live node projects a real sort key.
    fn new_fi_doc() -> Arc<LoroDoc> {
        let doc = Arc::new(LoroDoc::new());
        doc.get_tree(TREE_NAME).enable_fractional_index(0);
        doc
    }

    /// Run a write under the document's write guard, the way production's
    /// `with_write` does. The guarded writers under test refuse without it.
    pub(super) fn guarded<R>(doc: &Arc<LoroDoc>, f: impl FnOnce() -> anyhow::Result<R>) -> R {
        crate::doc_lock::DocLock::for_doc(doc)
            .write("test write", f)
            .expect("the test write must hold the doc guard")
    }

    /// Create a block node under `parent` (`None` = tree root) with STABLE_ID
    /// `sid` and text `content`, committing it. Mirrors the meta the prod
    /// create path writes (`create_block_with_properties`).
    fn create_node(
        doc: &Arc<LoroDoc>,
        parent: Option<loro::TreeID>,
        sid: &str,
        content: &str,
    ) -> loro::TreeID {
        let tree = doc.get_tree(TREE_NAME);
        let node = tree.create(parent).unwrap();
        let meta = tree.get_meta(node).unwrap();
        meta.insert(STABLE_ID, loro::LoroValue::from(sid)).unwrap();
        guarded(doc, || {
            write_content_to_meta(
                doc,
                &meta,
                &BlockContent::Text {
                    raw: content.to_string(),
                },
            )
        });
        doc.commit();
        node
    }

    /// `build_tid_index` seeds the delete-retraction index, so it may only
    /// carry ids that were actually projected. A node still inside its create
    /// window has none: it is withheld from the index (and disclosed), while
    /// its settled sibling is indexed as usual.
    #[test]
    fn build_tid_index_withholds_a_half_born_node_and_indexes_its_settled_sibling() {
        let doc = new_fi_doc();
        let settled = create_node(&doc, None, "settled-sib", "s");

        // The create window: node alive, STABLE_ID insert not yet done.
        let half_born = doc.get_tree(TREE_NAME).create(None).unwrap();
        doc.commit();

        let index = build_tid_index(&doc);

        assert_eq!(
            index.get(&settled).map(String::as_str),
            Some(schemed("settled-sib").as_str()),
            "a settled node must be indexed by its own URI"
        );
        assert!(
            !index.contains_key(&half_born),
            "a node whose STABLE_ID has not landed was never projected, so the index must not \
             claim an id for it: {index:?}"
        );
    }

    /// A delete cascades: deleting a subtree root takes its descendants with it
    /// while the batch names only the root (the share prune does exactly this).
    /// Every descendant the projection indexed must be retracted too, or the
    /// diff base keeps rows the authority no longer holds.
    #[test]
    fn a_cascading_subtree_delete_retracts_every_indexed_descendant() {
        let doc = new_fi_doc();
        let p = create_node(&doc, None, "P", "page");
        let a = create_node(&doc, Some(p), "A", "child");
        let g = create_node(&doc, Some(a), "G", "grandchild");
        let mut tid_index = build_tid_index(&doc);

        doc.get_tree(TREE_NAME).delete(p).unwrap();
        doc.commit();
        let pending = vec![PendingChange::Delete {
            old_parent: loro::TreeParentId::Root,
            target: p,
        }];

        let (changed, _) = guarded(&doc, || {
            incremental_block_changes(&doc, &pending, &mut tid_index)
        });

        for sid in ["P", "A", "G"] {
            assert!(
                matches!(changed.get(&schemed(sid)), Some(None)),
                "{sid} went with its deleted ancestor and must be retracted; changed = \
                 {changed:?}"
            );
        }
        assert!(
            !tid_index.contains_key(&a) && !tid_index.contains_key(&g),
            "retracted descendants leave the index: {tid_index:?}"
        );
    }

    /// Case 1 — subtree delete during a dirtied scope. A batch that creates C
    /// under P and deletes A (a sibling) must: re-read C as live, tombstone A
    /// (via the pre-seeded `tid_index`, since Loro may drop a deleted node's
    /// meta), and re-read the untouched sibling B because a structural change
    /// in P's scope can shift every member's sibling tie-break key.
    #[test]
    fn subtree_delete_during_dirty_scope_reads_survivor_and_tombstones_gone() {
        let doc = new_fi_doc();
        let p = create_node(&doc, None, "P", "parent");
        let a = create_node(&doc, Some(p), "A", "child-a");
        let _b = create_node(&doc, Some(p), "B", "child-b");

        // The dirty interval: create C under P and delete A.
        let c = create_node(&doc, Some(p), "C", "child-c");
        doc.get_tree(TREE_NAME).delete(a).unwrap();
        doc.commit();

        // The projector indexed A on a prior reseed, so its delete resolves
        // even after Loro drops the deleted node's meta.
        let mut tid_index: HashMap<loro::TreeID, String> = HashMap::new();
        tid_index.insert(a, schemed("A"));

        let pending = vec![
            PendingChange::Create {
                parent: loro::TreeParentId::Node(p),
                target: c,
            },
            PendingChange::Delete {
                old_parent: loro::TreeParentId::Node(p),
                target: a,
            },
        ];

        let (changed, settled) = guarded(&doc, || {
            incremental_block_changes(&doc, &pending, &mut tid_index)
        });

        assert!(settled, "all survivors are meta-complete → settled");
        assert!(
            matches!(changed.get(&schemed("C")), Some(Some(_))),
            "newly created C is re-read as a live block; changed = {changed:?}"
        );
        assert!(
            matches!(changed.get(&schemed("A")), Some(None)),
            "deleted A is emitted as a tombstone (None); changed = {changed:?}"
        );
        assert!(
            matches!(changed.get(&schemed("B")), Some(Some(_))),
            "untouched sibling B is re-read (dirty-scope sibling-order recompute); changed = \
             {changed:?}"
        );
        assert!(
            !tid_index.contains_key(&a),
            "A's stale index entry is removed on delete"
        );
    }

    /// Case 3 — a content-container edit re-reads only the owning node, with no
    /// sibling churn. A `Container` fact dirties no tree scope, so a sibling of
    /// the edited node must NOT be re-read.
    #[test]
    fn container_only_edit_rereads_owner_no_sibling_churn() {
        let doc = new_fi_doc();
        let a = create_node(&doc, None, "A", "hello");
        let _b = create_node(&doc, None, "B", "sibling");

        let cid = {
            let tree = doc.get_tree(TREE_NAME);
            let meta = tree.get_meta(a).unwrap();
            let text = meta.ensure_mergeable_text(CONTENT_RAW).unwrap();
            text.insert(0, "x").unwrap();
            text.id()
        };
        doc.commit();

        let mut tid_index: HashMap<loro::TreeID, String> = HashMap::new();
        let pending = vec![PendingChange::Container(cid)];

        let (changed, settled) = guarded(&doc, || {
            incremental_block_changes(&doc, &pending, &mut tid_index)
        });

        assert!(settled, "the owning node is meta-complete → settled");
        assert!(
            matches!(changed.get(&schemed("A")), Some(Some(_))),
            "the container edit re-reads its owning node A; changed = {changed:?}"
        );
        assert!(
            !changed.contains_key(&schemed("B")),
            "a container edit dirties no scope → sibling B is NOT re-read; changed = {changed:?}"
        );
        assert_eq!(changed.len(), 1, "only the owning node is touched");
    }

    /// Case 5 — a live node that `read_one_node_snapshot` withholds (here:
    /// meta-incomplete, STABLE_ID not yet landed) under a dirtied scope marks
    /// the pass `settled == false`, so the projector reseeds/withholds deletes
    /// rather than under-reporting the live set.
    ///
    /// NOTE (deviation from the spec's "NO fractional index" framing): loro
    /// assigns a node position on `create` regardless of
    /// `enable_fractional_index` (`TreeStateNode::position` is `Some` from the
    /// create op), so an fi-absent LIVE node is a concurrent mid-commit
    /// transient, not deterministically constructible in a single-threaded raw
    /// doc. The meta-incomplete branch is the sibling `read_one_node_snapshot`
    /// withhold path and drives the identical `settled == false` caller
    /// contract, so it is the deterministic proof of the same behaviour.
    #[test]
    fn withheld_live_node_under_dirty_scope_is_unsettled() {
        let doc = new_fi_doc();
        let p = create_node(&doc, None, "P", "parent");

        // A live child of P with a position but NO STABLE_ID — the transient
        // "meta not yet landed" shape `read_one_node_snapshot` must withhold.
        let no_sid = {
            let tree = doc.get_tree(TREE_NAME);
            let node = tree.create(Some(p)).unwrap();
            doc.commit();
            node
        };
        assert!(
            doc.get_tree(TREE_NAME).fractional_index(no_sid).is_some(),
            "precondition: the withheld node still HAS a fractional index — the withhold is \
             driven by the missing STABLE_ID, not a missing fi"
        );

        // Dirty P's scope so the meta-incomplete child is pulled into `reread`.
        let c = create_node(&doc, Some(p), "C", "child-c");

        let mut tid_index: HashMap<loro::TreeID, String> = HashMap::new();
        let pending = vec![PendingChange::Create {
            parent: loro::TreeParentId::Node(p),
            target: c,
        }];

        let (_changed, settled) = guarded(&doc, || {
            incremental_block_changes(&doc, &pending, &mut tid_index)
        });

        assert!(
            !settled,
            "a live node the per-node reader withholds marks the pass unsettled"
        );
    }

    /// Regression — peer-merge re-slot loses the re-slotted block. A peer
    /// import whose concurrent sibling create merges IN FRONT of an
    /// already-present node arrives as ONE DiffEvent carrying `Delete(X)`
    /// followed by `Create(X)` for the SAME TreeID (observed fact stream of
    /// `peer_merge_sibling_order_sql_matches_loro`:
    /// `[Delete{X}, Create{Z}, Create{X}, Container…]`). Routing facts into
    /// unordered sets with delete-wins semantics projected live X as a DELETE
    /// (SQL row loss) — or, when X had never been projected (bulk import),
    /// silently dropped its create while its children's creates flowed into
    /// the batch (deferred-FK reject). Facts are ordered; the LAST structural
    /// fact per target must win.
    #[test]
    fn delete_then_recreate_same_target_in_one_batch_is_a_live_reread() {
        let doc = new_fi_doc();
        let p = create_node(&doc, None, "P", "parent");
        let x = create_node(&doc, Some(p), "X", "reslotted");
        let z = create_node(&doc, Some(p), "Z", "merged-in-front");

        let mut tid_index: HashMap<loro::TreeID, String> = HashMap::new();
        tid_index.insert(x, schemed("X"));

        let scope = loro::TreeParentId::Node(p);
        let pending = vec![
            PendingChange::Delete {
                old_parent: scope,
                target: x,
            },
            PendingChange::Create {
                parent: scope,
                target: z,
            },
            PendingChange::Create {
                parent: scope,
                target: x,
            },
        ];

        let (changed, settled) = guarded(&doc, || {
            incremental_block_changes(&doc, &pending, &mut tid_index)
        });

        assert!(settled, "all nodes are meta-complete → settled");
        assert!(
            matches!(changed.get(&schemed("X")), Some(Some(_))),
            "re-slotted X (delete + create of the same target) is a LIVE reread, never a delete; \
             changed = {changed:?}"
        );
        assert!(
            matches!(changed.get(&schemed("Z")), Some(Some(_))),
            "the merged-in-front create Z is read as live; changed = {changed:?}"
        );
        assert!(
            tid_index.contains_key(&x),
            "X stays indexed — it was never actually deleted"
        );
    }

    /// Regression (fail-safe half): a lone `Delete(X)` fact whose target is
    /// alive in the CURRENT tree (the matching re-create landed in a commit
    /// whose facts sit in a later drain) must be rerouted to a live reread —
    /// the tree at drain time is the authority, not the stale fact.
    #[test]
    fn stale_delete_fact_for_alive_node_rereads_instead_of_tombstoning() {
        let doc = new_fi_doc();
        let p = create_node(&doc, None, "P", "parent");
        let x = create_node(&doc, Some(p), "X", "alive");

        let mut tid_index: HashMap<loro::TreeID, String> = HashMap::new();
        tid_index.insert(x, schemed("X"));

        let pending = vec![PendingChange::Delete {
            old_parent: loro::TreeParentId::Node(p),
            target: x,
        }];

        let (changed, settled) = guarded(&doc, || {
            incremental_block_changes(&doc, &pending, &mut tid_index)
        });

        assert!(settled);
        assert!(
            matches!(changed.get(&schemed("X")), Some(Some(_))),
            "an alive node is never tombstoned off a stale delete fact; changed = {changed:?}"
        );
        assert!(tid_index.contains_key(&x));
    }
}

/// Semantic pin for lazy child-container creation under a tree-node `meta` key.
///
/// [`update_text_field`] and [`properties_map_container`] are the two places
/// prod creates a child container at a map key that a *concurrent* peer may
/// create at the same time. These tests drive those prod helpers, never the
/// loro API directly, so they hold the merge outcome fixed across any change to
/// which loro API the helpers call.
///
/// The pinned outcome is that BOTH peers' first writes survive: the helpers go
/// through [`crate::mergeable_child`], which gives concurrent creators one
/// deterministic child container instead of two competing ones.
///
/// State written before this migration holds legacy op-id children, which
/// mergeable creation refuses; [`crate::mergeable_child`] surfaces that refusal
/// as the delete-and-restart instruction rather than converting in place.
#[cfg(test)]
mod concurrent_child_creation_semantics {
    use loro::LoroDoc;

    use super::*;

    /// Two peers that both see a tree node whose child container at the key
    /// under test does not exist yet — the fork point of a first-creation race.
    fn forked_pair_on_shared_node() -> (Arc<LoroDoc>, Arc<LoroDoc>, loro::TreeID) {
        let a = Arc::new(LoroDoc::new());
        a.set_peer_id(1).unwrap();
        let node = a.get_tree(TREE_NAME).create(None).unwrap();
        a.commit();

        let b = Arc::new(LoroDoc::new());
        b.set_peer_id(2).unwrap();
        b.import(&a.export(loro::ExportMode::Snapshot).unwrap())
            .unwrap();

        (a, b, node)
    }

    fn sync(a: &LoroDoc, b: &LoroDoc) {
        b.import(&a.export(loro::ExportMode::updates(&b.oplog_vv())).unwrap())
            .unwrap();
        a.import(&b.export(loro::ExportMode::updates(&a.oplog_vv())).unwrap())
            .unwrap();
    }

    fn meta_of(doc: &LoroDoc, node: loro::TreeID) -> loro::LoroMap {
        doc.get_tree(TREE_NAME).get_meta(node).unwrap()
    }

    /// Both peers create the `CONTENT_RAW` text child for the first time while
    /// partitioned, each writing its own text. Both writes land in the *same*
    /// mergeable child container, so neither peer's text is lost — loro's RGA
    /// orders the two concurrent inserts at position 0 by peer id.
    #[test]
    fn concurrent_first_text_creation_merges_both_peers_text() {
        let (a, b, node) = forked_pair_on_shared_node();

        super::incremental_tests::guarded(&a, || {
            update_text_field(&a, &meta_of(&a, node), CONTENT_RAW, "alpha")
        });
        a.commit();
        super::incremental_tests::guarded(&b, || {
            update_text_field(&b, &meta_of(&b, node), CONTENT_RAW, "beta")
        });
        b.commit();

        sync(&a, &b);

        let seen_by_a = read_text_content(&meta_of(&a, node));
        let seen_by_b = read_text_content(&meta_of(&b, node));

        assert_eq!(
            seen_by_a, seen_by_b,
            "peers must converge on one text after syncing both ways"
        );
        assert_eq!(
            seen_by_a, "alphabeta",
            "both peers write into one mergeable text child; neither insert is dropped"
        );
    }

    /// Both peers create the `PROPERTIES_MAP` child for the first time while
    /// partitioned, each writing a *different* property key. Both writes land
    /// in the same mergeable child map, so the two non-colliding keys union.
    #[test]
    fn concurrent_first_properties_map_creation_merges_both_peers_keys() {
        let (a, b, node) = forked_pair_on_shared_node();

        properties_map_container(&meta_of(&a, node))
            .unwrap()
            .insert(
                "from_a",
                encode_property_value("from_a", &Value::from(1)).unwrap(),
            )
            .unwrap();
        a.commit();
        properties_map_container(&meta_of(&b, node))
            .unwrap()
            .insert(
                "from_b",
                encode_property_value("from_b", &Value::from(2)).unwrap(),
            )
            .unwrap();
        b.commit();

        sync(&a, &b);

        let seen_by_a =
            decode_properties_map(&properties_map_container(&meta_of(&a, node)).unwrap());
        let seen_by_b =
            decode_properties_map(&properties_map_container(&meta_of(&b, node)).unwrap());

        assert_eq!(
            seen_by_a, seen_by_b,
            "peers must converge on one property map after syncing both ways"
        );
        assert_eq!(
            seen_by_a
                .keys()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>(),
            ["from_a".to_string(), "from_b".to_string()]
                .into_iter()
                .collect(),
            "both peers write into one mergeable child map; the keys union"
        );
    }

    /// A doc written before the migration holds a legacy op-id child at the
    /// key. The prod write path refuses it rather than clobbering it or
    /// silently falling back to the losing LWW shape — fresh start is the
    /// only migration.
    #[test]
    fn a_prod_write_onto_pre_migration_state_fails_loud() {
        let (a, _b, node) = forked_pair_on_shared_node();
        let meta = meta_of(&a, node);
        #[allow(deprecated)]
        let legacy: loro::LoroText = meta
            .get_or_create_container(CONTENT_RAW, loro::LoroText::new())
            .unwrap();
        legacy.insert(0, "written before the migration").unwrap();
        a.commit();

        let err = update_text_field(&a, &meta, CONTENT_RAW, "new")
            .expect_err("prod must not write through a legacy op-id child");

        assert!(
            err.to_string().contains("predates the mergeable migration"),
            "the refusal must name the migration; got: {err}"
        );
    }
}

#[cfg(test)]
mod legacy_link_mark_payloads {
    use holon_api::EntityRef;
    use holon_api::InlineMark;

    use super::*;

    fn link_map(kind: &str, key: &str, target: &str) -> loro::LoroValue {
        let mut map = std::collections::HashMap::new();
        map.insert("label".to_string(), loro::LoroValue::from(target));
        map.insert("type".to_string(), loro::LoroValue::from(kind));
        map.insert(key.to_string(), loro::LoroValue::from(target));
        loro::LoroValue::from(map)
    }

    /// Loro marks written before the scheme merge carry `internal`/`id` or
    /// `unknown_scheme`/`uri`. The latter also holds targets that are NOT
    /// valid absolute URIs (a wiki path with a colon in a later segment), so a
    /// reader that pushes the payload through `EntityUri::from_raw` silently
    /// rewrites `Areas/cc-session:abc` to `block:Areas/cc-session:abc` — a
    /// silent edit of authored link text, worse than refusing to load.
    #[test]
    fn every_legacy_spelling_reads_back_verbatim() {
        let cases = [
            ("unknown_scheme", "uri", "Areas/cc-session:abc"),
            ("unknown_scheme", "uri", "Meeting/Notes:2026"),
            ("unknown_scheme", "uri", "t-widget:abc123"),
            ("internal", "id", "block:abc-123"),
            ("scheme", "raw", "tag:work"),
        ];
        for (kind, key, target) in cases {
            let value = link_map(kind, key, target);
            let mark = mark_from_loro_value("link", &value)
                .unwrap_or_else(|| panic!("legacy {kind} mark must read: {target}"));
            let InlineMark::Link {
                target: EntityRef::Scheme { raw },
                ..
            } = &mark
            else {
                panic!("expected a Scheme link for {kind}/{target}, got {mark:?}");
            };
            assert_eq!(raw, target, "{kind} payload altered the target text");
        }
    }

    /// The write half round-trips: what we emit today reads back
    /// byte-identical.
    #[test]
    fn scheme_marks_round_trip_through_loro() {
        for target in ["Areas/cc-session:abc", "t-widget:abc123", "block:abc-123"] {
            let mark = InlineMark::Link {
                target: EntityRef::Scheme {
                    raw: target.to_string(),
                },
                label: target.to_string(),
            };
            let value = mark_to_loro_value(&mark);
            let back = mark_from_loro_value("link", &value).expect("round trips");
            assert_eq!(back, mark, "loro round trip altered {target}");
        }
    }
}

#[cfg(test)]
mod half_born_node_tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;
    use crate::LoroDocument;

    async fn create(backend: &LoroBackend, parent: EntityUri, id: &str) {
        backend
            .create_block_with_properties(
                parent,
                BlockContent::text(id),
                Some(EntityUri::block(id)),
                &HashMap::new(),
                &holon_api::BlockEdges::default(),
            )
            .await
            .unwrap();
    }

    /// The create window: `tree.create()` and the `STABLE_ID` insert are two
    /// doc-state steps, and `LoroDocument::with_write` does not exclude
    /// `with_read`, so a reader on another task observes a live child that has
    /// no `STABLE_ID` yet. `list_children` must withhold it, not panic —
    /// panicking kills the tokio worker that owns the org-writeback fold and
    /// the file stays stale for the life of the process.
    ///
    /// Withholding (not `Err`) is the required shape: `file_sync_controller`
    /// polls `ordering.children` until the expected ids appear and `?`-bails on
    /// `Err`, so absence is recoverable and an error is not.
    #[tokio::test]
    async fn list_children_withholds_a_child_whose_stable_id_has_not_landed() {
        let doc = Arc::new(LoroDocument::new("half-born".to_string()).unwrap());
        let backend =
            LoroBackend::from_document(doc.clone(), std::sync::Arc::new(holon_api::SystemClock));
        create(&backend, EntityUri::no_parent(), "parent").await;
        create(&backend, EntityUri::block("parent"), "settled").await;

        let parent_tid = backend.resolve_to_tree_id("block:parent").await.unwrap();
        doc.with_write(WriteOrigin::BlockOps, |d| {
            d.get_tree(TREE_NAME).create(Some(parent_tid))?;
            Ok(())
        })
        .unwrap();

        let kids = backend.list_children("block:parent").await.unwrap();
        assert_eq!(
            kids,
            vec!["block:settled".to_string()],
            "a half-born child must be withheld, and its settled sibling must still be answered"
        );
    }

    /// The same create window seen by `move_block`'s ADR-0005 precondition
    /// read: it scans every live node into a `LoroTreeView`, so a half-born
    /// node ANYWHERE in the tree — not just under the block being moved —
    /// used to panic the task running the user's indent / outdent / drag.
    #[tokio::test]
    async fn move_block_survives_a_half_born_node_elsewhere_in_the_tree() {
        let doc = Arc::new(LoroDocument::new("half-born-move".to_string()).unwrap());
        let backend =
            LoroBackend::from_document(doc.clone(), std::sync::Arc::new(holon_api::SystemClock));
        create(&backend, EntityUri::no_parent(), "parent").await;
        create(&backend, EntityUri::block("parent"), "mover").await;
        create(&backend, EntityUri::no_parent(), "target").await;

        let parent_tid = backend.resolve_to_tree_id("block:parent").await.unwrap();
        doc.with_write(WriteOrigin::BlockOps, |d| {
            d.get_tree(TREE_NAME).create(Some(parent_tid))?;
            Ok(())
        })
        .unwrap();

        backend
            .move_block(&EntityUri::block("mover"), EntityUri::block("target"), None)
            .await
            .expect("a half-born sibling must not fail the move");

        assert_eq!(
            backend.list_children("block:target").await.unwrap(),
            vec!["block:mover".to_string()],
            "the move must have taken effect"
        );
    }

    /// A half-born node's subtree is withheld with it: its children are
    /// unreachable from the view (their parent has no URI to key on), so
    /// admitting them would present them as roots. Same reachability semantics
    /// as `list_children`, where an unreachable node's subtree is already
    /// withheld.
    #[tokio::test]
    async fn tree_view_withholds_the_subtree_under_a_half_born_node() {
        let doc = Arc::new(LoroDocument::new("half-born-subtree".to_string()).unwrap());
        let backend =
            LoroBackend::from_document(doc.clone(), std::sync::Arc::new(holon_api::SystemClock));
        create(&backend, EntityUri::no_parent(), "parent").await;
        create(&backend, EntityUri::block("parent"), "settled").await;

        let parent_tid = backend.resolve_to_tree_id("block:parent").await.unwrap();
        doc.with_write(WriteOrigin::BlockOps, |d| {
            let tree = d.get_tree(TREE_NAME);
            let half_born = tree.create(Some(parent_tid))?;
            // A settled grandchild UNDER the half-born node: its own STABLE_ID
            // landed, but it is only reachable through a node that has none.
            let grandchild = tree.create(Some(half_born))?;
            tree.get_meta(grandchild)?
                .insert(STABLE_ID, loro::LoroValue::from("orphaned"))?;
            d.commit();
            Ok(())
        })
        .unwrap();

        let view = doc
            .with_read(|d| LoroTreeView::build(&d.get_tree(TREE_NAME)))
            .unwrap();

        assert!(
            view.block_exists(&EntityUri::block("settled")),
            "a settled node outside the half-born subtree stays visible"
        );
        assert!(
            !view.block_exists(&EntityUri::block("orphaned")),
            "a node under a half-born parent must be withheld with it, not surfaced as a root"
        );
        assert_eq!(
            view.parent_of(&EntityUri::block("orphaned")),
            None,
            "and it must not be given a parent link either"
        );
    }

    /// Count live nodes and, of those, how many carry no `stable_id`.
    fn live_and_half_born(tree: &loro::LoroTree) -> (usize, usize) {
        let live: Vec<_> = tree
            .get_nodes(false)
            .into_iter()
            .filter(|n| {
                !matches!(
                    n.parent,
                    loro::TreeParentId::Deleted | loro::TreeParentId::Unexist
                )
            })
            .collect();
        let half_born = live
            .iter()
            .filter(|n| match tree.get_meta(n.id) {
                Ok(m) => read_stable_id(&m).is_none(),
                Err(_) => false,
            })
            .count();
        (live.len(), half_born)
    }

    /// The projection saves the snapshot on its own task
    /// (`LoroDocumentStore::save_all` before every sink write), so a save can
    /// land in another task's create window. This drives exactly that: the save
    /// thread wakes in the middle of a deliberately widened create.
    ///
    /// It used to persist the node WITHOUT its id — a block invisible to every
    /// reader for the life of the store, because nothing ever supplies the
    /// missing id on reload. `save_to_file` now exports under the doc's read
    /// guard, so the save serializes behind the create's commit and the
    /// snapshot carries both nodes, both with ids. Task #17's tripwire is
    /// retired with it.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_snapshot_saved_mid_create_waits_for_the_commit_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.loro");
        let doc = Arc::new(LoroDocument::new("half-born-export".to_string()).unwrap());
        let backend =
            LoroBackend::from_document(doc.clone(), std::sync::Arc::new(holon_api::SystemClock));
        create(&backend, EntityUri::no_parent(), "parent").await;

        set_birth_widening_ms(WIDENED_BIRTH_MS);
        let saver = {
            let doc = doc.clone();
            let path = path.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(WIDENED_BIRTH_MS / 2));
                let started = std::time::Instant::now();
                doc.save_to_file(&path).unwrap();
                started.elapsed()
            })
        };
        create(&backend, EntityUri::block("parent"), "late").await;
        let waited = saver.join().unwrap();
        set_birth_widening_ms(0);

        assert!(
            waited >= Duration::from_millis(WIDENED_BIRTH_MS / 4),
            "the save returned in {waited:?} — it did not block on the create's write guard, \
             so it was free to export the batch interior"
        );

        let reloaded = LoroDocument::load_from_file(&path, "reloaded".to_string()).unwrap();
        let (live, half_born) = reloaded
            .with_read(|d| Ok(live_and_half_born(&d.get_tree(TREE_NAME))))
            .unwrap();
        assert_eq!(
            (live, half_born),
            (2, 0),
            "the snapshot must be a commit-boundary state: both nodes present, neither id-less"
        );

        let view = reloaded
            .with_read(|d| LoroTreeView::build(&d.get_tree(TREE_NAME)))
            .unwrap();
        assert!(view.block_exists(&EntityUri::block("parent")));
        assert!(
            view.block_exists(&EntityUri::block("late")),
            "the block the save caught mid-creation must be visible after reload"
        );
    }

    /// Wide enough that a reader's single mid-window sample lands nowhere near
    /// an actual loro op, so the unguarded arm measures visibility rather than
    /// racing the fork's internal `try_lock`.
    const WIDENED_BIRTH_MS: u64 = 200;

    /// The two directions of the doc-boundary lock, in one arrangement.
    ///
    /// A create is widened so its half-born interior is open for
    /// [`WIDENED_BIRTH_MS`]; two readers sample the tree from other threads at
    /// the midpoint. The UNGUARDED reader — the shape every raw `doc()` escape
    /// still has — observes the interior: a live node with no `stable_id`. The
    /// GUARDED reader (`with_read`) cannot: it blocks on the write guard and
    /// wakes at the commit boundary.
    ///
    /// Both arms are teeth. Removing the widening reds the unguarded arm;
    /// removing the read guard from `with_read` reds the guarded one.
    #[tokio::test]
    #[serial_test::serial]
    async fn the_birth_window_is_open_to_a_raw_reader_and_closed_to_a_guarded_one() {
        let doc = Arc::new(LoroDocument::new("half-born-hammer".to_string()).unwrap());
        let backend =
            LoroBackend::from_document(doc.clone(), std::sync::Arc::new(holon_api::SystemClock));
        create(&backend, EntityUri::no_parent(), "parent").await;

        let midpoint = Duration::from_millis(WIDENED_BIRTH_MS / 2);
        set_birth_widening_ms(WIDENED_BIRTH_MS);

        let raw_reader = {
            // ALLOW(loro_doc_escape): the unguarded reader IS this arm's
            // subject — it must stay outside the lock to stay meaningful.
            let raw = doc.doc();
            std::thread::spawn(move || {
                std::thread::sleep(midpoint);
                live_and_half_born(&raw.get_tree(TREE_NAME))
            })
        };
        let guarded_reader = {
            let doc = doc.clone();
            std::thread::spawn(move || {
                std::thread::sleep(midpoint);
                let started = std::time::Instant::now();
                let seen = doc
                    .with_read(|d| Ok(live_and_half_born(&d.get_tree(TREE_NAME))))
                    .unwrap();
                (seen, started.elapsed())
            })
        };

        create(&backend, EntityUri::block("parent"), "child").await;

        let (_, raw_half_born) = raw_reader.join().unwrap();
        let ((guarded_live, guarded_half_born), guarded_waited) = guarded_reader.join().unwrap();
        set_birth_widening_ms(0);

        assert_eq!(
            raw_half_born, 1,
            "the birth window must still be open to an unguarded reader — otherwise the \
             guarded assertion below proves nothing"
        );
        assert_eq!(
            guarded_half_born, 0,
            "a reader inside the doc's read guard observed a create's interior"
        );
        assert_eq!(
            guarded_live, 2,
            "and it must wake to the finished state, not to a pre-create one"
        );
        assert!(
            guarded_waited >= Duration::from_millis(WIDENED_BIRTH_MS / 4),
            "the guarded read returned in {guarded_waited:?} without blocking on the write guard"
        );
    }
}

#[cfg(test)]
mod mount_role_tests {
    use super::*;
    use crate::shared_tree::KindRecord;
    use crate::shared_tree::MountInfo;

    #[test]
    fn a_delete_refused_for_a_missing_role_names_the_unshare_that_keeps_the_page() {
        let info = MountInfo {
            shared_tree_id: "tree-a".to_string().try_into().unwrap(),
            shared_root: loro::TreeID::new(1, 0),
            kind: KindRecord::Unrecorded,
            role: None,
        };
        let refused = LoroBackend::mount_role(&info, &EntityUri::block("shared-page"))
            .expect_err("no role is recorded")
            .to_string();
        assert!(
            refused.contains("block:shared-page")
                && refused.contains("Unshare it first, which keeps it on this device"),
            "{refused}"
        );
        // A toast cuts the end of a long refusal.
        assert!(
            refused.find("Unshare") < refused.find("no record"),
            "{refused}"
        );
    }
}

#[cfg(test)]
mod stable_id_lookup_tests {
    use std::sync::Arc;

    use super::*;
    use crate::LoroDocument;

    async fn create(backend: &LoroBackend, id: &str) -> loro::TreeID {
        backend
            .create_block_with_properties(
                EntityUri::no_parent(),
                BlockContent::text(id),
                Some(EntityUri::block(id)),
                &HashMap::new(),
                &holon_api::BlockEdges::default(),
            )
            .await
            .unwrap();
        backend
            .resolve_to_tree_id(&EntityUri::block(id).to_string())
            .await
            .expect("a block just created resolves")
    }

    #[tokio::test]
    async fn a_renamed_stable_id_no_longer_resolves_to_its_node() {
        let doc = Arc::new(LoroDocument::new("rename".to_string()).unwrap());
        let backend = LoroBackend::from_document(doc, std::sync::Arc::new(holon_api::SystemClock));
        let node = create(&backend, "before").await;

        backend
            .set_external_id(&tree_id_to_uri(node).to_string(), "block:after")
            .await
            .unwrap();

        assert_eq!(
            backend.resolve_to_tree_id("block:before").await,
            None,
            "the node now carries `after`; `before` must not resolve to it"
        );
        assert_eq!(backend.resolve_to_tree_id("block:after").await, Some(node));
    }

    #[tokio::test]
    async fn a_node_deleted_behind_the_backend_resolves_to_its_recreation() {
        let doc = Arc::new(LoroDocument::new("shared".to_string()).unwrap());
        let writer =
            LoroBackend::from_document(doc.clone(), std::sync::Arc::new(holon_api::SystemClock));
        let reader =
            LoroBackend::from_document(doc.clone(), std::sync::Arc::new(holon_api::SystemClock));
        let first = create(&writer, "reborn").await;
        assert_eq!(reader.resolve_to_tree_id("block:reborn").await, Some(first));

        // A raw delete: the shape a peer's merged delete takes.
        doc.with_write(WriteOrigin::BlockOps, |d| {
            d.get_tree(TREE_NAME).delete(first)?;
            Ok(())
        })
        .unwrap();
        assert_eq!(reader.resolve_to_tree_id("block:reborn").await, None);

        let second = create(&writer, "reborn").await;
        assert_ne!(first, second);
        assert_eq!(
            reader.resolve_to_tree_id("block:reborn").await,
            Some(second)
        );
    }

    #[tokio::test]
    async fn a_stable_id_rewritten_behind_the_backend_resolves_to_its_new_id() {
        let doc = Arc::new(LoroDocument::new("rewrite".to_string()).unwrap());
        let backend =
            LoroBackend::from_document(doc.clone(), std::sync::Arc::new(holon_api::SystemClock));
        let node = create(&backend, "cached").await;

        doc.with_write(WriteOrigin::BlockOps, |d| {
            let meta = d.get_tree(TREE_NAME).get_meta(node)?;
            meta.insert(STABLE_ID, loro::LoroValue::from("someone-else"))?;
            Ok(())
        })
        .unwrap();

        assert_eq!(backend.resolve_to_tree_id("block:cached").await, None);
        assert_eq!(
            backend.resolve_to_tree_id("block:someone-else").await,
            Some(node)
        );
    }
}
