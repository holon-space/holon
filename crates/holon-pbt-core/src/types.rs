//! Shared PBT type aliases hoisted to `holon-pbt-core` (Phase 1a Step 0) so
//! companion `*-testing` crates and SUT adapters can name them without
//! depending on `holon-integration-tests`.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use holon_api::Value;
use holon_api::entity_uri::EntityUri;

/// The oracle-synthetic → SUT-real id map: every id the oracle labels itself
/// (`block::split-N`, `block:ref-doc-N`, …) paired with the id the SUT actually
/// minted for it. ONE type for the whole harness — the composed runner's
/// `IdResolver` and a SUT adapter's `doc_uri_map` are the same map, so an
/// adapter cannot be wired with a private empty copy and silently drive
/// oracle-only labels into production.
pub type DocUriMap = Arc<Mutex<BTreeMap<EntityUri, EntityUri>>>;

/// THE resolution step for every SUT-facing id in the harness. Unmapped ids
/// pass through (born-equal ids the oracle and SUT agree on need no pairing),
/// EXCEPT `block::split-N`: that label is minted by the oracle alone and never
/// names a real block, so dispatching it hands production a ghost id and
/// surfaces far downstream as a mangled-looking id (`target_parent
/// 'block::split-2' does not exist`, `peer_update_block: block :split-2 not
/// found`). Fail loud here, where the missing pairing is still diagnosable.
pub fn resolve_sut_id(map: &DocUriMap, id: &EntityUri) -> EntityUri {
    let map = map.lock().expect("resolver lock");
    if let Some(real) = map.get(id) {
        return real.clone();
    }
    assert!(
        !crate::observables::is_synthetic_ref_id(id),
        "resolve_sut_id: oracle-only id {id} has no SUT pairing — either the per-tick reconcile \
         never mapped it, or this adapter was wired with a resolver that is not the composed \
         runner's shared one. Mapped: {:?}",
        map.keys().collect::<Vec<_>>()
    );
    id.clone()
}

// ── Block-mutation intent (relocated from holon-integration-tests, Phase 1a
// Step 2 / B1) ────────────────────────────────────────────────────────────
//
// The org-free CORE of the PBT harness's mutation model lives here so the
// mutation-carrying SUT caps (`SutSeamMutate`, `SutApplyMutation`) can live in
// `holon-pbt-core` (below `holon-orgmode`). The org-dependent reference-model
// applier (`Mutation::apply_to` + its `OrgBlockExt` helpers) stays in
// `holon-integration-tests` as a `MutationApply` extension trait.

/// Source of a mutation — WHO/HOW it entered the system. Test-scenario
/// vocabulary (`LoroPeer { peer_idx }` is meaningless in prod), which is why
/// this is harness-only and not in `holon-api`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum MutationSource {
    /// User action via BackendEngine operations (through ctx.execute_op)
    UI,
    /// External change to an Org file (simulates file edit)
    External,
    /// Block created by an action watcher (trigger query → action execution)
    Action,
    /// Mutation applied through a Loro CRDT *peer* (not the primary instance).
    /// Diverges from the primary until a separate
    /// `SyncWithPeer`/`MergeFromPeer` transition converges it. `peer_idx`
    /// selects which peer (from prior `AddPeer`s) the mutation targets.
    LoroPeer { peer_idx: usize },
}

