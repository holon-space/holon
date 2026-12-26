//! Undo/Redo substrate: C-shaped, serializable, word-boundary-grouped history.
//!
//! An [`UndoEntry`] is a self-describing, serializable record of one reversible
//! step: the forward `ops`, their `inverse_ops`, the [`OpOrigin`] provenance, a
//! `group_id`, and two [`Precondition`] fingerprints (the state each direction
//! expects to find). Undo executes `inverse_ops`; redo re-executes `ops`; no
//! inverse is ever recomputed at replay time — it is stored.
//!
//! Grouping is **word-boundary** and content-based (ADR-ruled by Martin, NOT
//! focus-edge, NOT time-window): consecutive single-alphanumeric-character
//! typing edits on the SAME (entity, field) coalesce into the open group; a
//! non-alphanumeric character is included and CLOSES the group;
//! single-character deletions coalesce into their own runs; any structural op
//! is its own entry and closes the open group. Keys that come joined in one
//! write count like single keys, except across a word border. Deterministic —
//! no clocks.

use async_trait::async_trait;
use holon_api::BEFORE_TEXT_PARAM;
use holon_api::EntityUri;
use holon_api::OpOrigin;
use holon_api::Operation;
use holon_api::Value;
use serde::Deserialize;
use serde::Serialize;

use crate::traits::DeltaFingerprint;
use crate::traits::FieldDelta;

/// Read the current value of a projected (entity, field) so a stored
/// [`Precondition`] can be verified against live state at replay time.
/// Implemented in the `holon` crate over the replica's projection table.
///
/// The entity is typed, not a string: the projection keys its rows by the
/// SCHEME-QUALIFIED id, while the write leg accepts an unschemed one and
/// normalizes it. A `&str` parameter let the two forms drift apart silently —
/// a read addressed by the bare form matched no row, and the caller could not
/// tell "this entity has no such value" from "I asked the wrong question".
#[async_trait]
pub trait UndoStateReader: Send + Sync {
    async fn field_value(&self, entity: &EntityUri, field: &str) -> anyhow::Result<Option<Value>>;
}

/// Persist the undo/redo history per replica DB so it survives a restart.
/// A single serialized snapshot of the whole [`UndoStack`] is the compacted
/// equivalent of a per-entry log; correctness (re-verified at replay via the
/// staleness policy) is what makes persistence safe.
#[async_trait]
pub trait UndoStore: Send + Sync {
    /// The last saved snapshot JSON, or `None` on a fresh replica.
    async fn load(&self) -> anyhow::Result<Option<String>>;
    /// Persist the current snapshot JSON with a monotonic sequence number.
    async fn save(&self, state_json: &str, seq: i64) -> anyhow::Result<()>;
}

/// Verify a [`Precondition`] against live state via `reader`. Returns
/// `Ok(None)` when the state still matches (safe to replay), or `Ok(Some(msg))`
/// naming the first divergent field (stale — the replay must be abandoned).
pub async fn verify_precondition(
    reader: &dyn UndoStateReader,
    precondition: &Precondition,
) -> anyhow::Result<Option<String>> {
    for fp in &precondition.fields {
        let current = reader.field_value(&fp.entity_id, &fp.field).await?;
        let matches = match &current {
            Some(v) => v == &fp.expected,
            None => matches!(fp.expected, Value::Null),
        } || (fp.field == "marks"
            && same_marks(reader, fp, current.as_ref()).await?);
        if !matches {
            return Ok(Some(format!(
                "state changed under undo: {}.{} expected {:?} but found {:?}",
                fp.entity_id, fp.field, fp.expected, current
            )));
        }
    }
    Ok(None)
}

/// Whether a line shows the marks that a step wrote. A write of marks alone can
/// reach past the end of the text, and every reader clips it there.
async fn same_marks(
    reader: &dyn UndoStateReader,
    fp: &FieldFingerprint,
    current: Option<&Value>,
) -> anyhow::Result<bool> {
    let Some(Value::String(text)) = reader.field_value(&fp.entity_id, "content").await? else {
        return Ok(false);
    };
    let shown = |value: Option<&Value>| -> anyhow::Result<Vec<holon_api::MarkSpan>> {
        let mut marks = match value {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::String(json) | Value::Json(json)) => holon_api::marks_from_json(json)?,
            Some(other) => anyhow::bail!("marks of {} are {other:?}", fp.entity_id),
        };
        holon_api::canonicalize_marks_against(&text, &mut marks, fp.entity_id.as_str());
        Ok(marks)
    };
    Ok(shown(current)? == shown(Some(&fp.expected))?)
}

/// The expected current value of one (entity, field) — one component of a
/// [`Precondition`] fingerprint.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FieldFingerprint {
    /// Parsed once, where the fingerprint is taken from a [`FieldDelta`], so
    /// the replay-time read cannot be addressed by a form the projection does
    /// not key on. A persisted snapshot is the other entry point, hence the
    /// healing deserializer.
    #[serde(deserialize_with = "entity_uri_from_stored")]
    pub entity_id: EntityUri,
    pub field: String,
    pub expected: Value,
}

impl FieldFingerprint {
    /// What must hold of `delta`'s entity for a replay, when the step left
    /// `value` in the field; `None` when nothing readable tells.
    fn of(delta: &FieldDelta, value: &Value) -> Option<Self> {
        // ALLOW(entity_uri_from_raw): the delta's entity id enters from an
        // operation param, where an unschemed id names the block — the reading
        // the write leg already gave it.
        let entity_id = EntityUri::from_raw(&delta.entity_id);
        let (field, expected) = match delta.fingerprint {
            DeltaFingerprint::Readable => (delta.field.clone(), value.clone()),
            DeltaFingerprint::EntityExists => {
                ("id".to_string(), Value::String(entity_id.to_string()))
            }
            DeltaFingerprint::HistoryOnly => return None,
        };
        Some(Self {
            entity_id,
            field,
            expected,
        })
    }
}

/// Parse the entity id of a fingerprint read back from a persisted undo
/// snapshot. Snapshots written before the id was typed can carry an unschemed
/// id, which is a `block` id — the same reading the write leg gives it.
fn entity_uri_from_stored<'de, D: serde::Deserializer<'de>>(d: D) -> Result<EntityUri, D::Error> {
    let raw = String::deserialize(d)?;
    EntityUri::try_from_raw(&raw).map_err(serde::de::Error::custom)
}

/// A fingerprint of the state an inverse (or forward) replay was computed
/// against. Cheapest reliable field available at the dispatch layer: the exact
/// (entity, field) → value the step wrote, taken from the operation's
/// [`FieldDelta`]s. Staleness = current value diverges from the fingerprint.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Precondition {
    pub fields: Vec<FieldFingerprint>,
}

impl Precondition {
    /// Fingerprint of the *post-forward* state (what the ops wrote): checked
    /// before an undo replays the inverse.
    pub fn forward(changes: &[FieldDelta]) -> Self {
        Self {
            fields: last_per_field(
                changes
                    .iter()
                    .filter_map(|d| FieldFingerprint::of(d, &d.new_value))
                    .collect(),
            ),
        }
    }

    /// Fingerprint of the *post-inverse* state (what an undo restores): checked
    /// before a redo replays the forward ops.
    ///
    /// Of an entity that the step made, only its absence is checked: a later
    /// change of the same step can name a field of it as removed.
    pub fn inverse(changes: &[FieldDelta]) -> Self {
        let mut fields = first_per_field(
            changes
                .iter()
                .filter_map(|d| FieldFingerprint::of(d, &d.old_value))
                .collect(),
        );
        let made: Vec<_> = fields
            .iter()
            .filter(|fp| fp.field == "id" && fp.expected == Value::Null)
            .map(|fp| fp.entity_id.clone())
            .collect();
        fields.retain(|fp| fp.field == "id" || !made.contains(&fp.entity_id));
        Self { fields }
    }

    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }
}

