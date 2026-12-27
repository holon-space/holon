//! The Turso leg of the Loro typed-entity store: the projector lands the
//! changed entities' rows of one pass in their type's raw table through that
//! type's SQL provider, as ONE batch transaction (row by row when the table
//! refuses one of them), tagged `EventOrigin::Loro` so
//! nothing echoes it back.

use std::collections::HashMap;
use std::collections::HashSet;

use anyhow::Context;
use anyhow::Result;
use async_trait::async_trait;
use fluxdi::Shared;
use holon::core::SqlOperationProvider;
use holon::di::schema_providers::UnservedTypes;
use holon::storage::turso::DbHandle;
use holon_api::CHANGE_ORIGIN_COLUMN;
use holon_api::EntityName;
use holon_api::FieldSchema;
use holon_api::StorageEntity;
use holon_api::TypeDefinition;
use holon_api::Value;
use holon_core::BatchOp;
use holon_core::EventOrigin;
use holon_core::OriginTaggedWrites;
use holon_core::type_write_rule::WriteSchema;
use holon_loro::loro_entity_operations::Filled;
use holon_loro::loro_entity_operations::TypedEntitySink;
use holon_profiles::TypeRegistry;
use holon_turso::turso_adapter::TursoAdapter;

pub struct SqlTypedEntitySink {
    db: DbHandle,
    registry: Shared<TypeRegistry>,
    unserved: Shared<UnservedTypes>,
    clock: std::sync::Arc<dyn holon_api::Clock>,
}

impl SqlTypedEntitySink {
    pub fn new(
        db: DbHandle,
        registry: Shared<TypeRegistry>,
        unserved: Shared<UnservedTypes>,
        clock: std::sync::Arc<dyn holon_api::Clock>,
    ) -> Self {
        Self {
            db,
            registry,
            unserved,
            clock,
        }
    }

    fn type_of(&self, entity: &EntityName) -> Option<TypeDefinition> {
        self.registry
            .all()
            .into_iter()
            .find(|t| &EntityName::new(t.name.as_str()) == entity)
    }

    fn declared(&self, entity: &EntityName) -> Result<TypeDefinition> {
        self.type_of(entity)
            .with_context(|| format!("no type is declared for the typed entity '{entity}'"))
    }

    /// Writes each of `rows` that differs from its row in `held`. Returns the
    /// ids that the table refuses.
    async fn write_differing(
        &self,
        entity: &EntityName,
        type_def: &TypeDefinition,
        rows: Vec<(String, Option<StorageEntity>)>,
        held: &HashMap<String, StorageEntity>,
    ) -> Result<Vec<String>> {
        let provider =
            SqlOperationProvider::for_type(self.db.clone(), type_def, self.clock.clone())
                .map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut writes = Vec::new();
        for (id, row) in rows {
            let (op, params) = match (row, held.get(&id)) {
                (Some(mut fields), Some(held)) => {
                    clear_absent(type_def, held, &mut fields)
                        .with_context(|| format!("replacing the Turso row of '{id}'"))?;
                    // A row that cannot be compared goes to the write, which
                    // refuses that row alone.
                    if let Ok(false) = provider.update_changes(&fields, held) {
                        continue;
                    }
                    ("update", fields)
                }
                (Some(fields), None) => ("create", fields),
                (None, Some(_)) => (
                    "purge",
                    StorageEntity::from([("id".into(), Value::String(id.clone()))]),
                ),
                (None, None) => continue,
            };
            writes.push((id, op, params));
        }
        if writes.is_empty() {
            return Ok(Vec::new());
        }
        let batch = (writes.iter())
            .map(|(_, op, params)| BatchOp::data(*op, params.clone()))
            .collect();
        let Err(e) = provider
            .execute_batch_with_origin(entity, batch, EventOrigin::Loro)
            .await
        else {
            return Ok(Vec::new());
        };
        tracing::warn!("[SqlTypedEntitySink] writing the rows of '{entity}' one by one: {e}");
        let mut refused = Vec::new();
        for (id, op, params) in writes {
            let alone = vec![BatchOp::data(op, params)];
            if let Err(e) = provider
                .execute_batch_with_origin(entity, alone, EventOrigin::Loro)
                .await
            {
                tracing::warn!("[SqlTypedEntitySink] the table refuses '{id}': {e}");
                refused.push(id);
            }
        }
        Ok(refused)
    }
}

