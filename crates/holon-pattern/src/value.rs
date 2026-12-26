//! The FRB-shaped dynamic `Value` and its conversions.
//!
//! Lives below `holon-api` so the guard `Pattern` AST (which embeds `Value` in
//! its literals) is reachable from crates that must not depend on `holon-api`.

use std::collections::HashMap;

use holon_lens::QUANTITY_MARKER_KEY;
use holon_lens::QuantityCell;
use serde::Deserialize;
use serde::Serialize;

use crate::kind_envelope;

/// The key carrying [`RemovedTag`] on the wire.
pub const REMOVED_MARKER_KEY: &str = "__holon_removed";

/// Wire shape for [`Value::Removed`].
///
/// `Value` is `#[serde(untagged)]`, so a bare unit variant would go out as JSON
/// `null` and come back as [`Value::Null`] — the two mean opposite things on
/// the write leg (store a null vs. delete the key), and that round-trip would
/// flip one into the other in silence. This tag gives `Removed` a shape only it
/// matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemovedTag;

impl Serialize for RemovedTag {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_entry(REMOVED_MARKER_KEY, &true)?;
        map.end()
    }
}

impl<'de> Deserialize<'de> for RemovedTag {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let map = HashMap::<String, bool>::deserialize(deserializer)?;
        if map.len() == 1 && map.get(REMOVED_MARKER_KEY) == Some(&true) {
            Ok(RemovedTag)
        } else {
            Err(serde::de::Error::custom(
                "not the removal marker: expected exactly {\"__holon_removed\": true}",
            ))
        }
    }
}

/// Value type shaped for flutter_rust_bridge interop. // ALLOW(compatibility):
/// FRB constrains the variant shape
///
/// This type is used in holon-prql-render and re-exported by holon
/// to ensure type consistency across the codebase.
///
/// flutter_rust_bridge:non_opaque
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
/// @c4 code
pub enum Value {
    /// Write-leg intent: DELETE the property this value is filed under.
    ///
    /// Not a value — nothing reads back as `Removed`, and the boundary parser
    /// [`Value::from_json_value`] never produces one, so stored data can never
    /// be re-typed into a removal. Declared FIRST because untagged
    /// deserialization takes the first matching variant and `Object` would
    /// otherwise swallow the marker map.
    Removed(RemovedTag),
    /// A cell of a formatted TEXT column. Declared before `Object` for the
    /// same reason as `Removed`: its wire shape is a one-key map.
    Quantity(QuantityCell),
    String(String),
    Integer(i64),
    Float(#[serde(serialize_with = "serialize_finite_float")] f64),
    Boolean(bool),
    // DateTime variant: stored as RFC3339 string for flutter_rust_bridge
    // interop. // ALLOW(compatibility): FRB doesn't expose chrono::DateTime Use
    // as_datetime() to get the parsed chrono::DateTime
    DateTime(String),
    // Json variant: stored as String for flutter_rust_bridge interop. //
    // ALLOW(compatibility): FRB doesn't expose serde_json::Value Use
    // as_json_value() to get the parsed serde_json::Value
    Json(String),
    Array(Vec<Value>),
    Object(#[serde(deserialize_with = "deserialize_unmarked_object")] HashMap<String, Value>),
    Null,
}

/// A map carrying the quantity marker is a [`Value::Quantity`] or an error,
/// never an object.
fn deserialize_unmarked_object<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<HashMap<String, Value>, D::Error> {
    let map = HashMap::<String, Value>::deserialize(deserializer)?;
    if map.contains_key(QUANTITY_MARKER_KEY) {
        return Err(serde::de::Error::custom(format!(
            "an object carrying \"{QUANTITY_MARKER_KEY}\" must be exactly \
             {{\"{QUANTITY_MARKER_KEY}\": {{\"format\": <name>, \"original\": <text the format reads>}}}}"
        )));
    }
    Ok(map)
}

/// serde_json writes a non-finite `f64` as `null`.
fn serialize_finite_float<S: serde::Serializer>(f: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    if !f.is_finite() {
        return Err(serde::ser::Error::custom(format!(
            "Value::Float {f} is not finite; JSON and SQL have no NaN or infinity"
        )));
    }
    serializer.serialize_f64(*f)
}

impl Value {
    /// Get the serde_json::Value if this is a Json variant
    ///
    /// flutter_rust_bridge:ignore
    pub fn as_json_value(&self) -> Option<serde_json::Value> {
        match self {
            // ALLOW(ok) ALLOW(fallback): malformed Json variant returns None
            // (FRB-shaped string)
            Value::Json(s) => serde_json::from_str(s).ok(),
            _ => None,
        }
    }

    /// The `Json` document in its one spelling: a property bag is a map without
    /// an order, so the keys are sorted.
    ///
    /// flutter_rust_bridge:ignore
    pub fn canonical_json(mut document: serde_json::Value) -> Self {
        document.sort_all_objects();
        Value::Json(document.to_string())
    }

    /// A `Json` document in the spelling that every store reads back; each
    /// other kind as it is.
    ///
    /// flutter_rust_bridge:ignore
    pub fn with_canonical_json(self) -> Result<Self, serde_json::Error> {
        match self {
            Value::Json(text) => Ok(Value::canonical_json(serde_json::from_str(&text)?)),
            other => Ok(other),
        }
    }

    /// Create a Value from a serde_json::Value
    ///
    /// flutter_rust_bridge:ignore
    pub fn from_json_value(v: serde_json::Value) -> Self {
        // Try to convert to a more specific variant first
        match v {
            serde_json::Value::Null => Value::Null,
            serde_json::Value::Bool(b) => Value::Boolean(b),
            serde_json::Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Value::Integer(i)
                } else if n.is_f64() {
                    // `is_f64` rather than `as_f64`: the latter also answers
                    // for an integer too large for `i64`, and rounding one into
                    // an `f64` loses digits silently.
                    Value::Float(n.as_f64().expect("is_f64 just answered"))
                } else {
                    Value::Json(n.to_string())
                }
            }
            serde_json::Value::String(s) => Value::String(s),
            serde_json::Value::Array(arr) => {
                Value::Array(arr.into_iter().map(Value::from_json_value).collect())
            }
            serde_json::Value::Object(obj) => Value::Object(
                obj.into_iter()
                    .map(|(k, v)| (k, Value::from_json_value(v)))
                    .collect(),
            ),
        }
    }

