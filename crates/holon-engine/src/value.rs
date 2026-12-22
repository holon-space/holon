use serde::Deserialize;
use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Value {
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    Null,
}

impl Value {
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Float(f) => Some(*f),
            Value::Int(i) => Some(*i as f64),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn to_rhai_dynamic(&self) -> rhai::Dynamic {
        match self {
            Value::Float(f) => rhai::Dynamic::from(*f),
            Value::Int(i) => rhai::Dynamic::from(*i),
            Value::String(s) => rhai::Dynamic::from(s.clone()),
            Value::Bool(b) => rhai::Dynamic::from(*b),
            Value::Null => rhai::Dynamic::UNIT,
        }
    }
}

impl std::fmt::Display for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Value::Float(v) => write!(f, "{v}"),
            Value::Int(v) => write!(f, "{v}"),
            Value::String(v) => write!(f, "{v}"),
            Value::Bool(v) => write!(f, "{v}"),
            Value::Null => write!(f, "null"),
        }
    }
}

impl Value {
    /// Refuses non-finite floats: they have no faithful YAML/JSON form.
    pub fn try_from_dynamic(d: rhai::Dynamic) -> Result<Self, String> {
        if d.is_unit() {
            Ok(Value::Null)
        } else if let Ok(b) = d.as_bool() {
            Ok(Value::Bool(b))
        } else if let Ok(i) = d.as_int() {
            Ok(Value::Int(i))
        } else if let Ok(f) = d.as_float() {
            if f.is_finite() {
                Ok(Value::Float(f))
            } else {
                Err(format!("non-finite float {f}"))
            }
        } else {
            d.into_string()
                .map(Value::String)
                .map_err(|type_name| format!("unsupported Rhai type {type_name}"))
        }
    }
}

/// Ten years of 365 days. A longer step is a data-entry error.
pub const MAX_DURATION_MINUTES: i64 = 10 * 365 * 24 * 60;

/// How long a transition takes: whole minutes in 1..=[`MAX_DURATION_MINUTES`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "f64", into = "f64")]
pub struct DurationMinutes(i64);

impl TryFrom<i64> for DurationMinutes {
    type Error = String;

    fn try_from(minutes: i64) -> Result<Self, String> {
        if (1..=MAX_DURATION_MINUTES).contains(&minutes) {
            Ok(Self(minutes))
        } else {
            Err(format!(
                "duration {minutes} is out of range (expected 1..={MAX_DURATION_MINUTES} minutes)"
            ))
        }
    }
}

impl TryFrom<f64> for DurationMinutes {
    type Error = String;

    fn try_from(minutes: f64) -> Result<Self, String> {
        let in_range = (1.0..=MAX_DURATION_MINUTES as f64).contains(&minutes);
        if in_range && minutes.fract() == 0.0 {
            Ok(Self(minutes as i64))
        } else {
            Err(format!(
                "duration {minutes} is out of range (expected whole minutes in \
                 1..={MAX_DURATION_MINUTES})"
            ))
        }
    }
}

impl From<DurationMinutes> for i64 {
    fn from(duration: DurationMinutes) -> i64 {
        duration.0
    }
}

impl From<DurationMinutes> for f64 {
    fn from(duration: DurationMinutes) -> f64 {
        duration.0 as f64
    }
}

impl std::fmt::Display for DurationMinutes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
