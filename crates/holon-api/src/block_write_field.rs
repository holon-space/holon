//! Closed intent vocabulary for block field writes ("parse, don't validate").
//!
//! Model.md invariant 16: **intent never writes a private field**. `parent_id`
//! and `sort_key` belong to the placement authority, which keeps the tree
//! acyclic and each sibling set ordered.
//!
//! Model.md invariant 3: **intent never carries an order key**. Fractional
//! order keys (`sort_key`) are minted exclusively by the ordering authority
//! (`OrderKeyMinting` / `BlockOrdering::place`); a frontend or MCP client
//! expresses a move positionally (`move_block { id, parent_id,
//! after_block_id }`), never by shipping a key value.
//!
//! [`BlockWriteField`] is the parsed form of the `field` parameter of a
//! `set_field` *intent* (frontend dispatch, MCP `execute_operation`). It is a
//! closed enum with **no private-field variant**, **no order-key variant** and
//! **no whole-bag variant**: after parsing, none is representable, not merely
//! discarded. Parsing happens once at the intent boundary
//! (`OperationDispatcher::execute_operation`,
//! `LoroBlockOperations::execute_operation`); a disallowed field is a loud
//! `Err`, never a silent drop.
//!
//! Scope: this vocabulary types **intent**, not the internal storage seam.
//! The ordering authority and the outbound Loro→SQL projector write
//! storage-internal fields (`sort_key`, `depth`, `_expected_*` watermarks)
//! through their own sanctioned paths (`CrudOperations::set_field` /
//! `SqlOperationProvider` direct calls), which deliberately do not pass
//! through this parse.

use std::fmt;

use holon_pattern::schema::FieldIntent;

/// A block field that a `set_field` **intent** is allowed to write.
///
/// The named variants are the `FieldIntent::Writable` fields of
/// `holon_pattern::schema::BLOCK`; the lock that keeps the two from drifting is
/// `intent_writable_fields_are_all_arc_places` in
/// `holon-api/tests/descriptor_arcs_roundtrip.rs`.
///
/// Deliberately excludes:
/// - `parent_id` / `sort_key` — private fields; only their owner op writes them
///   ([`BlockWriteFieldError::Private`], Model.md invariant 16).
/// - `after_block_id` — a positional anchor (Model.md invariant 3).
/// - `id`, `depth`, `created_at`, `updated_at`, `_change_origin`, `_expected_*`
///   — storage bookkeeping / derived fields; written by the storage layer
///   itself, never by intent.
/// - `properties` — the engine-owned overflow bag; an intent writes its KEYS
///   one at a time, never the bag itself ([`BlockWriteFieldError::WholeBag`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockWriteField {
    Content,
    ContentType,
    SourceLanguage,
    SourceName,
    Marks,
    Collapsed,
    WidgetOnly,
    BlockType,
    Tags,
    TaskState,
    /// Any other user-defined property (e.g. `DEADLINE`, `PRIORITY`,
    /// `status`). The key is validated at construction: reserved and
    /// order-key names cannot be smuggled in through this variant.
    Property(PropertyKey),
}

/// A validated user-property key. The inner string is private: the only way
/// to obtain one is [`BlockWriteField::parse`], which rejects order keys and
/// storage-internal names — so holding a `PropertyKey` is proof the name is
/// a legal intent-writable property.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropertyKey(String);

impl PropertyKey {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Why a raw field name was rejected at the intent boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockWriteFieldError {
    /// The field is private: only `route`, its owner, writes it.
    Private { field: String, route: &'static str },
    /// The field is an order key. Order is owned by the ordering authority;
    /// intent must express a move positionally (`move_block` with an
    /// `after_block_id` anchor), never carry a key value.
    OrderKey(String),
    /// The field is storage bookkeeping or derived state, written by the
    /// storage layer itself, never by intent.
    StorageInternal(String),
    /// The `field` named the engine-owned overflow bag itself, not one of its
    /// keys.
    WholeBag(String),
    /// Empty field name.
    Empty,
}

impl fmt::Display for BlockWriteFieldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BlockWriteFieldError::Private { field, route } => write!(
                f,
                "'{field}' is a private field: a generic write (set_field, update) cannot keep \
                 the invariant it shares with other rows, so only its owner writes it. Use \
                 {route}."
            ),
            BlockWriteFieldError::OrderKey(field) => write!(
                f,
                "set_field(\"{field}\") rejected: intent must never carry an order key (Model.md \
                 invariant 3). Order keys are minted by the ordering authority; express the move \
                 positionally via move_block {{ id, parent_id, after_block_id }}."
            ),
            BlockWriteFieldError::StorageInternal(field) => write!(
                f,
                "set_field(\"{field}\") rejected: '{field}' is storage bookkeeping / derived \
                 state, written by the storage layer itself, never by intent."
            ),
            BlockWriteFieldError::WholeBag(field) => write!(
                f,
                "set_field(\"{field}\") rejected: the 'field' parameter names '{field}', the \
                 engine-owned property BAG. A whole-bag write hands its values over as ONE \
                 serialized string, so no per-property kind travels with it: the write replaces \
                 the bag and leaves its kinds describing values it no longer holds, and a \
                 DateTime or Json property written this way reads back as a String / Object. \
                 Write the properties ONE at a time instead — set_field {{ id, field: \
                 \"<property key>\", value: <the value> }} records that property's kind in the \
                 same statement; write one such op per property."
            ),
            BlockWriteFieldError::Empty => {
                write!(f, "set_field(\"\") rejected: empty field name")
            }
        }
    }
}

impl std::error::Error for BlockWriteFieldError {}