    /// Get string value, returning None if not a string
    ///
    /// flutter_rust_bridge:ignore
    pub fn as_string(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    /// Get string value as owned String, returning None if not a string
    pub fn as_string_owned(&self) -> Option<String> {
        match self {
            Value::String(s) => Some(s.clone()),
            _ => None,
        }
    }

    /// A float is an integer only when it holds exactly that integer.
    pub fn as_i64(&self) -> Option<i64> {
        // `i64::MAX as f64` rounds up to this, so it is out of range itself.
        const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;
        match self {
            Value::Integer(i) => Some(*i),
            Value::Float(f) => {
                let whole = f.fract() == 0.0 && (-TWO_POW_63..TWO_POW_63).contains(f);
                whole.then_some(*f as i64)
            }
            // SQLite TEXT-affinity columns store integers as strings
            // ALLOW(ok): SQLite TEXT-affinity int parse
            Value::String(s) => s.parse::<i64>().ok(),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Float(f) => Some(*f),
            Value::Integer(i) => Some(*i as f64),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Boolean(b) => Some(*b),
            _ => None,
        }
    }

    /// Get datetime value as RFC3339 string
    ///
    /// flutter_rust_bridge:ignore
    pub fn as_datetime_string(&self) -> Option<&str> {
        match self {
            Value::DateTime(s) => Some(s),
            _ => None,
        }
    }

    /// Get datetime value as parsed chrono::DateTime
    ///
    /// flutter_rust_bridge:ignore
    pub fn as_datetime(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        match self {
            Value::DateTime(s) => chrono::DateTime::parse_from_rfc3339(s)
                .ok() // ALLOW(ok): boundary parse
                .map(|dt| dt.with_timezone(&chrono::Utc)),
            _ => None,
        }
    }

    /// Create a Value from a chrono::DateTime
    pub fn from_datetime(dt: chrono::DateTime<chrono::Utc>) -> Self {
        Value::DateTime(dt.to_rfc3339())
    }

    /// Get array value
    ///
    /// flutter_rust_bridge:ignore
    pub fn as_array(&self) -> Option<&Vec<Value>> {
        match self {
            Value::Array(arr) => Some(arr),
            _ => None,
        }
    }

    /// Get object value
    ///
    /// flutter_rust_bridge:ignore
    pub fn as_object(&self) -> Option<&HashMap<String, Value>> {
        match self {
            Value::Object(obj) => Some(obj),
            _ => None,
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// The property-REMOVAL sentinel.
    pub const REMOVED: Value = Value::Removed(RemovedTag);

    /// The dotted key path at which this value carries the reserved removal
    /// marker, at ANY depth — `None` when it is clean.
    ///
    /// Every write leg must call this BEFORE storing a property value. The
    /// stored blob is read back through `Value`'s untagged deserializer (Loro's
    /// `decode_properties_map`, the SQL leg's `Block::try_from`), which mints a
    /// [`Value::Removed`] from the marker's shape wherever it sits. A marker
    /// that reaches storage therefore puts a removal INSTRUCTION into stored
    /// state, breaking the invariant every unfiltered read relies on — that the
    /// store never holds a sentinel — and detonating on the next projection.
    ///
    /// Depth-recursive rather than top-level: the shape is minted at whatever
    /// depth it is found, so a guard that only inspects the root is a guard the
    /// hazard walks around inside a nested object.
    pub fn reserved_marker_path(&self) -> Option<String> {
        self.path_to(&|v| {
            matches!(v, Value::Object(map)
                if map.len() == 1 && map.get(REMOVED_MARKER_KEY) == Some(&Value::Boolean(true)))
        })
        .map(|(path, _)| path)
    }

    /// The dotted key path at which this value wears the kind-envelope marker,
    /// at ANY depth — `None` when it is clean.
    ///
    /// The envelope is how a JSON-only storage leg carries a `DateTime`/`Json`
    /// kind ([`crate::kind_envelope`]), so an AUTHORED object of that shape
    /// would read back as a different kind than it was written. Same hazard as
    /// the removal marker, same closure: refuse it at the write.
    pub fn kind_envelope_path(&self) -> Option<String> {
        self.path_to(&|v| {
            matches!(v, Value::Object(map) if map.contains_key(kind_envelope::KIND_ENVELOPE_KEY))
        })
        .map(|(path, _)| path)
    }

    /// The dotted key path and value of the first value satisfying `offends`,
    /// at any depth. Shared by the write-leg guards so a new one cannot forget
    /// to recurse — a guard that only inspects the root is a guard the hazard
    /// walks around inside a nested object.
    fn path_to(&self, offends: &dyn Fn(&Value) -> bool) -> Option<(String, &Value)> {
        fn walk<'v>(
            v: &'v Value,
            prefix: &str,
            out: &mut Option<(String, &'v Value)>,
            offends: &dyn Fn(&Value) -> bool,
        ) {
            if out.is_some() {
                return;
            }
            if offends(v) {
                *out = Some((prefix.to_string(), v));
                return;
            }
            match v {
                Value::Object(map) => {
                    // Sorted so the reported path is deterministic when more
                    // than one branch offends.
                    let mut keys: Vec<&String> = map.keys().collect();
                    keys.sort();
                    for k in keys {
                        let path = if prefix.is_empty() {
                            k.clone()
                        } else {
                            format!("{prefix}.{k}")
                        };
                        walk(&map[k], &path, out, offends);
                    }
                }
                Value::Array(items) => {
                    for (i, item) in items.iter().enumerate() {
                        walk(item, &format!("{prefix}[{i}]"), out, offends);
                    }
                }
                _ => {}
            }
        }
        let mut out = None;
        walk(self, "", &mut out, offends);
        out
    }

    /// Refuse this value if it carries the reserved removal marker at any
    /// depth, naming the full key path under the property `key`.
    ///
    /// The named refusal is the point: silently re-typing an authored value
    /// into a removal instruction would delete the author's data and report
    /// success. Callers are the WRITE legs, where the author is present.
    pub fn reject_reserved_marker(&self, key: &str) -> Result<(), String> {
        if let Some((path, _)) = self
            .path_to(&|v| matches!(v, Value::Object(map) if map.contains_key(QUANTITY_MARKER_KEY)))
        {
            let full = full_key_path(key, &path);
            return Err(format!(
                "property '{full}' carries the reserved key \"{QUANTITY_MARKER_KEY}\" and cannot \
                 be stored as a value — it would read back as a quantity cell"
            ));
        }
        match self.reserved_marker_path() {
            None => Ok(()),
            Some(path) => {
                let full = full_key_path(key, &path);
                Err(format!(
                    "property '{full}' is the reserved removal marker \
                     {{\"{REMOVED_MARKER_KEY}\": true}} and cannot be stored as a value — it \
                     would read back as a removal instruction"
                ))
            }
        }
    }

    /// Refuse this value if it wears the kind-envelope marker at any depth,
    /// naming the full key path under the property `key`.
    ///
    /// Storing an authored look-alike would make the read either re-type it
    /// into a `DateTime`/`Json` the author never wrote, or — since the read is
    /// strict — fail loudly on data that was legal when it went in. Refusing
    /// here, where the author is present, is what lets the read stay strict.
    pub fn reject_kind_envelope_shape(&self, key: &str) -> Result<(), String> {
        match self.kind_envelope_path() {
            None => Ok(()),
            Some(path) => {
                let full = full_key_path(key, &path);
                Err(format!(
                    "property '{full}' carries the reserved key \
                     '{}' and cannot be stored as a value — it would read back as a kind \
                     envelope rather than the object it is",
                    kind_envelope::KIND_ENVELOPE_KEY
                ))
            }
        }
    }

    /// Refuse this value if it holds a [`Value::Quantity`] at any depth: a
    /// quantity cell is stored only in a column of its format.
    pub fn reject_quantity_cell(&self, key: &str) -> Result<(), String> {
        match self.path_to(&|v| matches!(v, Value::Quantity(_))) {
            None => Ok(()),
            Some((path, Value::Quantity(cell))) => {
                let full = full_key_path(key, &path);
                Err(format!(
                    "'{full}' is not a {} column, so it cannot store the quantity cell {:?}",
                    cell.format().format().name(),
                    cell.original()
                ))
            }
            Some((_, other)) => {
                unreachable!("the predicate matched only quantity cells, got {other:?}")
            }
        }
    }

    /// Refuse this value if it holds a NaN or infinite float at any depth. The
    /// error's path starts at the property `key`.
    pub fn reject_non_finite_float(&self, key: &str) -> Result<(), NotJson> {
        match self.path_to(&|v| matches!(v, Value::Float(f) if !f.is_finite())) {
            None => Ok(()),
            Some((path, &Value::Float(value))) => {
                Err(NotJson::NonFiniteFloat { path, value }.under(key))
            }
            Some((_, other)) => unreachable!("the predicate matched only floats, got {other:?}"),
        }
    }

    /// Is this the write-leg instruction to delete the property?
    pub fn is_removed(&self) -> bool {
        matches!(self, Value::Removed(_))
    }

    /// Create an empty Object (for serde default)
    pub fn default_object() -> Self {
        Value::Object(HashMap::new())
    }

    /// Create an empty Array (for serde default)
    pub fn default_array() -> Self {
        Value::Array(Vec::new())
    }

    pub fn to_display_string(&self) -> String {
        match self {
            Value::String(s) => s.clone(),
            Value::Integer(i) => i.to_string(),
            Value::Float(f) => f.to_string(),
            Value::Boolean(b) => b.to_string(),
            Value::DateTime(dt) => dt.clone(),
            Value::Null => String::new(),
            Value::Json(j) => j.clone(),
            Value::Quantity(cell) => cell.original().to_string(),
            Value::Array(items) => {
                let parts: Vec<String> = items.iter().map(|v| v.to_display_string()).collect();
                parts.join(", ")
            }
            Value::Object(map) => serde_json::to_string(map)
                .unwrap_or_else(|e| format!("<object not displayable: {e}>")),
            // A removal instruction has no rendering: nothing stored is ever
            // `Removed`, so reaching a display path with one means a write-leg
            // sentinel escaped into read state.
            Value::Removed(_) => panic!(
                "to_display_string: Value::REMOVED is a write-leg sentinel, not a displayable value"
            ),
        }
    }

    pub fn to_json_string(&self) -> Result<String, NotJson> {
        Ok(self.clone().try_into_json()?.to_string())
    }

    pub fn from_json_str(s: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(s)
    }
}

impl From<bool> for Value {
    fn from(b: bool) -> Self {
        Value::Boolean(b)
    }
}

impl From<i64> for Value {
    fn from(i: i64) -> Self {
        Value::Integer(i)
    }
}

impl From<i32> for Value {
    fn from(i: i32) -> Self {
        Value::Integer(i as i64)
    }
}

impl From<u32> for Value {
    fn from(u: u32) -> Self {
        Value::Integer(u as i64)
    }
}

impl From<f64> for Value {
    fn from(f: f64) -> Self {
        Value::Float(f)
    }
}

impl From<String> for Value {
    fn from(s: String) -> Self {
        Value::String(s)
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Value::String(s.to_string())
    }
}

impl<T> From<Vec<T>> for Value
where
    T: Into<Value>,
{
    fn from(v: Vec<T>) -> Self {
        Value::Array(v.into_iter().map(|x| x.into()).collect())
    }
}

impl<T> From<Option<T>> for Value
where
    T: Into<Value>,
{
    fn from(opt: Option<T>) -> Self {
        match opt {
            Some(v) => v.into(),
            None => Value::Null,
        }
    }
}

impl From<HashMap<String, Value>> for Value {
    fn from(map: HashMap<String, Value>) -> Self {
        Value::Object(map)
    }
}

impl TryFrom<Value> for bool {
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        match value {
            Value::Boolean(b) => Ok(b),
            Value::Integer(i) => Ok(i != 0),
            _ => Err("Value is not a boolean or integer".into()),
        }
    }
}

impl TryFrom<Value> for i64 {
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        value
            .as_i64()
            .ok_or_else(|| "Value is not an integer".into())
    }
}

impl TryFrom<Value> for i32 {
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        value
            .as_i64()
            .and_then(|i| i.try_into().ok()) // ALLOW(ok): i64→i32 range check
            .ok_or_else(|| "Value is not a valid i32".into())
    }
}

