//! The generic remote-list reconciler: `(local rows, one complete snapshot)`
//! into intents.
//!
//! Holon is a peer here, never the master. Where the peer issues no row id,
//! identity is whatever content the sidecar's `key` expression names, and
//! absence inside a COMPLETE fetch is the only deletion signal there is. Both
//! consequences are the same for every list; what differs between two peers is
//! declared, not written.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use anyhow::Context as _;
use anyhow::Result;
use chrono::DateTime;
use chrono::FixedOffset;
use holon_api::Value;

use crate::snapshot::ListSnapshot;
use crate::snapshot::LocalRow;
use crate::snapshot::RemoteRow;
use crate::snapshot::json_of;
use crate::snapshot::key_of_local;
use crate::spec::CompiledListSync;
use crate::spec::RowKey;

/// A change to apply to the local mirror rows.
#[derive(Debug, Clone, PartialEq)]
pub enum LocalIntent {
    Insert {
        id: String,
        columns: BTreeMap<String, Value>,
    },
    /// The peer's value for a column of a row we already hold.
    SetColumn {
        id: String,
        column: String,
        value: Value,
    },
    /// Move the watermark forward for a row this snapshot still carried.
    TouchWatermark { id: String, at: String },
    /// The key is gone from a complete snapshot: an authoritative deletion.
    Delete { id: String },
    /// A tombstoned row can go: the peer no longer carries its key, or the
    /// tombstone expired and an `Insert` of the same id follows.
    ReapTombstone { id: String },
}

/// A change the peer needs, delivered as one command of a commit batch.
#[derive(Debug, Clone, PartialEq)]
pub enum PushIntent {
    Add {
        key: RowKey,
        row: LocalRow,
    },
    /// Holon changed a merge column since the peer last served it. `row` is the
    /// row as this round leaves it; `remote` is the peer's record, for a
    /// mapping whose command depends on the peer's own state.
    Update {
        key: RowKey,
        row: LocalRow,
        remote: RemoteRow,
    },
    /// The local row travels with the key: a peer's `request` mapping is what
    /// decides how much of it the removal command needs, and a key alone leaves
    /// it nothing to name the record with.
    Remove {
        key: RowKey,
        row: LocalRow,
        remote: RemoteRow,
    },
}

/// What one reconciliation decided.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReconcileOutcome {
    pub local: Vec<LocalIntent>,
    pub push: Vec<PushIntent>,
    /// Holon's edits the peer's own edit of the same cell overwrote, by name.
    pub overwritten: Vec<String>,
    /// Holon's additions not sent because the peer would match them to an item
    /// it already holds under another key, by name.
    pub withheld: Vec<String>,
}

/// Turns `(local rows, one complete remote snapshot)` into intents, under the
/// identity and the merge policy its connection declared.
#[derive(Debug)]
pub struct RemoteListReconciler {
    compiled: std::sync::Arc<CompiledListSync>,
}

impl RemoteListReconciler {
    pub fn new(compiled: std::sync::Arc<CompiledListSync>) -> Self {
        Self { compiled }
    }

    pub fn compiled(&self) -> &CompiledListSync {
        &self.compiled
    }