/// The first fingerprint of each `(entity, field)`: what a step found that
/// writes a field several times.
fn first_per_field(mut fields: Vec<FieldFingerprint>) -> Vec<FieldFingerprint> {
    let mut seen = std::collections::HashSet::new();
    fields.retain(|fp| seen.insert((fp.entity_id.clone(), fp.field.clone())));
    fields
}

/// The last fingerprint of each `(entity, field)`: what such a step left.
fn last_per_field(mut fields: Vec<FieldFingerprint>) -> Vec<FieldFingerprint> {
    fields.reverse();
    let mut fields = first_per_field(fields);
    fields.reverse();
    fields
}

/// Merge per-`(entity, field)` fingerprints across a composite group's buffered
/// entries into one [`Precondition`], excluding derived positional columns
/// ([`is_derived_positional_field`]). `last_wins=true` keeps the LAST
/// contributor per field (the post-group forward precondition, checked before
/// undo); `false` keeps the FIRST (the pre-group redo precondition, checked
/// before redo). Output is deterministic (sorted by `(entity_id, field)`).
fn merge_fingerprints<'a>(
    preconditions: impl Iterator<Item = &'a Precondition>,
    last_wins: bool,
) -> Precondition {
    use std::collections::BTreeMap;
    use std::collections::btree_map::Entry;

    let mut by_key: BTreeMap<(EntityUri, String), Value> = BTreeMap::new();
    for pre in preconditions {
        for fp in &pre.fields {
            if is_derived_positional_field(&fp.field) {
                continue;
            }
            match by_key.entry((fp.entity_id.clone(), fp.field.clone())) {
                Entry::Vacant(v) => {
                    v.insert(fp.expected.clone());
                }
                Entry::Occupied(mut o) => {
                    if last_wins {
                        o.insert(fp.expected.clone());
                    }
                }
            }
        }
    }
    Precondition {
        fields: by_key
            .into_iter()
            .map(|((entity_id, field), expected)| FieldFingerprint {
                entity_id,
                field,
                expected,
            })
            .collect(),
    }
}

/// The text half of the user's one undo stack.
///
/// Implemented by the CRDT's undo manager. The engine holds it as `Option`:
/// a wiring without a CRDT (SqlOnly) has no text manager, and there every
/// entry is an ordinary inverse-op entry — which is exactly why the journal,
/// not the manager, stays the single user-facing stack.
///
/// The engine owns the ORDER; this trait only moves one step at a time.
pub trait TextUndoDelegate: Send + Sync {
    /// How many undo steps the manager holds. The journal keeps one
    /// text-epoch marker per step, and tops the difference up before it
    /// journals or replays anything.
    fn undo_depth(&self) -> anyhow::Result<usize>;

    /// Take back one step. `Ok(false)` means the manager had nothing, which
    /// for a marker that exists is a contradiction the caller must surface.
    fn undo_one(&self) -> anyhow::Result<bool>;

    /// Reapply one step. `Ok(false)` as above.
    fn redo_one(&self) -> anyhow::Result<bool>;
}

/// How many text-undo groups the manager may hold.
///
/// Equal to the journal's default operation cap, and enforced on the manager
/// itself (`set_max_undo_steps`), which evicts its oldest group exactly as the
/// journal evicts its oldest entry. Without it the manager is unbounded
/// (`usize::MAX` in the pinned fork) while the journal is not, and the two
/// counts drift apart the moment the journal trims.
pub const TEXT_UNDO_MAX_GROUPS: usize = 100;

/// What an entry's inverse IS.
///
/// The user has ONE undo stack, but two mechanisms sit under it: an inverse
/// journal that replays operations, and the CRDT's undo manager that takes back
/// this peer's characters without touching a peer's. A marker occupies the
/// position the typing had in real time, so ordering is free — there is no
/// second stack and no second clock (D115.A, Option A).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum EntryKind {
    /// Replay the inverse operations. The only kind before the cell leg
    /// existed.
    Ops {
        /// Forward operations (a Vec so a compound split/join is one entry; a
        /// single-op edit is a Vec-of-1). Redo re-executes these in order.
        ops: Vec<Operation>,
        /// Inverse operations. Undo executes these in order. Frozen at group
        /// open ("first pre-state wins") so one undo restores the pre-group
        /// state.
        inverse_ops: Vec<Operation>,
    },
    /// Ask the text-undo manager for one step.
    ///
    /// There is nowhere to put operations, so a marker cannot carry any — by
    /// the shape of the type, not by a constructor's discipline. That is what
    /// keeps a marker out of word-boundary coalescing
    /// ([`UndoEntry::coalescible_edit`] needs exactly one op on each side) and
    /// out of `compose`, however it is built: by a literal, by `Default`, or
    /// by deserializing attacker-shaped JSON.
    TextEpoch,
}

/// A single reversible history step. Serializable so it survives a restart and
/// is re-verified against live state (the same staleness policy) at replay.
///
/// `Deserialize` is hand-written ([`UndoEntryOnDisk`]) because the operations
/// USED to live at the top level, beside `kind`. A derived impl with
/// `#[serde(default)]` would read such a row as an empty `Ops` — an entry that
/// loads successfully and undoes nothing, which is worse than refusing. The
/// hand-written one reads both shapes and keeps the operations.
#[derive(Clone, Debug, Serialize)]
pub struct UndoEntry {
    /// Whether undo replays this entry's operations or delegates one step to
    /// the text manager. Rows that predate the marker are handled by the
    /// hand-written `Deserialize` above, not by a serde default.
    pub kind: EntryKind,
    /// Who caused this step. Only [`OpOrigin::User`] entries are ever stored.
    pub origin: OpOrigin,
    /// Coalescing group identity (stable across a coalesced run).
    pub group_id: u64,
    /// Post-forward fingerprint; advances as the group coalesces so external
    /// mutations (not our own in-group typing) are what trips staleness.
    pub precondition: Precondition,
    /// Post-inverse fingerprint; frozen at group open (redo staleness target).
    pub redo_precondition: Precondition,
}

impl Default for EntryKind {
    fn default() -> Self {
        Self::Ops {
            ops: Vec::new(),
            inverse_ops: Vec::new(),
        }
    }
}

/// The on-disk shape, old and new. `kind` is absent in rows written before the
/// cell leg; those carry `ops`/`inverse_ops` at the top level instead.
#[derive(Deserialize)]
struct UndoEntryOnDisk {
    #[serde(default)]
    kind: Option<EntryKind>,
    #[serde(default)]
    ops: Vec<Operation>,
    #[serde(default)]
    inverse_ops: Vec<Operation>,
    origin: OpOrigin,
    group_id: u64,
    precondition: Precondition,
    redo_precondition: Precondition,
}

impl<'de> Deserialize<'de> for UndoEntry {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = UndoEntryOnDisk::deserialize(d)?;
        Ok(Self {
            kind: raw.kind.unwrap_or(EntryKind::Ops {
                ops: raw.ops,
                inverse_ops: raw.inverse_ops,
            }),
            origin: raw.origin,
            group_id: raw.group_id,
            precondition: raw.precondition,
            redo_precondition: raw.redo_precondition,
        })
    }
}