impl TryFrom<Value> for u32 {
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        value
            .as_i64()
            .and_then(|i| i.try_into().ok()) // ALLOW(ok): i64→u32 range check
            .ok_or_else(|| "Value is not a valid u32".into())
    }
}

impl TryFrom<Value> for f64 {
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        value.as_f64().ok_or_else(|| "Value is not a float".into())
    }
}

impl TryFrom<Value> for String {
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        match value {
            Value::String(s) => Ok(s),
            _ => Err("Value is not a string".into()),
        }
    }
}

impl<T> TryFrom<Value> for Option<T>
where
    T: TryFrom<Value, Error = Box<dyn std::error::Error + Send + Sync>>,
{
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        if value.is_null() {
            Ok(None)
        } else {
            T::try_from(value).map(Some)
        }
    }
}

impl<T> TryFrom<Value> for Vec<T>
where
    T: TryFrom<Value, Error = Box<dyn std::error::Error + Send + Sync>>,
{
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        match value {
            Value::Array(arr) => arr.into_iter().map(T::try_from).collect(),
            Value::Json(s) | Value::String(s) => {
                if s.is_empty() {
                    return Ok(Vec::new());
                }
                let json: serde_json::Value = serde_json::from_str(&s).map_err(|e| {
                    format!("Vec<T>::try_from JSON parse failed for {:?}: {}", s, e)
                })?;
                match json {
                    serde_json::Value::Array(arr) => arr
                        .into_iter()
                        .map(|j| T::try_from(Value::from_json_value(j)))
                        .collect(),
                    other => {
                        Err(format!("Vec<T>::try_from expected JSON array, got {:?}", other).into())
                    }
                }
            }
            Value::Null => Ok(Vec::new()),
            other => Err(format!("Vec<T>::try_from cannot convert {:?}", other).into()),
        }
    }
}