/// A block-model mutation intent.
///
/// **Harness twin of production `holon_api::change_set::ChangeOp` /
/// `ChangeSet`.** Same Create / Update≈SetField / Move≈Relocate / Delete shape;
/// `MutationEvent` ≈ a single-op `ChangeSet` + source. They are the same
/// concept expressed twice (once for prod, once for the harness). Physically
/// unifying them (harness speaks `ChangeOp`) is tracked follow-up **B2** —
/// `/tmp/holon-b2-mutation-changeop-dedup-handoff.md` — deliberately NOT done
/// here (it would drag `RestartApp` + the `LoroPeer` source taxonomy into prod
/// `holon-api`, which is backwards).
///
/// The redundant `entity: String` field (always `"block"`) was dropped in B1
/// (parse-don't-validate: a constant is not data). `to_operation` now emits the
/// `"block"` entity literally.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum Mutation {
    Create {
        id: EntityUri,
        parent_id: EntityUri,
        fields: HashMap<String, Value>,
    },
    Update {
        id: EntityUri,
        fields: HashMap<String, Value>,
    },
    Delete {
        id: EntityUri,
    },
    Move {
        id: EntityUri,
        new_parent_id: EntityUri,
    },
    /// Simulate app restart: clears FileSyncController's last_projection.
    /// This tests that re-parsing org files doesn't create orphan blocks in
    /// Loro.
    RestartApp,
}

impl Mutation {
    /// Returns the block ID targeted by this mutation, if any.
    pub fn target_block_id(&self) -> Option<EntityUri> {
        match self {
            Mutation::Create { id, .. }
            | Mutation::Update { id, .. }
            | Mutation::Delete { id, .. }
            | Mutation::Move { id, .. } => Some(id.clone()),
            Mutation::RestartApp => None,
        }
    }

    /// Convert mutation to BackendEngine operation parameters.
    pub fn to_operation(&self) -> (String, String, HashMap<String, Value>) {
        match self {
            Mutation::Create {
                id,
                parent_id,
                fields,
            } => {
                let mut params = fields.clone();
                params.insert("id".to_string(), id.clone().into());
                params.insert("parent_id".to_string(), parent_id.clone().into());
                ("block".to_string(), "create".to_string(), params)
            }
            Mutation::Update { id, fields } => {
                let mut params = HashMap::new();
                params.insert("id".to_string(), id.clone().into());

                // Check if update targets a known SQL column or a custom
                // property. Known columns use set_field (single-field update);
                // custom properties use the "update" operation which packs
                // unknown keys into the `properties` JSON column via
                // partition_params.
                const KNOWN_COLUMNS: &[&str] = &[
                    "content",
                    "parent_id",
                    "content_type",
                    "source_language",
                    "source_name",
                    "collapsed",
                    "widget_only",
                    "block_type",
                ];

                let has_custom_props = fields.keys().any(|k| !KNOWN_COLUMNS.contains(&k.as_str()));

                if has_custom_props {
                    // Use "update" operation — partition_params will pack
                    // custom keys into the properties JSON column.
                    for (k, v) in fields.iter() {
                        params.insert(k.clone(), v.clone());
                    }
                    ("block".to_string(), "update".to_string(), params)
                } else if let Some((field_name, field_value)) = fields
                    .iter()
                    .find(|(k, _)| *k != "id" && *k != "parent_id")
                    .map(|(k, v)| (k.clone(), v.clone()))
                {
                    params.insert("field".to_string(), Value::String(field_name));
                    params.insert("value".to_string(), field_value);
                    ("block".to_string(), "set_field".to_string(), params)
                } else {
                    params.insert("field".to_string(), Value::String("content".to_string()));
                    params.insert("value".to_string(), Value::String(String::new()));
                    ("block".to_string(), "set_field".to_string(), params)
                }
            }
            Mutation::Delete { id } => {
                let mut params = HashMap::new();
                params.insert("id".to_string(), id.clone().into());
                ("block".to_string(), "delete".to_string(), params)
            }
            Mutation::Move { id, new_parent_id } => {
                let mut params = HashMap::new();
                params.insert("id".to_string(), id.clone().into());
                params.insert("parent_id".to_string(), new_parent_id.clone().into());
                ("block".to_string(), "set_field".to_string(), params)
            }
            Mutation::RestartApp => (
                "_restart".to_string(),
                "restart".to_string(),
                HashMap::new(),
            ),
        }
    }
}

/// A mutation event with source information.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MutationEvent {
    pub source: MutationSource,
    pub mutation: Mutation,
}