impl UndoEntry {
    /// A marker standing where one text-undo group happened.
    ///
    /// That a marker cannot carry operations is enforced by the SHAPE of
    /// [`EntryKind`], not by this constructor: the `TextEpoch` variant has no
    /// field to put them in. So a literal, a `Default`, and deserialized JSON
    /// are all equally unable to forge one — which a private token could not
    /// promise, because `Default` and `Deserialize` reconstruct it.
    ///
    /// ```compile_fail
    /// # use holon_core::undo::{EntryKind, UndoEntry};
    /// # use holon_api::Operation;
    /// # use std::collections::HashMap;
    /// // A text-epoch marker carrying operations is unrepresentable.
    /// let forged = EntryKind::TextEpoch {
    ///     ops: vec![Operation::new("block", "delete", "Delete", HashMap::new())],
    ///     inverse_ops: vec![],
    /// };
    /// ```
    ///
    /// ```compile_fail
    /// # use holon_core::undo::EntryKind;
    /// // And it takes no payload at all, so no token can be smuggled in.
    /// let forged = EntryKind::TextEpoch(Default::default());
    /// ```
    ///
    /// Both operation vectors are empty, which is what keeps a marker out of
    /// word-boundary coalescing ([`Self::coalescible_edit`] needs exactly one
    /// op on each side) and out of `compose`. Constructing one any other way
    /// would be able to carry operations it must not have, so this is the only
    /// way to make one.
    pub fn text_epoch(group_id: u64) -> Self {
        Self {
            kind: EntryKind::TextEpoch,
            origin: OpOrigin::User,
            group_id,
            precondition: Precondition::default(),
            redo_precondition: Precondition::default(),
        }
    }

    /// An ordinary journalled step.
    pub fn of_ops(
        ops: Vec<Operation>,
        inverse_ops: Vec<Operation>,
        origin: OpOrigin,
        group_id: u64,
        precondition: Precondition,
        redo_precondition: Precondition,
    ) -> Self {
        Self {
            kind: EntryKind::Ops { ops, inverse_ops },
            origin,
            group_id,
            precondition,
            redo_precondition,
        }
    }

    /// Whether undo must delegate this entry to the text-undo manager.
    pub fn is_text_epoch(&self) -> bool {
        matches!(self.kind, EntryKind::TextEpoch)
    }

    /// Forward operations. Empty for a marker, which holds none by type.
    pub fn ops(&self) -> &[Operation] {
        match &self.kind {
            EntryKind::Ops { ops, .. } => ops,
            EntryKind::TextEpoch => &[],
        }
    }

    /// Inverse operations. Empty for a marker.
    pub fn inverse_ops(&self) -> &[Operation] {
        match &self.kind {
            EntryKind::Ops { inverse_ops, .. } => inverse_ops,
            EntryKind::TextEpoch => &[],
        }
    }

    /// Mutable access to both vectors, for coalescing. `None` for a marker —
    /// there is nothing to coalesce into.
    fn ops_mut(&mut self) -> Option<(&mut Vec<Operation>, &mut Vec<Operation>)> {
        match &mut self.kind {
            EntryKind::Ops { ops, inverse_ops } => Some((ops, inverse_ops)),
            EntryKind::TextEpoch => None,
        }
    }

    /// Human-readable label for the undo direction (UI).
    pub fn undo_display_name(&self) -> &str {
        if self.is_text_epoch() {
            return "Typing";
        }
        self.inverse_ops()
            .first()
            .map(|o| o.display_name.as_str())
            .unwrap_or("")
    }

    /// Human-readable label for the redo direction (UI).
    pub fn redo_display_name(&self) -> &str {
        if self.is_text_epoch() {
            return "Typing";
        }
        self.ops()
            .first()
            .map(|o| o.display_name.as_str())
            .unwrap_or("")
    }

    /// If this entry is a text edit of one (entity, field),
    /// return `(entity, field, old_text, new_text)`. Only such entries
    /// participate in word-boundary coalescing.
    fn coalescible_edit(&self) -> Option<(EntityUri, String, String, String)> {
        if self.ops().len() != 1 || self.inverse_ops().len() != 1 {
            return None;
        }
        let fwd = &self.ops()[0];
        let inv = &self.inverse_ops()[0];
        if fwd.op_name != "set_field" {
            return None;
        }
        let raw_id = fwd.params.get("id").and_then(Value::as_string_owned)?;
        // Parsed here for the same reason the fingerprint is: the raw param
        // carries either id form, and two spellings of one block must not open
        // two coalescing groups. The journalled ops keep their raw strings.
        // ALLOW(entity_uri_from_raw): `fwd.params["id"]` is an operation param.
        let entity_id = EntityUri::from_raw(&raw_id);
        let field = fwd.params.get("field").and_then(Value::as_string_owned)?;
        let new_text = fwd.params.get("value").and_then(Value::as_string_owned)?;
        // The inverse of a typed text names the stored text, which can hold
        // letters of another writer that the person did not see. An inverse
        // that brings the whole text back is grouped by that text: the store
        // can have dropped a space that the person saw.
        let old_text = match fwd.params.get(BEFORE_TEXT_PARAM) {
            Some(before) if inv.params.contains_key(BEFORE_TEXT_PARAM) => {
                before.as_string_owned()?
            }
            _ => inv.params.get("value").and_then(restored_text)?,
        };
        Some((entity_id, field, old_text, new_text))
    }
}

/// The inverse of a split. Its own inverse is [`PUTS_SPLIT_LINE`], which a redo
/// runs in place of the split: a split run again would make a line with a new
/// id.
pub const REMOVES_SPLIT_LINE: &str = "restore_join";
const PUTS_SPLIT_LINE: &str = "restore_split";
/// The opposite of the delete of a line. It names every field of the line, so
/// a redo gives the line back as it was; the person's own create does not name
/// the time that the store gave it.
pub const PUTS_LINE: &str = "create";

/// The block that `op` names. Both id forms name one block.
fn named_block(op: &Operation) -> Option<EntityUri> {
    let id = op.params.get("id").and_then(Value::as_string_owned)?;
    // ALLOW(entity_uri_from_raw): `op.params["id"]` is an operation param.
    Some(EntityUri::from_raw(&id))
}

/// The typed texts and the created lines among `ops` go on with what their
/// replay in the other direction changed in the store. `opposites` come in the
/// order of that replay, one per typed text; `None` keeps an op as it is.
fn follow_replay(ops: &mut [Operation], opposites: Vec<Option<Operation>>) {
    let (lines, opposites): (Vec<_>, Vec<_>) = opposites
        .into_iter()
        .partition(|op| matches!(op, Some(op) if op.op_name == PUTS_LINE));
    for line in lines.into_iter().flatten() {
        let created = ops.iter_mut().find(|op| {
            op.op_name == PUTS_LINE
                && op.entity_name == line.entity_name
                && named_block(op) == named_block(&line)
        });
        if let Some(op) = created {
            op.params = line.params;
        }
    }
    let (splits, opposites): (Vec<_>, Vec<_>) = opposites
        .into_iter()
        .partition(|op| matches!(op, Some(op) if op.op_name == PUTS_SPLIT_LINE));
    let split_lines = ops
        .iter_mut()
        .filter(|op| matches!(op.op_name.as_str(), "split_block" | PUTS_SPLIT_LINE));
    for (op, split) in split_lines.rev().zip(splits.into_iter().flatten()) {
        *op = split;
    }
    let typed: Vec<_> = ops
        .iter_mut()
        .filter(|op| op.params.contains_key(BEFORE_TEXT_PARAM))
        .collect();
    // Without Loro only the forward side holds typed texts.
    assert!(
        typed.is_empty() || opposites.is_empty() || typed.len() == opposites.len(),
        "{} typed texts, {} opposites",
        typed.len(),
        opposites.len()
    );
    for (op, opposite) in typed.into_iter().rev().zip(opposites) {
        if let Some(opposite) = opposite {
            op.params = opposite.params;
        }
    }
}

/// The text an inverse `set_field` restores. A content inverse carries the
/// prior text and marks as ONE `{text, marks}` Object so undo restores the
/// pair atomically; word-boundary coalescing compares only the text.
fn restored_text(value: &Value) -> Option<String> {
    match value {
        Value::Object(obj) => obj.get("text").and_then(Value::as_string_owned),
        other => other.as_string_owned(),
    }
}