impl From<serde_json::Value> for Value {
    fn from(v: serde_json::Value) -> Self {
        Value::from_json_value(v)
    }
}

/// A `Value` that JSON cannot hold. `path` is where it sits: object keys and
/// array indices from the root, empty for the root itself.
#[derive(Debug, Clone, PartialEq)]
pub enum NotJson {
    /// A write-leg removal instruction, not a value. It never becomes JSON
    /// `null`: that is the shape of an explicit null, which would store the
    /// value the sentinel deletes.
    Removal { path: String },
    /// JSON has no NaN or infinity.
    NonFiniteFloat { path: String, value: f64 },
    /// A `Value::Json` whose text does not parse.
    InvalidJson {
        path: String,
        text: String,
        detail: String,
    },
    /// Bytes: neither JSON nor `Value` has a kind for them.
    Blob { path: String, len: usize },
}

impl NotJson {
    /// `value` if it is finite. JSON and SQL have no NaN or infinity.
    pub fn finite(value: f64) -> Result<f64, NotJson> {
        if value.is_finite() {
            Ok(value)
        } else {
            Err(NotJson::NonFiniteFloat {
                path: String::new(),
                value,
            })
        }
    }

    /// The same refusal for a value filed under `key`.
    pub fn under(self, key: &str) -> Self {
        let nest = |path: String| full_key_path(key, &path);
        match self {
            NotJson::Removal { path } => NotJson::Removal { path: nest(path) },
            NotJson::NonFiniteFloat { path, value } => NotJson::NonFiniteFloat {
                path: nest(path),
                value,
            },
            NotJson::InvalidJson { path, text, detail } => NotJson::InvalidJson {
                path: nest(path),
                text,
                detail,
            },
            NotJson::Blob { path, len } => NotJson::Blob {
                path: nest(path),
                len,
            },
        }
    }
}

