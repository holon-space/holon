//! A credential an operation takes as a parameter.

use std::fmt;

use serde::Serialize;
use serde::Serializer;

use crate::FromParam;
use crate::ParamEntry;
use crate::ParamEntryKind;
use crate::ParamRole;
use crate::TypeHint;
use crate::Value;

/// What every sink shows in place of a [`Secret`].
pub const REDACTED: &str = "<redacted>";

/// An operation parameter that is a credential: an invite, a ticket, a token.
///
/// `Debug`, `Display` and `Serialize` show [`REDACTED`]; only
/// [`Secret::expose`] reads the value. As a parameter type it marks its
/// descriptor parameter
/// [`OperationParam::secret`](crate::OperationParam::secret), and the operation
/// log stores [`REDACTED`] in its place.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret<T>(T);

impl<T> Secret<T> {
    pub fn new(value: T) -> Self {
        Self(value)
    }

    pub fn expose(&self) -> &T {
        &self.0
    }
}

impl<T> fmt::Debug for Secret<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Secret({REDACTED})")
    }
}

impl<T> fmt::Display for Secret<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

impl<T> Serialize for Secret<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(REDACTED)
    }
}

impl ParamEntry for Secret<String> {
    fn entry() -> ParamEntryKind {
        ParamEntryKind::Text
    }
    fn role() -> ParamRole {
        ParamRole::Ask
    }
    fn type_hint(_: &str) -> TypeHint {
        TypeHint::String
    }
    fn secret() -> bool {
        true
    }
}

/// The refusal names the parameter, never the value.
impl FromParam for Secret<String> {
    fn from_param(name: &str, value: &Value) -> Result<Self, String> {
        match value {
            Value::String(text) => Ok(Self(text.clone())),
            _ => Err(format!("parameter '{name}': a secret must be text")),
        }
    }
}

/// The wire form an operation constructor dispatches: the value itself.
impl From<Secret<String>> for Value {
    fn from(secret: Secret<String>) -> Self {
        Value::String(secret.0)
    }
}