/// The mode of an open coalescing group.
#[derive(Clone, PartialEq, Debug)]
enum GroupMode {
    /// The text that the last insert left and the places where it can have
    /// ended: after "l" typed in
    /// "hel", the text alone does not tell which "l" is the new one. Sorted.
    Typing {
        text: String,
        ends: Vec<usize>,
    },
    Deleting,
}

/// What an `old -> new` edit means for a run of typing. Keys that waited for
/// each other come joined in one write, which counts like its keys.
#[derive(Clone, PartialEq, Debug)]
enum EditDelta {
    /// Alphanumeric chars inserted at one place, or one other char, alone or
    /// behind alphanumeric ones, which closes the group. `starts` holds every
    /// place that gives the same text.
    Insert {
        starts: Vec<usize>,
        added: usize,
        closes: bool,
    },
    /// Exactly one char deleted.
    DeleteOne,
    /// Anything else (a replacement, an insert across a word border): not
    /// coalescible.
    Other,
}

/// How many characters two texts share from their start and from their end.
fn common_ends(a: &[char], b: &[char]) -> (usize, usize) {
    let prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let suffix = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    (prefix, suffix)
}

/// The `starts` in `now` at which typing goes on that left `last`, with its
/// caret at one of `ends`. Letters of another writer in front of the caret move
/// it.
fn going_on(last: &str, ends: &[usize], now: &str, starts: &[usize]) -> Vec<usize> {
    let last: Vec<char> = last.chars().collect();
    let now: Vec<char> = now.chars().collect();
    let (prefix, suffix) = common_ends(&last, &now);
    let is_caret = |at: &usize| {
        let behind = now.len() - at;
        (*at <= prefix && ends.binary_search(at).is_ok())
            || (behind <= suffix && ends.binary_search(&(last.len() - behind)).is_ok())
    };
    starts.iter().copied().filter(is_caret).collect()
}

/// Classify the character delta between two strings.
fn classify_delta(old: &str, new: &str) -> EditDelta {
    let o: Vec<char> = old.chars().collect();
    let n: Vec<char> = new.chars().collect();
    let (prefix, suffix) = common_ends(&o, &n);
    if prefix + suffix < o.len().min(n.len()) {
        return EditDelta::Other;
    }
    if o.len() == n.len() + 1 {
        return EditDelta::DeleteOne;
    }
    if n.len() <= o.len() {
        return EditDelta::Other;
    }
    // "the " typed in front of "tree" reads as "he t" one letter further on,
    // so every place that gives the same text counts.
    let added = n.len() - o.len();
    let starts: Vec<usize> = (o.len() - suffix..=prefix)
        .filter(|at| n[*at..at + added - 1].iter().all(|c| c.is_alphanumeric()))
        .collect();
    match starts.first() {
        Some(at) => EditDelta::Insert {
            closes: !n[at + added - 1].is_alphanumeric(),
            starts,
            added,
        },
        None => EditDelta::Other,
    }
}

/// Grouping state for the top-of-stack open group.
#[derive(Clone, Debug)]
struct OpenGroup {
    key: (EntityUri, String),
    mode: GroupMode,
}

/// An open composite-undo transaction: while present, [`UndoStack::push`]
/// buffers pushed entries here instead of appending them, so `begin_group` …
/// `end_group` collapses N sub-ops into ONE composite [`UndoEntry`]. `depth`
/// tracks nesting: nested `begin_group` deepens it and only the OUTERMOST
/// `end_group` materializes the composite (flatten semantics — a composite is a
/// flat entry, and the product law is one gesture ⇒ one undo).
#[derive(Debug, Clone)]
struct GroupBuffer {
    depth: u32,
    entries: Vec<UndoEntry>,
}

/// Whether `field` is the DERIVED order key (`sort_key`) that structural ops
/// RECOMPUTE from the live tree rather than restore to a captured value — so
/// its post-replay value is a function of the current sibling set, not the
/// pre-op value. Fingerprinting it makes a legitimate undo→redo trip spuriously
/// "stale". Excluded from every composite [`Precondition`] here; the
/// engine-level `convert_block_to_page` compound applies the SAME rule to its
/// hand-assembled entry (single-sourced so the two cannot drift).
pub fn is_derived_positional_field(field: &str) -> bool {
    field == "sort_key"
}

/// Undo/redo history stack of C-shaped [`UndoEntry`] records.
#[derive(Debug, Serialize, Deserialize)]
pub struct UndoStack {
    undo: Vec<UndoEntry>,
    redo: Vec<UndoEntry>,
    max_size: usize,
    next_group_id: u64,
    /// Transient grouping cursor; never serialized — a restart closes the open
    /// group so the first post-restart edit starts a fresh group.
    #[serde(skip)]
    open: Option<OpenGroup>,
    /// Transient composite-group buffer; never serialized — a restart abandons
    /// any in-flight group (its sub-op writes already landed; only the undo
    /// bookkeeping is dropped, exactly as a crash mid-instantiation would).
    #[serde(skip)]
    group: Option<GroupBuffer>,
}

impl UndoStack {
    pub fn new() -> Self {
        Self::with_max_size(100)
    }

    pub fn with_max_size(max_size: usize) -> Self {
        Self {
            undo: Vec::new(),
            redo: Vec::new(),
            max_size,
            next_group_id: 0,
            open: None,
            group: None,
        }
    }

    /// How many text-epoch markers the UNDO side holds.
    ///
    /// The lane's invariant is that this equals the text-undo manager's step
    /// count at every observation point; the engine tops the difference up
    /// before it journals or replays anything.
    pub fn text_epoch_count(&self) -> usize {
        self.undo.iter().filter(|e| e.is_text_epoch()).count()
    }

    /// The next group id, for a caller building an entry outside `push`.
    pub fn next_group_id(&mut self) -> u64 {
        let id = self.next_group_id;
        self.next_group_id += 1;
        id
    }

    /// Push a freshly-executed User entry, applying word-boundary grouping.
    ///
    /// Coalescing extends the open entry's `ops` and advances its forward
    /// precondition, keeping the ORIGINAL `inverse_ops` and `redo_precondition`
    /// so one undo restores the pre-group state. Any new push clears redo.
    pub fn push(&mut self, mut entry: UndoEntry) {
        self.redo.clear();

        // Inside an open composite group: buffer raw, in execution order. No
        // word-boundary coalescing applies (the whole group is one gesture);
        // the buffered entries are folded into ONE composite entry at
        // `end_group`.
        if let Some(group) = self.group.as_mut() {
            group.entries.push(entry);
            return;
        }

        if let Some((entity_id, field, old_text, new_text)) = entry.coalescible_edit() {
            let key = (entity_id, field);
            let delta = classify_delta(&old_text, &new_text);
            // Another writer's text between two keys closes the group: the
            // group's inverse would replace that text too.
            let continues = self
                .undo
                .last()
                .is_some_and(|top| top.precondition == entry.redo_precondition);
            if let Some(open) = &self.open {
                if open.key == key && continues {
                    match (&open.mode, &delta) {
                        (
                            GroupMode::Typing { text, ends },
                            EditDelta::Insert {
                                starts,
                                added,
                                closes,
                            },
                        ) => {
                            let ends: Vec<usize> = going_on(text, ends, &old_text, starts)
                                .iter()
                                .map(|at| at + added)
                                .collect();
                            if !ends.is_empty() {
                                self.coalesce(entry);
                                self.open = (!closes).then_some(OpenGroup {
                                    key,
                                    mode: GroupMode::Typing {
                                        text: new_text,
                                        ends,
                                    },
                                });
                                return;
                            }
                        }
                        (GroupMode::Deleting, EditDelta::DeleteOne) => {
                            return self.coalesce(entry);
                        }
                        _ => {}
                    }
                }
            }
            // Start a fresh group (the previous one, if any, is now closed).
            self.fresh_group_id(&mut entry);
            let mode = match delta {
                EditDelta::Insert {
                    starts,
                    added,
                    closes: false,
                } => Some(GroupMode::Typing {
                    text: new_text,
                    ends: starts.iter().map(|at| at + added).collect(),
                }),
                EditDelta::DeleteOne => Some(GroupMode::Deleting),
                // A lone non-alnum insert (or non-coalescible edit) is its own
                // closed entry.
                _ => None,
            };
            self.append(entry);
            self.open = mode.map(|mode| OpenGroup { key, mode });
            return;
        }

        // Structural / multi-field / non-text op: its own entry; closes group.
        self.fresh_group_id(&mut entry);
        self.append(entry);
        self.open = None;
    }