impl std::fmt::Display for NotJson {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let at = |path: &str| {
            if path.is_empty() {
                "the value".to_string()
            } else {
                format!("'{path}'")
            }
        };
        match self {
            NotJson::Removal { path } => write!(
                f,
                "{} is Value::REMOVED, a write-leg removal instruction, not a value JSON can hold",
                at(path)
            ),
            NotJson::NonFiniteFloat { path, value } => write!(
                f,
                "{} is the non-finite float {value}; JSON and SQL have no NaN or infinity",
                at(path)
            ),
            NotJson::InvalidJson { path, text, detail } => write!(
                f,
                "{} is Value::Json holding text that does not parse as JSON ({detail}): {text:?}",
                at(path)
            ),
            NotJson::Blob { path, len } => {
                write!(f, "{} is a {len}-byte BLOB; no Value holds bytes", at(path))
            }
        }
    }
}

impl std::error::Error for NotJson {}

impl Value {
    /// This value as JSON, refusing what JSON cannot hold anywhere inside it.
    pub fn try_into_json(self) -> Result<serde_json::Value, NotJson> {
        self.json_at(String::new())
    }

    fn json_at(self, path: String) -> Result<serde_json::Value, NotJson> {
        Ok(match self {
            Value::String(s) => serde_json::Value::String(s),
            Value::Integer(i) => serde_json::Value::Number(serde_json::Number::from(i)),
            Value::Float(f) => match serde_json::Number::from_f64(f) {
                Some(n) => serde_json::Value::Number(n),
                None => return Err(NotJson::NonFiniteFloat { path, value: f }),
            },
            Value::Boolean(b) => serde_json::Value::Bool(b),
            Value::DateTime(s) => serde_json::Value::String(s.clone()),
            Value::Quantity(cell) => {
                serde_json::to_value(&cell).expect("a quantity cell serializes as two strings")
            }
            Value::Json(text) => match serde_json::from_str(&text) {
                Ok(json) => json,
                Err(e) => {
                    return Err(NotJson::InvalidJson {
                        path,
                        text,
                        detail: e.to_string(),
                    });
                }
            },
            Value::Array(arr) => serde_json::Value::Array(
                arr.into_iter()
                    .enumerate()
                    .map(|(i, v)| v.json_at(format!("{path}[{i}]")))
                    .collect::<Result<_, _>>()?,
            ),
            Value::Object(obj) => serde_json::Value::Object(
                obj.into_iter()
                    .map(|(k, v)| {
                        let at = if path.is_empty() {
                            k.clone()
                        } else {
                            format!("{path}.{k}")
                        };
                        v.json_at(at).map(|v| (k, v))
                    })
                    .collect::<Result<_, _>>()?,
            ),
            Value::Null => serde_json::Value::Null,
            Value::Removed(_) => return Err(NotJson::Removal { path }),
        })
    }
}