/// Refuse `raw` when only a structural op may write it: a private field
/// (invariant 16) or an order key (invariant 3). Every other name passes.
///
/// This is the part of [`BlockWriteField::parse`] that holds for a `set_field`
/// on ANY entity, so author-supplied field names (profile widgets) are checked
/// with it before they reach an intent.
pub fn refuse_structural_field(raw: &str) -> Result<(), BlockWriteFieldError> {
    match holon_pattern::schema::BLOCK.field(raw).map(|f| f.intent) {
        Some(FieldIntent::Private(private)) => Err(BlockWriteFieldError::Private {
            field: raw.to_string(),
            route: private.route,
        }),
        Some(FieldIntent::OrderKey) => Err(BlockWriteFieldError::OrderKey(raw.to_string())),
        _ => Ok(()),
    }
}

impl BlockWriteField {
    /// Parse a raw `set_field` field name into the closed intent vocabulary.
    ///
    /// Returns `Err` (fail-loud) for order keys and storage-internal fields;
    /// unknown names parse as [`BlockWriteField::Property`].
    pub fn parse(raw: &str) -> Result<Self, BlockWriteFieldError> {
        if raw.is_empty() {
            return Err(BlockWriteFieldError::Empty);
        }
        if raw.starts_with("_expected_") {
            return Err(BlockWriteFieldError::StorageInternal(raw.to_string()));
        }
        refuse_structural_field(raw)?;
        // The refusals are read off the ONE schema declaration
        // (`holon_pattern::schema::BLOCK`), so a field's intent classification
        // lives beside its storage and cannot drift from it.
        match holon_pattern::schema::BLOCK.field(raw).map(|f| f.intent) {
            Some(FieldIntent::StorageInternal) => {
                return Err(BlockWriteFieldError::StorageInternal(raw.to_string()));
            }
            Some(FieldIntent::EngineOwnedBag) => {
                return Err(BlockWriteFieldError::WholeBag(raw.to_string()));
            }
            _ => {}
        }
        match raw {
            "content" => Ok(Self::Content),
            "content_type" => Ok(Self::ContentType),
            "source_language" => Ok(Self::SourceLanguage),
            "source_name" => Ok(Self::SourceName),
            "marks" => Ok(Self::Marks),
            "collapsed" => Ok(Self::Collapsed),
            "widget_only" => Ok(Self::WidgetOnly),
            "block_type" => Ok(Self::BlockType),
            "tags" => Ok(Self::Tags),
            "task_state" => Ok(Self::TaskState),
            // An operation-control key that slipped past the specific arms
            // above (`_order_rekeys`, `_routing_*`) is an INSTRUCTION to the
            // writer, never a property. Accepted as a `Property`, a
            // `set_field(field="_order_rekeys", value=<object>)` would smuggle
            // the control key into the `properties` column in VALUE position,
            // where the key-position filter cannot see it and the Loro→SQL
            // projection later re-injects it as a live params key. Refuse it
            // here, at the same boundary that already refuses `sort_key`.
            other if crate::entity::is_operation_control_param(other) => {
                Err(BlockWriteFieldError::StorageInternal(other.to_string()))
            }
            other => Ok(Self::Property(PropertyKey(other.to_string()))),
        }
    }

    /// The raw field name this variant writes.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Content => "content",
            Self::ContentType => "content_type",
            Self::SourceLanguage => "source_language",
            Self::SourceName => "source_name",
            Self::Marks => "marks",
            Self::Collapsed => "collapsed",
            Self::WidgetOnly => "widget_only",
            Self::BlockType => "block_type",
            Self::Tags => "tags",
            Self::TaskState => "task_state",
            Self::Property(key) => key.as_str(),
        }
    }
}

impl BlockWriteField {
    /// The fields whose value this vocabulary parses ([`Self::parse_value`]);
    /// every other field's value passes through as written.
    pub const TYPED: [Self; 3] = [Self::BlockType, Self::Collapsed, Self::WidgetOnly];

    /// The value `block` holds in the [`Self::TYPED`] field named `field`, in
    /// the form [`Self::parse_value`] gives; `None` for every other field.
    pub fn typed_value(field: &str, block: &crate::Block) -> Option<crate::Value> {
        match field {
            "collapsed" => Some(block.collapsed.into()),
            "widget_only" => Some(block.widget_only.into()),
            "block_type" => Some(block.block_type.clone().into()),
            _ => None,
        }
    }

    /// Parse the value an intent writes into this field into its canonical
    /// stored form, refusing one the field's type cannot hold.
    pub fn parse_value(&self, value: crate::Value) -> Result<crate::Value, String> {
        use crate::Value;
        let refuse = |why: String| {
            let shown = match &value {
                Value::String(s) => format!("{s:?}"),
                other => format!("{other:?}"),
            };
            Err(format!("{self} value {shown}: {why}"))
        };
        match self {
            Self::BlockType => match &value {
                Value::Null => Ok(Value::Null),
                _ => match crate::EntityName::try_from(value.clone()) {
                    Ok(name) if name.as_str() == crate::block::LEGACY_UNTYPED_BLOCK_TYPE => refuse(
                        "an untyped block was stored that way, so it reads as no entity; \
                             write null to clear block_type"
                            .to_string(),
                    ),
                    Ok(name) => Ok(Value::from(name)),
                    Err(e) => refuse(e.to_string()),
                },
            },
            Self::Collapsed | Self::WidgetOnly => match &value {
                Value::Boolean(b) => Ok(Value::Boolean(*b)),
                Value::Integer(0) => Ok(Value::Boolean(false)),
                Value::Integer(1) => Ok(Value::Boolean(true)),
                _ => refuse("must be a boolean (or the integer 0 or 1)".to_string()),
            },
            _ => Ok(value),
        }
    }
}

impl fmt::Display for BlockWriteField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests;