// ── Task-state cycle vocabulary + fixture-corruption kind (relocated from
// holon-integration-tests, Phase 1a Step 2) so the caps that name them
// (`SutMutate`, `SutFixtureFs`) can live in holon-pbt-core. ─────────────────

/// The production task-state cycle, in click order.
pub const TASK_STATE_CYCLE: &[&str] = &["", "TODO", "DOING", "DONE"];

/// The order in which an external editor saves the two files of a cut &
/// paste between org pages, when both saves land before anything else happens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CutPasteSaveOrder {
    /// The source (cut) is saved and ingested before the target (paste).
    SourceFirst,
    /// Both are saved back to back, target first, and ingested in whatever
    /// order the watcher delivers them.
    TargetFirst,
}

impl CutPasteSaveOrder {
    pub const ALL: [CutPasteSaveOrder; 2] = [Self::SourceFirst, Self::TargetFirst];
}

/// How a pasted copy whose source is not saved yet is resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CutPasteFinish {
    /// The source is saved without the block: the copy is adopted.
    SourceSaved,
    /// The user deletes the pasted copy: the block stays in the source.
    CopyDeletedFromTarget,
}

impl CutPasteFinish {
    pub const ALL: [CutPasteFinish; 2] = [Self::SourceSaved, Self::CopyDeletedFromTarget];
}

/// An external editor retitles `block`'s headline while no session is up —
/// what a user does to a file after the app died. `disk_text` is the title the
/// file carries, so the headline is found even in a file without ids.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RetitleWhileDown {
    pub block: holon_api::EntityUri,
    pub disk_text: String,
    pub text: String,
}

/// One edit an external editor saves into an org file. A block's headline is
/// found by its `:ID:` drawer, or by its title `disk_text` when the file holds
/// no id for it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ExternalFileEdit {
    /// Replace the headline title `disk_text` of `block` with `text`.
    EditLine {
        block: holon_api::EntityUri,
        disk_text: String,
        text: String,
    },
    /// Cut the section of `block` out of the file.
    DeleteLine {
        block: holon_api::EntityUri,
        disk_text: String,
    },
    /// Drop the document's own `:ID:` from the file header. The step does not
    /// wait for the ingest, so the next step can run before Holon reads it.
    StripDocId,
    /// Truncate the file to zero bytes, or to [`WHITESPACE_ONLY`].
    Empty { whitespace: bool },
    /// Append a top-level headline `title` without an `:ID:` drawer.
    AddIdlessHeadline { title: String },
}

/// The state of a shared page's org file when the owner ends the share.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FileAtShareEnd {
    /// The file holds what the store holds.
    InStep,
    /// An external editor has just retitled `block`'s headline `disk_text` to
    /// `text`, and Holon has not read the file since. Unless `watcher_sees`,
    /// the save reaches Holon without a watcher event, so the end always meets
    /// it unread.
    Edited {
        block: holon_api::EntityUri,
        disk_text: String,
        text: String,
        watcher_sees: bool,
    },
    /// An external editor has pasted `foreign`, a block of another document,
    /// into the file, so Holon holds the file. The end is refused until the
    /// user leaves the hold by `exit`.
    Held {
        foreign: holon_api::EntityUri,
        exit: HeldFileExit,
    },
}

/// The button by which the user leaves the hold of a shared page's file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum HeldFileExit {
    /// The file goes back; a kept copy has the held text.
    KeepCopy,
    /// The file goes back; the held text is gone.
    Discard,
    /// The pasted block stays in the page as a new block under a fresh id.
    PublishHere,
}

/// The headline an outside editor pastes for [`FileAtShareEnd::Held`].
pub const PASTED_TITLE: &str = "pasted";

/// What [`ExternalFileEdit::Empty`] with `whitespace` leaves in the file.
pub const WHITESPACE_ONLY: &str = " \t\n  \n";

impl ExternalFileEdit {
    pub fn emptied_text(whitespace: bool) -> &'static str {
        if whitespace { WHITESPACE_ONLY } else { "" }
    }
}