impl From<HashMap<String, String>> for Value {
    fn from(map: HashMap<String, String>) -> Self {
        Value::Object(
            map.into_iter()
                .map(|(k, v)| (k, Value::String(v)))
                .collect(),
        )
    }
}

impl TryFrom<Value> for HashMap<String, String> {
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        match value {
            Value::Object(obj) => obj
                .into_iter()
                .map(|(k, v)| match v {
                    Value::String(s) => Ok((k, s)),
                    _ => Err(format!("Value for key '{}' is not a string", k).into()),
                })
                .collect(),
            Value::Null => Ok(HashMap::new()),
            _ => Err("Value is not an object".into()),
        }
    }
}

// ============================================================================
// Required trait implementations for HashMap<String, Value> to work with Entity
// macro
// ============================================================================

impl TryFrom<Value> for HashMap<String, Value> {
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        match value {
            Value::Object(obj) => Ok(obj),
            Value::Null => Ok(HashMap::new()),
            Value::Json(s) | Value::String(s) => {
                if s.is_empty() {
                    return Ok(HashMap::new());
                }
                let json: serde_json::Value = serde_json::from_str(&s).map_err(|e| {
                    format!(
                        "HashMap<String,Value>::try_from JSON parse failed for {:?}: {}",
                        s, e
                    )
                })?;
                match json {
                    serde_json::Value::Object(obj) => Ok(obj
                        .into_iter()
                        .map(|(k, v)| (k, Value::from_json_value(v)))
                        .collect()),
                    other => Err(format!(
                        "HashMap<String,Value>::try_from expected JSON object, got {:?}",
                        other
                    )
                    .into()),
                }
            }
            other => {
                Err(format!("HashMap<String,Value>::try_from cannot convert {:?}", other).into())
            }
        }
    }
}