    pub fn reconcile(
        &self,
        local: &[LocalRow],
        snapshot: &ListSnapshot,
    ) -> Result<ReconcileOutcome> {
        let spec = self.compiled.spec();
        let tombstone_column = self.compiled.tombstone_column();
        let fetched_at = parse_timestamp(snapshot.fetched_at(), "the snapshot's fetch time")?;

        let mut by_key: BTreeMap<RowKey, &LocalRow> = BTreeMap::new();
        for row in local {
            let key = key_of_local(&self.compiled, row)?;
            if let Some(existing) = by_key.insert(key.clone(), row) {
                anyhow::bail!(
                    "the local rows '{}' and '{}' share the key {key}; that key is the row \
                     identity, so a duplicate means the table was written past the reconciler",
                    existing.id,
                    row.id
                );
            }
        }

        let mut outcome = ReconcileOutcome::default();
        let mut held_by_match: BTreeMap<String, String> = BTreeMap::new();
        for (_, remote) in snapshot.rows() {
            let row = json_of(&remote.columns)?;
            if let Some(matched) = self.compiled.peer_match_of(&row)? {
                held_by_match.insert(matched.to_string(), self.compiled.display_name_of(&row)?);
            }
        }
        let mut seen: BTreeSet<RowKey> = BTreeSet::new();
        for (key, remote) in snapshot.rows() {
            seen.insert(key.clone());
            match by_key.get(key) {
                None => outcome.local.push(LocalIntent::Insert {
                    id: remote.id.clone(),
                    columns: mirrored_columns(&self.compiled, remote, snapshot.fetched_at())?,
                }),
                Some(row) => match row.timestamp(tombstone_column)? {
                    // A live tombstone means WE deleted it and the peer has not
                    // been told yet; the pull must not undo our own delete.
                    Some(deleted_at)
                        if !self.expired(
                            parse_timestamp(deleted_at, "a local tombstone")?,
                            fetched_at,
                        ) =>
                    {
                        outcome.push.push(PushIntent::Remove {
                            key: key.clone(),
                            row: (*row).clone(),
                            remote: remote.clone(),
                        });
                    }
                    // An expired tombstone has outlived its purpose; the peer
                    // still lists the row, so it comes back on the local id.
                    // The store refuses a create on an id it holds: the old row
                    // goes first.
                    Some(_) => {
                        outcome
                            .local
                            .push(LocalIntent::ReapTombstone { id: row.id.clone() });
                        outcome.local.push(LocalIntent::Insert {
                            id: row.id.clone(),
                            columns: mirrored_columns(
                                &self.compiled,
                                remote,
                                snapshot.fetched_at(),
                            )?,
                        });
                    }
                    None => {
                        let base = base_of(&self.compiled, row)?;
                        let named = || self.compiled.display_name_of(&json_of(&remote.columns)?);
                        let mut resolved = (*row).clone();
                        let mut edited = false;
                        for column in &spec.merge_columns {
                            let incoming =
                                remote.columns.get(column).cloned().unwrap_or(Value::Null);
                            let mine = row.column(column);
                            if same_value(mine, &incoming) {
                                continue;
                            }
                            let base_value = served_before(base.as_ref(), column);
                            match base_value {
                                Some(base_value) if same_value(Some(&base_value), &incoming) => {
                                    edited = true;
                                    continue;
                                }
                                Some(base_value) if same_value(mine, &base_value) => {}
                                Some(base_value) => outcome.overwritten.push(format!(
                                    "`{column}` of {}: Holon's {} and the peer's {} both \
                                     changed {}; the peer's value is kept",
                                    named()?,
                                    shown(mine.unwrap_or(&Value::Null))?,
                                    shown(&incoming)?,
                                    shown(&base_value)?
                                )),
                                None => outcome.overwritten.push(format!(
                                    "`{column}` of {}: Holon's {} differs from the peer's {} \
                                     and no value the peer served before is recorded; the peer's \
                                     value is kept",
                                    named()?,
                                    shown(mine.unwrap_or(&Value::Null))?,
                                    shown(&incoming)?
                                )),
                            }
                            resolved.columns.insert(column.clone(), incoming.clone());
                            outcome.local.push(LocalIntent::SetColumn {
                                id: row.id.clone(),
                                column: column.clone(),
                                value: incoming,
                            });
                        }
                        for column in &spec.latch_columns {
                            let set = truthy(
                                remote.columns.get(column),
                                column,
                                &format!("the peer's row {}", remote.id),
                            )?;
                            let held =
                                truthy(row.column(column), column, &format!("row {}", row.id))?;
                            let unset_by_peer = truthy(
                                served_before(base.as_ref(), column).as_ref(),
                                column,
                                &format!("the merge base of row {}", row.id),
                            )?;
                            let value = match (set, held) {
                                (true, false) => Value::Integer(1),
                                (false, true) if unset_by_peer => Value::Integer(0),
                                _ => continue,
                            };
                            resolved.columns.insert(column.clone(), value.clone());
                            outcome.local.push(LocalIntent::SetColumn {
                                id: row.id.clone(),
                                column: column.clone(),
                                value,
                            });
                        }
                        let served = base_value_of(&self.compiled, remote)?;
                        if base.map(serde_json::Value::Object).as_ref() != Some(&served) {
                            outcome.local.push(LocalIntent::SetColumn {
                                id: row.id.clone(),
                                column: spec.base_column.clone(),
                                value: Value::String(served.to_string()),
                            });
                        }
                        if edited {
                            outcome.push.push(PushIntent::Update {
                                key: key.clone(),
                                row: resolved,
                                remote: remote.clone(),
                            });
                        }
                        outcome.local.push(LocalIntent::TouchWatermark {
                            id: row.id.clone(),
                            at: snapshot.fetched_at().to_string(),
                        });
                    }
                },
            }
        }

        for (key, row) in &by_key {
            if seen.contains(key) {
                continue;
            }
            let tombstoned = row.timestamp(tombstone_column)?.is_some();
            let ever_seen = row.timestamp(&spec.watermark_column)?.is_some();
            match (tombstoned, ever_seen) {
                (true, _) => outcome
                    .local
                    .push(LocalIntent::ReapTombstone { id: row.id.clone() }),
                // The peer has carried this row before and no longer does.
                // Inside a COMPLETE snapshot that is the deletion signal.
                (false, true) => outcome
                    .local
                    .push(LocalIntent::Delete { id: row.id.clone() }),
                // Never sent by the peer, so its absence says nothing about it.
                (false, false) => {
                    let json = json_of(&row.columns)?;
                    let name = self.compiled.display_name_of(&json)?;
                    match self.compiled.peer_match_of(&json)? {
                        Some(matched) => match held_by_match.get(&matched.to_string()) {
                            Some(holder) => outcome.withheld.push(format!(
                                "{name} is not sent: the peer matches an addition by {matched} \
                                 and already holds {holder} under it"
                            )),
                            None => {
                                held_by_match.insert(matched.to_string(), name);
                                outcome.push.push(PushIntent::Add {
                                    key: key.clone(),
                                    row: (*row).clone(),
                                });
                            }
                        },
                        None => outcome.push.push(PushIntent::Add {
                            key: key.clone(),
                            row: (*row).clone(),
                        }),
                    }
                }
            }
        }

        Ok(outcome)
    }