    /// Assign a fresh group id to `entry`, returning it.
    fn fresh_group_id(&mut self, entry: &mut UndoEntry) -> u64 {
        let id = self.next_group_id;
        self.next_group_id += 1;
        entry.group_id = id;
        id
    }

    /// Append a distinct entry, trimming to `max_size`.
    ///
    /// `max_size` bounds the OPERATION entries only. A text-epoch marker is a
    /// pointer into the text-undo manager, and the manager has its own cap
    /// ([`TEXT_UNDO_MAX_GROUPS`]) with the same evict-oldest discipline; if
    /// operation pressure could evict a marker, the journal would hold fewer
    /// markers than the manager holds groups and the top-up in
    /// `sync_text_epochs` would push a replacement, evicting another operation
    /// entry, for ever. Counting only operation entries makes that
    /// unrepresentable: the two caps bound the two kinds independently, and
    /// the total is bounded by their sum.
    fn append(&mut self, entry: UndoEntry) {
        self.undo.push(entry);
        while self.undo.iter().filter(|e| !e.is_text_epoch()).count() > self.max_size {
            let oldest_op = self
                .undo
                .iter()
                .position(|e| !e.is_text_epoch())
                .expect("the count above found at least one operation entry");
            self.undo.remove(oldest_op);
        }
    }

    /// Drop the OLDEST text-epoch marker, mirroring the manager dropping its
    /// oldest group. Returns whether one was removed.
    pub fn drop_oldest_text_epoch(&mut self) -> bool {
        match self.undo.iter().position(|e| e.is_text_epoch()) {
            Some(at) => {
                self.undo.remove(at);
                true
            }
            None => false,
        }
    }

    /// Fold `entry` into the open (top) group: extend ops, advance the forward
    /// precondition; keep the original redo precondition, and the original
    /// inverse when it restores a whole value.
    fn coalesce(&mut self, entry: UndoEntry) {
        let top = self
            .undo
            .last_mut()
            .expect("open group implies a top undo entry");
        let (top_ops, top_inverses) = top
            .ops_mut()
            .expect("only a coalescible edit opens a group, and a marker is never one");
        top_ops.extend(entry.ops().iter().cloned());
        // An inverse of typed text takes back the letters of its own key only.
        let inverse = &entry.inverse_ops()[0];
        if inverse.params.contains_key(BEFORE_TEXT_PARAM) {
            top_inverses.insert(0, inverse.clone());
        }
        top.precondition = entry.precondition;
    }

    /// Open a composite-undo group. Every User-origin [`push`](Self::push)
    /// until the matching [`end_group`](Self::end_group) is buffered and
    /// folded into ONE composite [`UndoEntry`], so a multi-op operation
    /// (e.g. template instantiation) is ONE undo gesture. Nestable: a
    /// nested `begin_group` just deepens the counter (flatten — see
    /// [`GroupBuffer`]). Opening a group closes any open word-boundary
    /// typing run (a structural boundary).
    pub fn begin_group(&mut self) {
        match self.group.as_mut() {
            Some(group) => group.depth += 1,
            None => {
                self.open = None;
                self.group = Some(GroupBuffer {
                    depth: 1,
                    entries: Vec::new(),
                });
            }
        }
    }

    /// Close the innermost composite-undo group. Loud on imbalance (an
    /// `end_group` with no open group is a programming error, never silent). At
    /// depth 0 the buffered sub-ops materialize as ONE composite entry: forward
    /// `ops` concatenated in execution order (redo replays forward); inverse
    /// `ops` concatenated in REVERSE entry order with each entry's internal
    /// inverse order preserved (undo replays leaf-first / FK-safe). An empty
    /// group (no User pushes) materializes nothing.
    pub fn end_group(&mut self) {
        let group = self
            .group
            .as_mut()
            .expect("end_group without a matching begin_group (unbalanced undo group)");
        assert!(group.depth > 0, "undo group depth underflow");
        group.depth -= 1;
        if group.depth > 0 {
            return; // inner close: flatten, keep buffering
        }
        let entries = self.group.take().expect("group present above").entries;
        if entries.is_empty() {
            return;
        }
        let mut composite = Self::compose(entries);
        self.fresh_group_id(&mut composite);
        self.append(composite);
        self.open = None;
    }

    /// Fold N buffered single-step entries into ONE composite [`UndoEntry`].
    ///
    /// - `ops`: every entry's forward ops, in execution order (redo replays
    ///   forward).
    /// - `inverse_ops`: entries in REVERSE order, each entry's own inverse
    ///   order preserved (leaf-first / FK-safe — a create-then-child group
    ///   undoes child-then-parent).
    /// - `precondition` (checked BEFORE undo ⇒ must equal the POST-group
    ///   state): per (entity, field) the LAST writer's forward fingerprint
    ///   wins.
    /// - `redo_precondition` (checked BEFORE redo ⇒ must equal the PRE-group
    ///   state): per (entity, field) the FIRST writer's inverse fingerprint
    ///   wins. The derived order key (`sort_key`) is excluded from both (see
    ///   [`is_derived_positional_field`]).
    fn compose(entries: Vec<UndoEntry>) -> UndoEntry {
        let mut ops: Vec<Operation> = Vec::new();
        for e in &entries {
            ops.extend(e.ops().iter().cloned());
        }
        let mut inverse_ops: Vec<Operation> = Vec::new();
        for e in entries.iter().rev() {
            inverse_ops.extend(e.inverse_ops().iter().cloned());
        }
        UndoEntry {
            kind: EntryKind::Ops { ops, inverse_ops },
            origin: OpOrigin::User,
            group_id: 0,
            precondition: merge_fingerprints(entries.iter().map(|e| &e.precondition), true),
            redo_precondition: merge_fingerprints(
                entries.iter().map(|e| &e.redo_precondition),
                false,
            ),
        }
    }

    /// Peek the entry that an undo would target (without removing it).
    pub fn peek_undo(&self) -> Option<&UndoEntry> {
        self.undo.last()
    }

    /// Peek the entry that a redo would target.
    pub fn peek_redo(&self) -> Option<&UndoEntry> {
        self.redo.last()
    }

    /// Remove the top undo entry after a *successful* inverse replay, moving it
    /// to the redo stack. Any open group is closed (its history point is
    /// spent). `opposites`: see [`follow_replay`].
    pub fn commit_undo(&mut self, opposites: Vec<Option<Operation>>) -> Option<UndoEntry> {
        self.open = None;
        let mut entry = self.undo.pop()?;
        if let Some((ops, _)) = entry.ops_mut() {
            follow_replay(ops, opposites);
        }
        self.redo.push(entry.clone());
        Some(entry)
    }

    /// Drop the top undo entry WITHOUT moving it to redo — a stale entry whose
    /// inverse must not run. Any open group is closed.
    pub fn drop_undo(&mut self) -> Option<UndoEntry> {
        self.open = None;
        self.undo.pop()
    }

    /// Move the top redo entry back to the undo stack after a successful
    /// forward replay. `opposites`: see [`follow_replay`].
    pub fn commit_redo(&mut self, opposites: Vec<Option<Operation>>) -> Option<UndoEntry> {
        self.open = None;
        let mut entry = self.redo.pop()?;
        if let Some((_, inverse_ops)) = entry.ops_mut() {
            follow_replay(inverse_ops, opposites);
        }
        self.undo.push(entry.clone());
        Some(entry)
    }