/// `path` (as rendered by `path_to`) under the property `key`.
fn full_key_path(key: &str, path: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else if path.starts_with('[') {
        format!("{key}{path}")
    } else {
        format!("{key}.{path}")
    }
}

#[cfg(test)]
mod removal_sentinel_tests {
    use super::*;

    /// The whole reason `Removed` carries a tag instead of being a unit
    /// variant: `Value` is `#[serde(untagged)]`, so a unit `Removed` would go
    /// out as JSON `null`, come back as `Value::Null`, and silently turn a
    /// property DELETE into a stored null. Loro round-trips every property
    /// value through exactly this codec (`encode_property_value` /
    /// `decode_properties_map`), so the flip would be reachable in production.
    #[test]
    fn removed_and_null_survive_a_json_round_trip_as_themselves() {
        for value in [Value::REMOVED, Value::Null] {
            let json = serde_json::to_string(&value).expect("serialize");
            let back: Value = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back, value, "round trip of {value:?} produced {json}");
        }
        assert_eq!(serde_json::to_string(&Value::Null).unwrap(), "null");
        assert_ne!(
            serde_json::to_string(&Value::REMOVED).unwrap(),
            "null",
            "the removal sentinel must not share JSON `null`'s shape"
        );
    }

    /// The boundary parser never mints a sentinel, so no stored shape — not
    /// even one an author wrote to look like the marker — can be read back as
    /// a removal instruction.
    #[test]
    fn the_boundary_parser_never_produces_a_removal_sentinel() {
        let marker: serde_json::Value =
            serde_json::from_str(r#"{"__holon_removed":true}"#).expect("parse");
        assert!(
            !Value::from_json_value(marker).is_removed(),
            "an authored object shaped like the marker must stay an object"
        );
        assert!(!Value::from_json_value(serde_json::Value::Null).is_removed());
        assert!(Value::from_json_value(serde_json::Value::Null).is_null());
    }
}

#[cfg(test)]
mod non_finite_float_tests {
    use super::*;