    fn expired(&self, deleted_at: DateTime<FixedOffset>, now: DateTime<FixedOffset>) -> bool {
        now - deleted_at > self.compiled.tombstone_window()
    }
}

/// The remote row as it is written locally: the peer's columns the declared
/// type actually has, plus the watermark this fetch licenses and an empty
/// tombstone.
fn mirrored_columns(
    compiled: &CompiledListSync,
    remote: &RemoteRow,
    fetched_at: &str,
) -> Result<BTreeMap<String, Value>> {
    let mut columns: BTreeMap<String, Value> = remote
        .columns
        .iter()
        .filter(|(name, _)| compiled.declares_column(name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    columns.insert(
        compiled.spec().watermark_column.clone(),
        Value::String(fetched_at.to_string()),
    );
    columns.insert(compiled.tombstone_column().to_string(), Value::Null);
    columns.insert(
        compiled.spec().base_column.clone(),
        Value::String(base_value_of(compiled, remote)?.to_string()),
    );
    Ok(columns)
}

/// The merge base a pull of `remote` records: the peer's value of every merge
/// and latch column.
fn base_value_of(compiled: &CompiledListSync, remote: &RemoteRow) -> Result<serde_json::Value> {
    let spec = compiled.spec();
    let served: BTreeMap<String, Value> = spec
        .merge_columns
        .iter()
        .chain(&spec.latch_columns)
        .map(|column| {
            let value = remote.columns.get(column).cloned().unwrap_or(Value::Null);
            (column.clone(), value)
        })
        .collect();
    json_of(&served)
}

/// The merge base a row holds, `None` where no pull has recorded one yet.
fn base_of(
    compiled: &CompiledListSync,
    row: &LocalRow,
) -> Result<Option<serde_json::Map<String, serde_json::Value>>> {
    let column = &compiled.spec().base_column;
    match row.column(column) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => match serde_json::from_str(text) {
            Ok(serde_json::Value::Object(base)) => Ok(Some(base)),
            other => anyhow::bail!(
                "the merge base `{column}` of '{}' is not a JSON object ({other:?}): '{text}'",
                row.id
            ),
        },
        Some(other) => anyhow::bail!(
            "the merge base `{column}` of '{}' is not text: {other:?}",
            row.id
        ),
    }
}

/// What the peer served for `column` when the base was recorded, `None` where
/// no base is. A base recorded before the column was tracked reads as null.
fn served_before(
    base: Option<&serde_json::Map<String, serde_json::Value>>,
    column: &str,
) -> Option<Value> {
    base.map(|base| {
        Value::from_json_value(base.get(column).cloned().unwrap_or(serde_json::Value::Null))
    })
}

/// A value as a person reads it in a disclosure: its JSON spelling.
fn shown(value: &Value) -> Result<String> {
    Ok(serde_json::to_value(value)
        .context("rendering a merge value for a disclosure")?
        .to_string())
}

/// Whether a local column and the peer's value for it say the same thing.
///
/// The peer's JSON writes a count as an integer and the declared `REAL` column
/// reads back as a float, so both spellings of one number compare equal.
/// Without that, every round would rewrite the column and only its watermark
/// would look changed. A flag is stored as `INTEGER` and a mapping may serve it
/// as a boolean, so `1` and `true` compare equal too.
fn same_value(local: Option<&Value>, incoming: &Value) -> bool {
    match (local, incoming) {
        (Some(Value::Integer(a)), Value::Boolean(b)) => *a == i64::from(*b),
        (Some(Value::Boolean(a)), Value::Integer(b)) => i64::from(*a) == *b,
        (Some(Value::Integer(a)), Value::Float(b)) => (*a as f64) == *b,
        (Some(Value::Float(a)), Value::Integer(b)) => *a == (*b as f64),
        (None, Value::Null) => true,
        (Some(a), b) => a == b,
        (None, _) => false,
    }
}

/// Whether a latch column is set. A latch is stored as `INTEGER` and arrives
/// from a mapping as either a boolean or a number, so those spellings of "on"
/// and "off" count, as does an empty cell for "off". Any other spelling is an
/// error naming where it was read: text such as `"1"` read as "off" would drop
/// the peer's set.
fn truthy(value: Option<&Value>, column: &str, whose: &str) -> Result<bool> {
    match value {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Boolean(b)) => Ok(*b),
        Some(Value::Integer(n)) => Ok(*n != 0),
        Some(Value::Float(f)) => Ok(*f != 0.0),
        Some(other) => anyhow::bail!(
            "the latch `{column}` of {whose} is {other:?}, which is neither a boolean nor a \
             number; the peer's mapping must serve a typed latch"
        ),
    }
}

fn parse_timestamp(raw: &str, what: &str) -> Result<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(raw)
        .with_context(|| format!("{what} is not an RFC 3339 timestamp: '{raw}'"))
}