    /// Drop the top redo entry (stale) without re-applying.
    pub fn drop_redo(&mut self) -> Option<UndoEntry> {
        self.redo.pop()
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn next_undo_display_name(&self) -> Option<&str> {
        self.undo.last().map(UndoEntry::undo_display_name)
    }

    pub fn next_redo_display_name(&self) -> Option<&str> {
        self.redo.last().map(UndoEntry::redo_display_name)
    }

    /// Number of distinct undo entries (a coalesced group counts once).
    pub fn undo_len(&self) -> usize {
        self.undo.len()
    }

    pub fn redo_len(&self) -> usize {
        self.redo.len()
    }
}

impl Default for UndoStack {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A row written before the cell leg has `ops`/`inverse_ops` at the TOP
    /// level and no `kind`. A derived `Deserialize` with `#[serde(default)]`
    /// would read it as an empty `Ops` — an entry that loads and undoes
    /// nothing. It must keep its operations.
    #[test]
    fn a_pre_marker_row_keeps_its_operations() {
        let legacy = r#"{
            "ops": [{"entity_name":"block","op_name":"create","display_name":"Create","params":{}}],
            "inverse_ops": [{"entity_name":"block","op_name":"delete","display_name":"Delete","params":{}}],
            "origin": "User",
            "group_id": 7,
            "precondition": {"fields": []},
            "redo_precondition": {"fields": []}
        }"#;
        let entry: UndoEntry = serde_json::from_str(legacy)
            .unwrap_or_else(|e| panic!("a pre-marker row must still load: {e}"));
        assert!(!entry.is_text_epoch(), "a legacy row is an ordinary entry");
        assert_eq!(entry.ops().len(), 1, "the forward op was dropped");
        assert_eq!(entry.inverse_ops().len(), 1, "the inverse op was dropped");
        assert_eq!(entry.group_id, 7);
    }
}

#[cfg(test)]
mod tests_original {
    use std::collections::HashMap;

    use super::*;

    /// A `HistoryOnly` delta (edge/junction field, e.g. `tags`) must be
    /// EXCLUDED from both preconditions — otherwise the `SqlUndoStateReader`
    /// would generate an invalid `SELECT tags FROM block_raw` (no such column).
    /// A `Readable` delta on the same batch is still fingerprinted.
    #[test]
    fn history_only_deltas_are_excluded_from_preconditions() {
        let changes = vec![
            FieldDelta::history_only(
                "block:x",
                "tags",
                Value::Null,
                Value::String("todo".to_string()),
            ),
            FieldDelta::new(
                "block:x",
                "content",
                Value::String("a".to_string()),
                Value::String("b".to_string()),
            ),
        ];
        let fwd = Precondition::forward(&changes);
        let inv = Precondition::inverse(&changes);
        assert_eq!(fwd.fields.len(), 1, "only the Readable content delta");
        assert_eq!(fwd.fields[0].field, "content");
        assert_eq!(fwd.fields[0].expected, Value::String("b".to_string()));
        assert_eq!(inv.fields.len(), 1);
        assert_eq!(inv.fields[0].expected, Value::String("a".to_string()));

        // A batch of only history_only deltas yields an empty precondition.
        let only_edge = vec![FieldDelta::history_only(
            "block:x",
            "tags",
            Value::Null,
            Value::String("todo".to_string()),
        )];
        assert!(Precondition::forward(&only_edge).is_empty());
        assert!(Precondition::inverse(&only_edge).is_empty());
    }

    fn set_field_op(id: &str, field: &str, value: &str) -> Operation {
        let mut p = HashMap::new();
        p.insert("id".to_string(), Value::String(id.to_string()));
        p.insert("field".to_string(), Value::String(field.to_string()));
        p.insert("value".to_string(), Value::String(value.to_string()));
        Operation::new("block", "set_field", "Edit", p)
    }

    /// Build a set_field User entry from old -> new content on one block/field.
    fn edit_entry(id: &str, field: &str, old: &str, new: &str) -> UndoEntry {
        let changes = vec![FieldDelta::new(
            id,
            field,
            Value::String(old.to_string()),
            Value::String(new.to_string()),
        )];
        UndoEntry::of_ops(
            vec![set_field_op(id, field, new)],
            vec![set_field_op(id, field, old)],
            OpOrigin::User,
            0,
            Precondition::forward(&changes),
            Precondition::inverse(&changes),
        )
    }

    fn structural_entry(id: &str) -> UndoEntry {
        let mut p = HashMap::new();
        p.insert("id".to_string(), Value::String(id.to_string()));
        UndoEntry::of_ops(
            vec![Operation::new("block", "indent", "Indent", p.clone())],
            vec![Operation::new("block", "outdent", "Outdent", p)],
            OpOrigin::User,
            0,
            Precondition::default(),
            Precondition::default(),
        )
    }

    /// Type a string one alnum char at a time as consecutive set_field entries.
    fn type_string(stack: &mut UndoStack, id: &str, field: &str, text: &str) {
        let mut acc = String::new();
        for ch in text.chars() {
            let old = acc.clone();
            acc.push(ch);
            stack.push(edit_entry(id, field, &old, &acc));
        }
    }

    #[test]
    fn typing_a_word_coalesces_into_one_group() {
        let mut stack = UndoStack::new();
        type_string(&mut stack, "b1", "content", "hello");
        assert_eq!(stack.undo_len(), 1, "hello = one group");
        // The single group's inverse restores the pre-group (empty) state.
        let entry = stack.peek_undo().unwrap();
        assert_eq!(entry.inverse_ops().len(), 1);
        assert_eq!(
            entry.inverse_ops()[0]
                .params
                .get("value")
                .unwrap()
                .as_string_owned(),
            Some(String::new())
        );
        // Forward precondition advanced to the final content.
        assert_eq!(
            entry.precondition.fields[0].expected.as_string_owned(),
            Some("hello".to_string())
        );
    }

    #[test]
    fn space_closes_the_group_at_the_word_boundary() {
        let mut stack = UndoStack::new();
        // "hello world": space after "hello" closes group 1; "world" is group
        // 2.
        type_string(&mut stack, "b1", "content", "hello");
        stack.push(edit_entry("b1", "content", "hello", "hello ")); // space closes
        type_string_from(&mut stack, "b1", "content", "hello ", "world");
        assert_eq!(
            stack.undo_len(),
            2,
            "two words -> two groups split at space"
        );
    }

    /// Continue typing appended chars starting from an existing accumulator.
    fn type_string_from(stack: &mut UndoStack, id: &str, field: &str, base: &str, text: &str) {
        let mut acc = base.to_string();
        for ch in text.chars() {
            let old = acc.clone();
            acc.push(ch);
            stack.push(edit_entry(id, field, &old, &acc));
        }
    }

    #[test]
    fn backspace_run_is_its_own_group() {
        let mut stack = UndoStack::new();
        type_string(&mut stack, "b1", "content", "abc"); // group 1 (typing)
        // delete c, b, a — one deletion run = one group
        stack.push(edit_entry("b1", "content", "abc", "ab"));
        stack.push(edit_entry("b1", "content", "ab", "a"));
        stack.push(edit_entry("b1", "content", "a", ""));
        assert_eq!(stack.undo_len(), 2, "typing group + deletion group");
    }

    #[test]
    fn structural_op_closes_the_group() {
        let mut stack = UndoStack::new();
        type_string(&mut stack, "b1", "content", "ab");
        stack.push(structural_entry("b1")); // closes typing group, own entry
        type_string(&mut stack, "b1", "content", "cd"); // NEW group, not coalesced
        assert_eq!(stack.undo_len(), 3);
    }

    #[test]
    fn different_block_does_not_coalesce() {
        let mut stack = UndoStack::new();
        stack.push(edit_entry("b1", "content", "", "a"));
        stack.push(edit_entry("b2", "content", "", "b"));
        assert_eq!(stack.undo_len(), 2);
    }