/// Parse-don't-validate target state for `ToggleState`: clicking the
/// state_toggle widget can only ever land on a production-cycle member, so the
/// type makes off-cycle targets unrepresentable. Serialized as the keyword
/// string (`""`/`"TODO"`/…) so old capture JSONs (plain strings) still load.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(into = "String", try_from = "String")]
pub enum CycleTarget {
    Clear,
    Todo,
    Doing,
    Done,
}

impl CycleTarget {
    pub const ALL: [CycleTarget; 4] = [Self::Clear, Self::Todo, Self::Doing, Self::Done];

    pub fn keyword(self) -> &'static str {
        match self {
            Self::Clear => "",
            Self::Todo => "TODO",
            Self::Doing => "DOING",
            Self::Done => "DONE",
        }
    }

    pub fn idx(self) -> usize {
        match self {
            Self::Clear => 0,
            Self::Todo => 1,
            Self::Doing => 2,
            Self::Done => 3,
        }
    }
}

impl From<CycleTarget> for String {
    fn from(t: CycleTarget) -> String {
        t.keyword().to_string()
    }
}

impl TryFrom<String> for CycleTarget {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|t| t.keyword() == s)
            .ok_or_else(|| {
                format!("not a production-cycle keyword: {s:?} (cycle {TASK_STATE_CYCLE:?})")
            })
    }
}

/// How a stale/corrupt Loro snapshot fixture is malformed (drives
/// `CreateStaleLoro` via `SutFixtureFs::create_stale_loro`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LoroCorruptionType {
    /// Empty file (0 bytes)
    Empty,
    /// File with partial/truncated Loro header
    Truncated,
    /// File with invalid magic bytes
    InvalidHeader,
}

/// Pins [`resolve_sut_id`]'s split-label guard. Without these, a refactor could
/// widen the pass-through and silently restore the split-id family (oracle-only
/// `block::split-N` labels reaching production).
#[cfg(test)]
mod resolve_sut_id_tests {
    use super::*;

    /// Pairs of BARE block-local ids, built with the same `EntityUri::block`
    /// constructor the oracle mints with — a split tail's local part is
    /// `":split-N"`, which is what makes its URI `block::split-N`.
    fn map_of(pairs: &[(&str, &str)]) -> DocUriMap {
        Arc::new(Mutex::new(
            pairs
                .iter()
                .map(|(k, v)| (EntityUri::block(k), EntityUri::block(v)))
                .collect(),
        ))
    }

    #[test]
    fn unmapped_split_label_panics_naming_the_map() {
        let map = map_of(&[(":split-9", "real-9")]);
        let err = std::panic::catch_unwind(|| resolve_sut_id(&map, &EntityUri::block(":split-0")))
            .expect_err("an unmapped split label must not resolve silently");
        let msg = err
            .downcast_ref::<String>()
            .expect("panic payload is a String");
        assert!(msg.contains("block::split-0"), "names the id: {msg}");
        // The map contents are the diagnostic that makes the failure
        // actionable.
        assert!(msg.contains("block::split-9"), "names the map: {msg}");
    }

    #[test]
    fn born_equal_and_decoy_ids_pass_through_unchanged() {
        let map = map_of(&[]);
        // `split-target-block` is the DECOY: it contains "split-" but is a
        // real, born-equal id (single colon), not an oracle-only
        // `block::split-N`.
        for id in ["gen-1", "bulk-1-2", "split-target-block"] {
            let uri = EntityUri::block(id);
            assert_eq!(resolve_sut_id(&map, &uri), uri, "{id} must pass through");
        }
    }

    #[test]
    fn mapped_split_label_resolves_to_the_real_id() {
        let map = map_of(&[(":split-0", "9f2c")]);
        assert_eq!(
            resolve_sut_id(&map, &EntityUri::block(":split-0")),
            EntityUri::block("9f2c")
        );
    }
}