/// Makes `fields` name everything the `held` row has beyond the document's row:
/// an SQL `update` keeps each column and property that it does not name.
fn clear_absent(
    type_def: &TypeDefinition,
    held: &StorageEntity,
    fields: &mut StorageEntity,
) -> Result<()> {
    let stamped = WriteSchema::from_type_def(type_def)
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .stamps_timestamps();
    for field in type_def.persistent_fields() {
        let name = field.name.as_str();
        let of_the_database = field.primary_key
            || name == CHANGE_ORIGIN_COLUMN
            || name == FieldSchema::OVERFLOW_PROPERTIES
            || name == FieldSchema::OVERFLOW_PROPERTY_KINDS
            || (stamped && matches!(name, "created_at" | "updated_at"));
        if of_the_database || fields.contains_key(name) {
            continue;
        }
        match unset_value(field) {
            Some(unset) => {
                fields.insert(name.into(), unset);
            }
            None => tracing::warn!(
                "[SqlTypedEntitySink] the document has no '{name}' for a row of '{}'; the \
                 database keeps what it holds",
                type_def.name
            ),
        }
    }
    let properties = match held.get(FieldSchema::OVERFLOW_PROPERTIES) {
        None | Some(Value::Null) => return Ok(()),
        Some(Value::String(json)) if json.is_empty() => return Ok(()),
        Some(Value::String(json)) => {
            serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(json)
                .context("the properties column is no JSON object")?
                .into_iter()
                .map(|(key, _)| key)
                .collect::<Vec<_>>()
        }
        Some(Value::Object(properties)) => properties.keys().cloned().collect(),
        Some(other) => anyhow::bail!("the properties column holds {other:?}"),
    };
    for key in properties {
        fields.entry(key.into()).or_insert(Value::REMOVED);
    }
    Ok(())
}

/// What a new row has in a column that nobody wrote. `None` when only the
/// database can tell (a computed default) or the column must have a value.
fn unset_value(field: &FieldSchema) -> Option<Value> {
    let Some(default) = field.default_value.as_deref().map(str::trim) else {
        return field.nullable.then_some(Value::Null);
    };
    if let Some(text) = default
        .strip_prefix('\'')
        .and_then(|rest| rest.strip_suffix('\''))
    {
        return Some(Value::String(text.replace("''", "'")));
    }
    if default.eq_ignore_ascii_case("null") {
        return Some(Value::Null);
    }
    match (default.parse::<i64>(), default.parse::<f64>()) {
        // A formatted column holds text and takes no number.
        (Ok(whole), _) if field.format.is_some() => Some(Value::String(whole.to_string())),
        (_, Ok(real)) if real.is_finite() && field.format.is_some() => {
            Some(Value::String(format!("{real:?}")))
        }
        (Ok(whole), _) => Some(Value::Integer(whole)),
        (_, Ok(real)) if real.is_finite() => Some(Value::Float(real)),
        _ => None,
    }
}

#[async_trait]
impl TypedEntitySink for SqlTypedEntitySink {
    async fn has_table(&self, entity: &EntityName) -> Result<bool> {
        let Some(type_def) = self.type_of(entity) else {
            return Ok(false);
        };
        if self.unserved.condition(&type_def.name).is_none() {
            return Ok(true);
        }
        let table = TursoAdapter::raw_table_name(&type_def);
        Ok(holon_turso::table_shape::table_exists(&self.db, &table).await?)
    }

    async fn project(
        &self,
        entity: &EntityName,
        rows: Vec<(String, Option<StorageEntity>)>,
    ) -> Result<Vec<String>> {
        let type_def = self.declared(entity)?;
        let held_sql = format!(
            "SELECT * FROM {} WHERE id = $id",
            TursoAdapter::raw_table_name(&type_def)
        );
        let mut held = HashMap::new();
        for (id, _) in &rows {
            let named = HashMap::from([("id".to_string(), Value::String(id.clone()))]);
            let row = (self.db.query(&held_sql, named).await)
                .with_context(|| format!("reading the Turso row of '{id}'"))?
                .pop();
            held.extend(row.map(|row| (id.clone(), row)));
        }
        self.write_differing(entity, &type_def, rows, &held).await
    }

    async fn fill(
        &self,
        entity: &EntityName,
        rows: Vec<(String, Option<StorageEntity>)>,
    ) -> Result<Filled> {
        let type_def = self.declared(entity)?;
        let table = TursoAdapter::raw_table_name(&type_def);
        let stored = (self.db)
            .query(&format!("SELECT * FROM {table}"), HashMap::new())
            .await
            .with_context(|| format!("reading the Turso rows of '{entity}'"))?;
        let mut held = HashMap::with_capacity(stored.len());
        for row in stored {
            let id = row.get("id").and_then(|id| id.as_string());
            let id = id.with_context(|| format!("a row of {table} has no id"))?;
            held.insert(id.to_string(), row);
        }
        let named: HashSet<&String> = rows.iter().map(|(id, _)| id).collect();
        let unnamed = (held.keys())
            // The document is no authority over what an integration mirrors.
            .filter(|id| type_def.owning_integration().is_none() && !named.contains(id))
            .cloned()
            .collect();
        let refused = self.write_differing(entity, &type_def, rows, &held).await?;
        Ok(Filled { refused, unnamed })
    }
}