    #[test]
    fn roundtrip_serialization_preserves_entries() {
        let mut stack = UndoStack::new();
        type_string(&mut stack, "b1", "content", "hi");
        stack.push(structural_entry("b1"));
        let json = serde_json::to_string(&stack).unwrap();
        let restored: UndoStack = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.undo_len(), 2);
        // After restore the open group is closed: a new alnum edit is its own
        // group.
        let mut restored = restored;
        restored.push(edit_entry("b1", "content", "hi", "hix"));
        assert_eq!(restored.undo_len(), 3);
    }

    #[test]
    fn classify_delta_cases() {
        let insert = |starts: &[usize], added, closes| EditDelta::Insert {
            starts: starts.to_vec(),
            added,
            closes,
        };
        assert_eq!(classify_delta("ab", "abc"), insert(&[2], 1, false));
        assert_eq!(classify_delta("ab", "abb"), insert(&[1, 2], 1, false));
        assert_eq!(classify_delta("ab", "ab "), insert(&[2], 1, true));
        assert_eq!(classify_delta("abc", "ab"), EditDelta::DeleteOne);
        assert_eq!(classify_delta("abc", "axc"), EditDelta::Other);
        assert_eq!(classify_delta("ab", "abcd"), insert(&[2], 2, false));
        assert_eq!(classify_delta("ab", "abc d"), EditDelta::Other);
    }

    // ── Composite-undo grouping (Inc1) ──────────────────────────────────

    /// A create-shaped entry: forward `create{id}`, inverse `delete{id}`.
    fn create_entry(id: &str) -> UndoEntry {
        let mut p = HashMap::new();
        p.insert("id".to_string(), Value::String(id.to_string()));
        UndoEntry::of_ops(
            vec![Operation::new("block", "create", "Create", p.clone())],
            vec![Operation::new("block", "delete", "Delete", p)],
            OpOrigin::User,
            0,
            Precondition::default(),
            Precondition::default(),
        )
    }

    /// The `id` param of each op, in order.
    fn ids_of(ops: &[Operation]) -> Vec<String> {
        ops.iter()
            .map(|o| {
                o.params
                    .get("id")
                    .and_then(Value::as_string_owned)
                    .expect("op has an id param")
            })
            .collect()
    }

    fn op_names(ops: &[Operation]) -> Vec<String> {
        ops.iter().map(|o| o.op_name.clone()).collect()
    }

    #[test]
    fn group_of_n_creates_is_one_composite_entry_inverse_reversed() {
        let mut stack = UndoStack::new();
        stack.begin_group();
        stack.push(create_entry("block:a"));
        stack.push(create_entry("block:b"));
        stack.push(create_entry("block:c"));
        stack.end_group();

        assert_eq!(stack.undo_len(), 1, "the whole group is ONE undo entry");
        let e = stack.peek_undo().unwrap();
        // Forward ops in execution order (redo replays forward).
        assert_eq!(op_names(e.ops()), vec!["create", "create", "create"]);
        assert_eq!(ids_of(e.ops()), vec!["block:a", "block:b", "block:c"]);
        // Inverse ops reversed (leaf-first / FK-safe: delete c, b, a).
        assert_eq!(
            op_names(e.inverse_ops()),
            vec!["delete", "delete", "delete"]
        );
        assert_eq!(
            ids_of(e.inverse_ops()),
            vec!["block:c", "block:b", "block:a"]
        );
    }

    /// Amendment 1: when two ops touch the SAME (entity, field), the
    /// composite's forward `precondition` (checked before undo ⇒ POST-group
    /// state) keeps the LAST writer's new value, and its
    /// `redo_precondition` (checked before redo ⇒ PRE-group state) keeps
    /// the FIRST writer's old value.
    #[test]
    fn composite_precondition_merges_first_pre_and_last_post() {
        let mut stack = UndoStack::new();
        stack.begin_group();
        stack.push(edit_entry("b1", "content", "A", "B")); // A -> B
        stack.push(edit_entry("b1", "content", "B", "C")); // B -> C
        stack.end_group();

        assert_eq!(stack.undo_len(), 1);
        let e = stack.peek_undo().unwrap();

        // Forward precondition = LAST op's post-state (C).
        assert_eq!(e.precondition.fields.len(), 1, "one merged field");
        assert_eq!(
            e.precondition.fields[0].entity_id,
            holon_api::EntityUri::block("b1")
        );
        assert_eq!(e.precondition.fields[0].field, "content");
        assert_eq!(
            e.precondition.fields[0].expected.as_string_owned(),
            Some("C".to_string()),
            "precondition = last-post"
        );

        // Redo precondition = FIRST op's pre-state (A).
        assert_eq!(e.redo_precondition.fields.len(), 1);
        assert_eq!(
            e.redo_precondition.fields[0].expected.as_string_owned(),
            Some("A".to_string()),
            "redo_precondition = first-pre"
        );

        // The two set_field forwards survive in order; inverses reversed.
        assert_eq!(e.ops().len(), 2);
        assert_eq!(e.inverse_ops().len(), 2);
    }

    /// The derived order key never enters a composite precondition (it is
    /// recomputed from the live tree, not restored).
    #[test]
    fn composite_precondition_excludes_sort_key() {
        assert!(is_derived_positional_field("sort_key"));
        assert!(!is_derived_positional_field("content"));

        let entry_for = |id: &str, field: &str, val: &str| {
            let changes = vec![FieldDelta::new(
                id,
                field,
                Value::Null,
                Value::String(val.to_string()),
            )];
            UndoEntry::of_ops(
                vec![set_field_op(id, field, val)],
                vec![set_field_op(id, field, "")],
                OpOrigin::User,
                0,
                Precondition::forward(&changes),
                Precondition::inverse(&changes),
            )
        };
        let mut stack = UndoStack::new();
        stack.begin_group();
        stack.push(entry_for("b1", "content", "x"));
        stack.push(entry_for("b1", "sort_key", "A0"));
        stack.end_group();

        let e = stack.peek_undo().unwrap();
        assert_eq!(
            e.precondition.fields.len(),
            1,
            "only the content field is fingerprinted; sort_key excluded"
        );
        assert_eq!(e.precondition.fields[0].field, "content");
    }

    #[test]
    fn nested_begin_end_flattens_into_one_entry() {
        let mut stack = UndoStack::new();
        stack.begin_group();
        stack.push(create_entry("block:a"));
        stack.begin_group(); // nested: just deepens
        stack.push(create_entry("block:b"));
        stack.end_group(); // inner close: still buffering
        assert_eq!(stack.undo_len(), 0, "inner end does not materialize");
        stack.push(create_entry("block:c"));
        stack.end_group(); // outer close: materialize ONE entry

        assert_eq!(stack.undo_len(), 1);
        let e = stack.peek_undo().unwrap();
        assert_eq!(ids_of(e.ops()), vec!["block:a", "block:b", "block:c"]);
        assert_eq!(
            ids_of(e.inverse_ops()),
            vec!["block:c", "block:b", "block:a"]
        );
    }

    #[test]
    fn empty_group_materializes_nothing() {
        let mut stack = UndoStack::new();
        stack.begin_group();
        stack.end_group();
        assert_eq!(stack.undo_len(), 0);
    }

    #[test]
    #[should_panic(expected = "end_group without a matching begin_group")]
    fn end_group_without_begin_is_loud() {
        let mut stack = UndoStack::new();
        stack.end_group();
    }

    #[test]
    fn a_group_boundary_closes_the_open_typing_run() {
        let mut stack = UndoStack::new();
        type_string(&mut stack, "b1", "content", "ab"); // one typing group
        assert_eq!(stack.undo_len(), 1);

        stack.begin_group(); // closes the typing run
        stack.push(create_entry("block:x"));
        stack.end_group();
        assert_eq!(stack.undo_len(), 2);

        // A further alnum edit must NOT coalesce back into the pre-group typing
        // run — the boundary closed it.
        stack.push(edit_entry("b1", "content", "ab", "abc"));
        assert_eq!(stack.undo_len(), 3);
    }

    #[test]
    fn composite_entry_survives_serialization_roundtrip() {
        let mut stack = UndoStack::new();
        stack.begin_group();
        stack.push(create_entry("block:a"));
        stack.push(create_entry("block:b"));
        stack.end_group();

        let json = serde_json::to_string(&stack).unwrap();
        let restored: UndoStack = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.undo_len(), 1);
        let e = restored.peek_undo().unwrap();
        assert_eq!(ids_of(e.ops()), vec!["block:a", "block:b"]);
        assert_eq!(ids_of(e.inverse_ops()), vec!["block:b", "block:a"]);
    }

    /// An in-flight (open) group is transient: it is never serialized, so a
    /// restart abandons its buffered entries (their writes already landed; only
    /// the undo bookkeeping is dropped).
    #[test]
    fn an_open_group_is_not_serialized() {
        let mut stack = UndoStack::new();
        stack.begin_group();
        stack.push(create_entry("block:a")); // buffered, not yet materialized
        assert_eq!(stack.undo_len(), 0);

        let json = serde_json::to_string(&stack).unwrap();
        let mut restored: UndoStack = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.undo_len(), 0, "buffered group entry not persisted");
        // No open group after restore: the next push is its own normal entry.
        restored.push(create_entry("block:b"));
        assert_eq!(restored.undo_len(), 1);
    }
}

