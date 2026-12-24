//! The conditions in effect, as a named row source.
//!
//! A [`row_source`](holon_api::row_source) because "what is currently
//! degraded" is state no query produces, and every surface that shows it must
//! read the same set.
//!
//! The columns are the kind-level facts plus the instance's identity. The
//! instance's prose is not a column: a reader renders it with
//! [`ConditionKind::detail`](crate::ConditionKind::detail).

use std::sync::Arc;

use holon_api::Value;
use holon_api::live_data_source::ID_COLUMN;
use holon_api::live_data_source::LiveDataSource;
use holon_api::row_source::NamedSourceDef;
use holon_api::row_source::RowSourceRegistry;
use holon_api::widget_spec::DataRow;

use crate::condition_bus::Condition;
use crate::condition_bus::ConditionBus;
use crate::condition_profile::ConditionPlacement;
use crate::condition_profile::ConditionSeverity;

/// What a row of the `conditions` source carries.
///
/// `subject` is filterable so a provider row can show its own conditions
/// beside it. The mirror keys on
/// subject first, so a filtered view reads one contiguous run of the holder.
pub const CONDITIONS: NamedSourceDef = NamedSourceDef {
    name: "conditions",
    columns: &[
        ID_COLUMN,
        "subject",
        "kind",
        "severity",
        "label",
        "placement",
    ],
};

/// The `conditions` source over `bus`.
pub fn conditions_source(bus: &ConditionBus) -> Arc<LiveDataSource<Condition>> {
    LiveDataSource::new(
        CONDITIONS,
        bus.conditions(),
        Arc::new(|_: &str, condition: &Condition| condition_row(condition)),
    )
}

/// The named row sources a session declares over its bus.
pub fn session_row_sources(bus: &ConditionBus) -> Arc<RowSourceRegistry> {
    let mut registry = RowSourceRegistry::new();
    registry
        .register(conditions_source(bus))
        .expect("the first registration on a fresh registry cannot collide");
    Arc::new(registry)
}

/// The bus's mirror key is deliberately not the row's id: it joins subject and
/// kind with a control character so the key order groups a subject's
/// conditions, and that shape forms no URI. The id is minted from the same two
/// parts through [`EntityUri::condition`], which the render binding can
/// classify.
fn condition_row(condition: &Condition) -> DataRow {
    let profile = condition.reason.profile();
    DataRow::from([
        (
            ID_COLUMN.to_string(),
            Value::String(
                holon_api::EntityUri::condition(
                    &condition.subject,
                    condition.reason.condition_kind(),
                )
                .to_string(),
            ),
        ),
        (
            "subject".to_string(),
            Value::String(condition.subject.clone()),
        ),
        (
            "kind".to_string(),
            Value::String(condition.reason.condition_kind().to_string()),
        ),
        (
            "severity".to_string(),
            Value::String(severity_name(profile.severity()).to_string()),
        ),
        (
            "label".to_string(),
            Value::String(profile.label().to_string()),
        ),
        (
            "placement".to_string(),
            Value::String(placement_name(profile.placement()).to_string()),
        ),
    ])
}

/// The severity as a template reads it. Lower-case and stable: a render spec
/// matches on this string, so it is part of the contract, not a `Debug` render.
pub const fn severity_name(severity: ConditionSeverity) -> &'static str {
    match severity {
        ConditionSeverity::Info => "info",
        ConditionSeverity::Warning => "warning",
        ConditionSeverity::Error => "error",
    }
}

/// The declared placement as a template reads it. Same contract as
/// [`severity_name`].
pub const fn placement_name(placement: ConditionPlacement) -> &'static str {
    match placement {
        ConditionPlacement::Toast => "toast",
        ConditionPlacement::Banner => "banner",
        ConditionPlacement::Modal => "modal",
        ConditionPlacement::Section(_) => "section",
        ConditionPlacement::Row => "row",
    }
}

#[cfg(test)]
mod tests;