    #[test]
    fn a_non_finite_float_is_refused_by_its_key_path_and_value() {
        let value = Value::Object(HashMap::from([(
            "xs".to_string(),
            Value::Array(vec![Value::Float(1.5), Value::Float(f64::NAN)]),
        )]));
        let err = value
            .reject_non_finite_float("cfg")
            .unwrap_err()
            .to_string();
        assert!(err.contains("'cfg.xs[1]'"), "{err}");
        assert!(err.contains("NaN"), "{err}");
        assert_eq!(Value::Float(1.5).reject_non_finite_float("k"), Ok(()));
    }

    #[test]
    fn json_refuses_a_non_finite_float_by_its_path_and_value() {
        let value = Value::Object(HashMap::from([(
            "cfg".to_string(),
            Value::Array(vec![Value::Float(1.5), Value::Float(f64::NEG_INFINITY)]),
        )]));
        let err = value
            .try_into_json()
            .expect_err("a non-finite float must be refused, not turned into null");
        let msg = err.to_string();
        assert!(msg.contains("'cfg[1]'"), "{msg}");
        assert!(msg.contains("-inf"), "{msg}");
    }

    #[test]
    fn serde_refuses_a_non_finite_float_by_kind_and_value() {
        for f in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let value = Value::Object(HashMap::from([(
                "cfg".to_string(),
                Value::Array(vec![Value::Float(1.5), Value::Float(f)]),
            )]));
            let to_value = serde_json::to_value(&value);
            let err = to_value
                .as_ref()
                .expect_err("a non-finite float must be refused, not turned into null")
                .to_string();
            assert!(err.contains("Value::Float"), "{err}");
            assert!(err.contains(&f.to_string()), "{err}");
            assert!(serde_json::to_string(&value).is_err());
        }
        assert_eq!(serde_json::to_string(&Value::Float(1.5)).unwrap(), "1.5");
    }

    #[test]
    fn an_object_holding_a_non_finite_float_displays_the_refusal() {
        let value = Value::Object(HashMap::from([("x".to_string(), Value::Float(f64::NAN))]));
        let shown = value.to_display_string();
        assert!(shown.contains("not displayable"), "{shown}");
        assert!(shown.contains("Value::Float NaN"), "{shown}");
    }
}

#[cfg(test)]
mod quantity_cell_tests {
    use super::*;

    const ENVELOPE: &str =
        r#"{"__holon_quantity":{"format":"tsl_count","original":"0,5Kg  +  2 Zehen"}}"#;

    /// The wire form names the format and carries the text; the value is
    /// parsed from the text, so the stored bytes come back unchanged.
    #[test]
    fn a_quantity_cell_round_trips_its_original_bytes() {
        let value: Value = serde_json::from_str(ENVELOPE).expect("deserialize");
        assert_eq!(value.to_display_string(), "0,5Kg  +  2 Zehen");
        assert_eq!(serde_json::to_string(&value).expect("serialize"), ENVELOPE);
        let Value::Quantity(cell) = value else {
            panic!("the envelope reads as a quantity cell: {value:?}")
        };
        assert_eq!(cell.value().expect("has an amount").terms().len(), 2);
    }

    /// A marker map whose text the format cannot read, or that carries more
    /// than `{format, original}`, is no value at all — not an object.
    #[test]
    fn a_forged_quantity_envelope_does_not_deserialize() {
        for forged in [
            r#"{"__holon_quantity":{"format":"cooklang_quantity","original":"200%"}}"#,
            r#"{"__holon_quantity":{"format":"no_such_format","original":"2kg"}}"#,
            r#"{"__holon_quantity":{"format":"tsl_count","original":"2kg","value":[]}}"#,
            r#"{"__holon_quantity":{"format":"tsl_count","original":"2kg"},"x":1}"#,
        ] {
            let read = serde_json::from_str::<Value>(forged);
            assert!(read.is_err(), "{forged} read as {read:?}");
        }
    }

    #[test]
    fn an_authored_quantity_marker_is_refused_at_any_depth() {
        let authored = Value::from_json_value(serde_json::json!({
            "a": {"__holon_quantity": {"format": "tsl_count", "original": "2kg"}}
        }));
        let err = authored
            .reject_reserved_marker("p")
            .expect_err("the quantity marker is engine-only");
        assert!(
            err.contains("'p.a'") && err.contains(QUANTITY_MARKER_KEY),
            "{err}"
        );
    }
}