#[cfg(test)]
mod joined_keys {
    use proptest::prelude::*;
    use proptest::test_runner::Config;
    use proptest::test_runner::TestCaseError;
    use proptest::test_runner::TestRunner;

    use super::*;

    /// Words typed one after the other at one place of a text, and the writes
    /// that carry their keys.
    #[derive(Debug, Clone)]
    struct Typed {
        front: String,
        behind: String,
        writes: Vec<String>,
    }

    fn typed(front: &str, behind: &str, writes: &[&str]) -> Typed {
        Typed {
            front: front.to_string(),
            behind: behind.to_string(),
            writes: writes.iter().map(|w| w.to_string()).collect(),
        }
    }

    /// Left out, because the steps differ from those of the single keys by
    /// ruling: a write over the border of two words ("e f"), and joined
    /// deletions. A word pasted directly behind a typed word is the same write
    /// as its joined keys, so it goes on with that word.
    fn typing() -> impl Strategy<Value = Typed> {
        let word = (
            "[a-c1\u{e9}]{0,5}",
            "[ .\n-]",
            prop::collection::vec(any::<bool>(), 6),
        );
        (
            "[a-c ]{0,4}",
            "[a-c ]{0,4}",
            prop::collection::vec(word, 1..5),
            any::<bool>(),
        )
            .prop_map(|(front, behind, words, last_word_is_open)| {
                let last = words.len() - 1;
                let mut writes: Vec<String> = Vec::new();
                for (at, (letters, end, joins)) in words.into_iter().enumerate() {
                    let end = (at != last || !last_word_is_open).then_some(end);
                    let keys = format!("{letters}{}", end.unwrap_or_default());
                    for (at, (key, joins)) in keys.chars().zip(joins).enumerate() {
                        match writes.last_mut() {
                            Some(write) if joins && at > 0 => write.push(key),
                            _ => writes.push(key.to_string()),
                        }
                    }
                }
                Typed {
                    front,
                    behind,
                    writes,
                }
            })
    }

    fn entry(before: &str, after: &str, inverse_of_own_letters: bool) -> UndoEntry {
        let write = |value: &str, was: &str, typed: bool| {
            let mut params: std::collections::HashMap<String, Value> =
                [("id", "block:a"), ("field", "content"), ("value", value)]
                    .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
                    .into();
            if typed {
                params.insert(BEFORE_TEXT_PARAM.into(), Value::String(was.to_string()));
            }
            Operation::new("block", "set_field", "Edit", params)
        };
        let text = |t: &str| Value::String(t.to_string());
        let changes = [FieldDelta::new(
            "block:a",
            "content",
            text(before),
            text(after),
        )];
        UndoEntry::of_ops(
            vec![write(after, before, true)],
            vec![write(before, after, inverse_of_own_letters)],
            OpOrigin::User,
            0,
            Precondition::forward(&changes),
            Precondition::inverse(&changes),
        )
    }

    /// The text before and after each undo step.
    fn steps(case: &Typed, writes: &[String], inverse_of_own_letters: bool) -> Vec<[Value; 2]> {
        let mut stack = UndoStack::new();
        let mut front = case.front.clone();
        for write in writes {
            let before = format!("{front}{}", case.behind);
            front.push_str(write);
            let after = format!("{front}{}", case.behind);
            stack.push(entry(&before, &after, inverse_of_own_letters));
        }
        let text = |p: &Precondition| p.fields[0].expected.clone();
        stack
            .undo
            .iter()
            .map(|e| [text(&e.redo_precondition), text(&e.precondition)])
            .collect()
    }

    fn check(case: &Typed) -> Result<(), TestCaseError> {
        let keys: Vec<String> = case.writes.concat().chars().map(String::from).collect();
        for own_letters in [true, false] {
            prop_assert_eq!(
                steps(case, &case.writes, own_letters),
                steps(case, &keys, own_letters),
                "joined, then key by key; inverse of the own letters: {}",
                own_letters
            );
        }
        Ok(())
    }

    /// Which keys share a write depends on the speed of the machine, so it
    /// must not change what one undo takes back.
    #[test]
    fn joined_keys_make_the_steps_of_the_single_keys() {
        for case in [
            typed("abc", "", &["d", "e "]),
            typed("", "", &["the ", "qu", "ick"]),
            // "n " can also be read as " n" one letter further on.
            typed("a ", "now", &["i", "n ", "it "]),
        ] {
            check(&case).unwrap_or_else(|e| panic!("{case:?}\n{e}"));
        }
        TestRunner::new(Config {
            cases: 512,
            failure_persistence: None,
            ..Config::default()
        })
        .run(&typing(), |case| check(&case))
        .unwrap_or_else(|e| panic!("{e}"));
    }
    /// Keys of one word, and the letters of another writer that came in
    /// before each key, in front of the caret or behind it.
    fn word_beside_another_writer() -> impl Strategy<Value = (Typed, Vec<(bool, String)>)> {
        let key = ("[a-c1]", (any::<bool>(), "[a-cZ ]{0,3}"));
        (
            "[a-c ]{0,4}",
            "[a-c ]{0,4}",
            prop::collection::vec(key, 1..6),
        )
            .prop_map(|(front, behind, keys)| {
                let (writes, others) = keys.into_iter().unzip();
                let word = Typed {
                    front,
                    behind,
                    writes,
                };
                (word, others)
            })
    }

    #[test]
    fn letters_of_another_writer_do_not_split_a_word() {
        TestRunner::new(Config {
            cases: 512,
            failure_persistence: None,
            ..Config::default()
        })
        .run(&word_beside_another_writer(), |(word, others)| {
            let mut stack = UndoStack::new();
            let (mut front, mut behind) = (word.front, word.behind);
            for (key, (in_front, letters)) in word.writes.iter().zip(others) {
                if in_front {
                    front.push_str(&letters);
                } else {
                    behind.insert_str(0, &letters);
                }
                let before = format!("{front}{behind}");
                front.push_str(key);
                let mut typed = entry(&before, &format!("{front}{behind}"), true);
                // With Loro a typed text is checked by the id of its block.
                typed.precondition = Precondition::default();
                typed.redo_precondition = Precondition::default();
                stack.push(typed);
            }
            prop_assert_eq!(stack.undo_len(), 1);
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{e}"));
    }
}
