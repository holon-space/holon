//! The write authority of one free-standing type in a Loro mode: its entities
//! live in the Global doc, one mergeable child map per entity under the root
//! map `entity:<canonical type name>`, one key per column, the overflow bag as
//! the mergeable child `properties`.
//!
//! The ops, their parameters, refusals and inverses are those of the SQL
//! authority (`SqlOperationProvider::for_type`), so a caller does not change
//! per mode. The Turso rows of these entities are the projector's to write.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::Operation;
use holon_api::OperationDescriptor;
use holon_api::TargetScope;
use holon_api::TypeDefinition;
use holon_api::Value;
use holon_core::FieldDelta;
use holon_core::OperationProvider;
use holon_core::OperationResult;
use holon_core::Result;
use holon_core::StoredDefinitions;
use holon_core::UnreadableDefinition;
use holon_core::storage::types::StorageEntity;
use holon_core::type_write_rule::CrudDeclarations;
use holon_core::type_write_rule::ScopeReplacement;
use holon_core::type_write_rule::WriteSchema;
use loro::ContainerID;
use loro::ContainerType;
use loro::LoroDoc;
use loro::LoroMap;
use loro::LoroValue;
use loro::ValueOrContainer;

use crate::loro_backend::encode_property_value;
use crate::loro_backend::parse_property_json;
use crate::loro_document::LoroDocument;
use crate::owner_index::rows_of_owner;
use crate::write_origin::WriteOrigin;

/// The prefix of a type's root map in the Global doc.
pub const ENTITY_ROOT_PREFIX: &str = "entity:";

/// The root map that keeps the definition of each type declared at runtime,
/// as TypeDefinition JSON keyed by name.
pub const TYPE_DECLARATIONS_ROOT: &str = "type_declarations";

/// The store's own tombstone key, for a type that declares no `soft_delete`.
pub const TOMBSTONE_KEY: &str = "_deleted";

/// The name of `entity`'s root map.
pub fn entity_root_name(entity: &EntityName) -> String {
    format!("{ENTITY_ROOT_PREFIX}{}", entity.as_str())
}

pub struct LoroEntityOperations {
    doc: Arc<LoroDocument>,
    entity: EntityName,
    schema: WriteSchema,
}

/// One entity's stored state.
#[derive(PartialEq)]
pub struct StoredEntity {
    /// `false` once the store's own tombstone is set.
    pub live: bool,
    /// Every field the entity holds, the id included, the overflow bag lifted
    /// to top-level keys.
    pub fields: StorageEntity,
}

impl LoroEntityOperations {
    /// Refuses a type this store cannot lower yet: one with edge fields
    /// (junction tables) or a hierarchical one (`id_references`).
    pub fn for_type(doc: Arc<LoroDocument>, type_def: &TypeDefinition) -> Result<Self> {
        if let Some(field) = type_def.fields.iter().find(|f| f.edge_name.is_some()) {
            return Err(format!(
                "type '{}': field '{}' is an edge field, which the Loro entity store cannot hold \
                 yet",
                type_def.name, field.name
            )
            .into());
        }
        if let Some(parent) = &type_def.id_references {
            return Err(format!(
                "type '{}' is hierarchical (its id references '{parent}'), which the Loro entity \
                 store cannot hold yet",
                type_def.name
            )
            .into());
        }
        Ok(Self {
            doc,
            entity: EntityName::new(type_def.name.clone()),
            schema: WriteSchema::from_type_def(type_def)?,
        })
    }

    fn store(&self) -> String {
        entity_root_name(&self.entity)
    }

    /// The store key of a schemed id of this type.
    fn key_of<'a>(&self, op: &str, id: &'a str) -> Result<&'a str> {
        let uri = EntityUri::schemed(id).ok_or_else(|| {
            format!(
                "{entity}/{op}: the id {id:?} carries no scheme. An entity reference names its \
                 entity (e.g. \"{entity}:{id}\")",
                entity = self.entity
            )
        })?;
        if uri.scheme() != self.entity.as_str() {
            return Err(format!(
                "{entity}/{op}: the id {id:?} names the entity '{}', not '{entity}'",
                uri.scheme(),
                entity = self.entity
            )
            .into());
        }
        Ok(&id[id.len() - uri.id().len()..])
    }

    pub fn read(&self, id: &str) -> Result<Option<StoredEntity>> {
        let key = self.key_of("read", id)?;
        let root = self.store();
        Ok(self
            .doc
            .with_read(|doc| read_entity(doc, &root, &self.entity, key))?)
    }

    fn read_live(&self, op: &str, id: &str) -> Result<StorageEntity> {
        match self.read(id)? {
            Some(StoredEntity { live: true, fields }) => Ok(fields),
            Some(StoredEntity { live: false, .. }) => {
                Err(format!("{}/{op}: '{id}' is deleted", self.entity).into())
            }
            None => Err(format!("{}/{op}: no entity '{id}'", self.entity).into()),
        }
    }

    fn write(&self, f: impl FnOnce(&LoroMap) -> anyhow::Result<()>, id: &str) -> Result<()> {
        let key = self.key_of("write", id)?;
        let root = self.store();
        self.doc
            .with_write(WriteOrigin::BlockOps, |txn| {
                let entity = crate::mergeable_child::ensure_map(&txn.get_map(root.as_str()), key)?;
                f(&entity)
            })
            .map_err(|e| format!("{}: writing '{id}': {e:#}", self.entity).into())
    }

    fn id_param<'a>(op: &str, params: &'a StorageEntity) -> Result<&'a str> {
        params
            .get("id")
            .and_then(|v| v.as_string())
            .ok_or_else(|| format!("{op}: missing 'id' parameter").into())
    }

    fn partition(&self, params: &StorageEntity) -> Result<Vec<(String, Value)>> {
        let parted =
            self.schema
                .partition(self.entity.as_str(), &self.store(), params, |_, _| {
                    Ok(false)
                })?;
        let mut fields: Vec<(String, Value)> = parted
            .columns
            .into_iter()
            .filter(|(k, _)| k != "id")
            .collect();
        fields.extend(parted.overflow);
        Ok(fields)
    }

    fn put(&self, entity: &LoroMap, field: &str, value: &Value) -> anyhow::Result<()> {
        if self.schema.is_column(field) {
            entity.insert(field, column_to_loro(field, value)?)?;
            return Ok(());
        }
        let bag = crate::mergeable_child::ensure_map(entity, WriteSchema::OVERFLOW_COLUMN)?;
        if value.is_removed() {
            bag.delete(field)?;
        } else {
            bag.insert(field, encode_property_value(field, value)?)?;
        }
        Ok(())
    }

    fn set_field(&self, params: &StorageEntity) -> Result<OperationResult> {
        let id = Self::id_param("set_field", params)?;
        let field = params
            .get("field")
            .and_then(|v| v.as_string())
            .ok_or_else(|| "set_field: missing 'field' parameter".to_string())?;
        let value = params
            .get("value")
            .ok_or_else(|| "set_field: missing 'value' parameter".to_string())?;
        self.schema
            .require_write_route(self.entity.as_str(), &self.store(), field)?;
        value.reject_reserved_marker(field)?;
        value.reject_non_finite_float(field)?;
        let is_column = self.schema.is_column(field);
        if value.is_removed() && is_column {
            return Err(format!(
                "set_field('{field}'): a column cannot take the removal sentinel — write \
                 Value::Null to clear it"
            )
            .into());
        }
        let held = self.read_live("set_field", id)?;
        let old = match held.get(field) {
            Some(v) => v.clone(),
            None if is_column => Value::Null,
            None => Value::REMOVED,
        };
        self.write(|entity| self.put(entity, field, value), id)?;
        let changes = if is_column {
            vec![FieldDelta::new(id, field, old.clone(), value.clone())]
        } else {
            Vec::new()
        };
        Ok(OperationResult::new(
            changes,
            self.op(
                "set_field",
                [
                    ("id".to_string(), Value::String(id.to_string())),
                    ("field".to_string(), Value::String(field.to_string())),
                    ("value".to_string(), old),
                ],
            ),
        ))
    }

    fn create(&self, params: &StorageEntity) -> Result<OperationResult> {
        let id = Self::id_param("create", params)?;
        let fields = self.partition(params)?;
        match self.read(id)? {
            Some(StoredEntity {
                live: true,
                fields: held,
            }) => {
                self.recognize(id, &held, params)?;
                self.write(
                    |entity| {
                        for (field, value) in &fields {
                            self.put(entity, field, value)?;
                        }
                        Ok(())
                    },
                    id,
                )?;
                Ok(OperationResult::irreversible(Vec::new()))
            }
            _ => {
                self.write(|entity| self.overwrite(entity, &fields), id)?;
                Ok(OperationResult::new(
                    vec![FieldDelta::new(
                        id,
                        "id",
                        Value::Null,
                        Value::String(id.to_string()),
                    )],
                    self.op(
                        "delete",
                        [("id".to_string(), Value::String(id.to_string()))],
                    ),
                ))
            }
        }
    }

    /// Writes `fields` as the entity's whole state. A tombstoned or purged key
    /// keeps its child container, so every key not written is cleared.
    fn overwrite(&self, entity: &LoroMap, fields: &[(String, Value)]) -> anyhow::Result<()> {
        let written: Vec<&str> = fields.iter().map(|(k, _)| k.as_str()).collect();
        for stale in entity.keys().map(|k| k.to_string()).collect::<Vec<_>>() {
            if stale != WriteSchema::OVERFLOW_COLUMN && !written.contains(&stale.as_str()) {
                entity.delete(&stale)?;
            }
        }
        if let Some(ValueOrContainer::Container(loro::Container::Map(bag))) =
            entity.get(WriteSchema::OVERFLOW_COLUMN)
        {
            for stale in bag.keys().map(|k| k.to_string()).collect::<Vec<_>>() {
                if !written.contains(&stale.as_str()) {
                    bag.delete(&stale)?;
                }
            }
        }
        for (field, value) in fields {
            self.put(entity, field, value)?;
        }
        Ok(())
    }

    /// Tombstones the scope's live entities that `rows` does not name again
    /// and writes every row whole, in one commit.
    fn replace_scope(&self, params: &StorageEntity) -> Result<OperationResult> {
        let scope = ScopeReplacement::parse(params)?;
        let root = self.store();
        let mut writes = Vec::with_capacity(scope.rows.len());
        for row in &scope.rows {
            let id = ScopeReplacement::id_of(row)?;
            let key = self.key_of(ScopeReplacement::OP, id)?;
            writes.push((key.to_string(), self.partition(row)?));
        }
        let (owned, named) =
            tracing::info_span!("loro.replace_scope.read_hold").in_scope(|| {
                self.doc.with_read(|doc| {
                    let owned =
                        rows_of_owner(doc, &self.entity, &scope.owner_column, &scope.owner_value)?;
                    let store = held_root(doc, &root);
                    let named = writes
                        .iter()
                        .map(|(key, _)| match &store {
                            Some(store) => read_entity_in(store, &root, &self.entity, key),
                            None => Ok(None),
                        })
                        .collect::<anyhow::Result<Vec<_>>>()?;
                    Ok((owned, named))
                })
            })?;
        for (row, held) in scope.rows.iter().zip(named) {
            if let Some(held) = held.filter(|held| held.live && !scope.holds(&held.fields)) {
                self.recognize(ScopeReplacement::id_of(row)?, &held.fields, row)?;
            }
        }
        let stale: Vec<&String> = owned
            .iter()
            .filter(|key| !writes.iter().any(|(named, _)| named == *key))
            .collect();
        if writes.is_empty() && stale.is_empty() {
            return Ok(OperationResult::irreversible(Vec::new()));
        }
        let tombstone = self.schema.tombstone_column().unwrap_or(TOMBSTONE_KEY);
        let at = Value::String(chrono::Utc::now().to_rfc3339());
        self.doc
            .with_write(WriteOrigin::BlockOps, |txn| {
                let store = txn.get_map(root.as_str());
                for key in &stale {
                    crate::mergeable_child::ensure_map(&store, key)?
                        .insert(tombstone, column_to_loro(tombstone, &at)?)?;
                }
                for (key, fields) in &writes {
                    self.overwrite(&crate::mergeable_child::ensure_map(&store, key)?, fields)?;
                }
                Ok(())
            })
            .map_err(|e| {
                format!(
                    "{}: replacing the scope {} = {:?}: {e:#}",
                    self.entity, scope.owner_column, scope.owner_value
                )
            })?;
        Ok(OperationResult::irreversible(Vec::new()))
    }

    /// ADR 0029 D2: a create on a held id must name the same entity.
    fn recognize(&self, id: &str, held: &StorageEntity, params: &StorageEntity) -> Result<()> {
        let held_title = held.get("content").and_then(|v| v.as_string());
        let Some(requested) = params.get("content").and_then(|v| v.as_string()) else {
            return Err(format!(
                "create for {id}: that id is ALREADY HELD (holder title {held_title:?}) and this \
                 create carries no title, so there is nothing to recognize the holder by. \
                 Refusing rather than upserting over it — name the entity this create means, or \
                 address the existing entity with an `update`."
            )
            .into());
        };
        let uri = EntityUri::from_raw_for(self.entity.as_str(), id);
        match holon_api::identity_recognition::recognize_derived_id(&uri, held_title, requested) {
            holon_api::identity_recognition::Recognition::AlreadySatisfied => Ok(()),
            holon_api::identity_recognition::Recognition::UnnamedPlaceholder
            | holon_api::identity_recognition::Recognition::Free => {
                tracing::warn!(
                    id = %id,
                    requested_title = %requested,
                    held_title = ?held_title,
                    "adopting an UNNAMED placeholder entity at a held id — the create completes it \
                     with the requested title; no named holder is clobbered"
                );
                Ok(())
            }
            holon_api::identity_recognition::Recognition::Collision(c) => Err(Box::new(c)),
        }
    }

    fn update(&self, params: &StorageEntity) -> Result<OperationResult> {
        let id = Self::id_param("update", params)?;
        let fields = self.partition(params)?;
        self.read_live("update", id)?;
        self.write(
            |entity| {
                for (field, value) in &fields {
                    self.put(entity, field, value)?;
                }
                Ok(())
            },
            id,
        )?;
        Ok(OperationResult::irreversible(Vec::new()))
    }

    fn delete(&self, params: &StorageEntity) -> Result<OperationResult> {
        let id = Self::id_param("delete", params)?;
        let held = self.read_live("delete", id)?;
        let at = Value::String(chrono::Utc::now().to_rfc3339());
        let (key, change) = match self.schema.tombstone_column() {
            Some(column) => (
                column.to_string(),
                FieldDelta::new(
                    id,
                    column,
                    held.get(column).cloned().unwrap_or(Value::Null),
                    at.clone(),
                ),
            ),
            // The Turso row of a type without `soft_delete` is removed.
            None => (
                TOMBSTONE_KEY.to_string(),
                FieldDelta::new(id, "id", Value::String(id.to_string()), Value::Null),
            ),
        };
        self.write(
            |entity| {
                entity.insert(&key, column_to_loro(&key, &at)?)?;
                Ok(())
            },
            id,
        )?;
        Ok(OperationResult::new(vec![change], self.recreate(held)))
    }

    fn purge(&self, params: &StorageEntity) -> Result<OperationResult> {
        let id = Self::id_param("purge", params)?;
        let key = self.key_of("purge", id)?;
        let Some(held) = self.read(id)? else {
            return Ok(OperationResult::declared_irreversible(
                Vec::new(),
                "purge: target entity absent, nothing to restore",
            ));
        };
        let root = self.store();
        self.doc
            .with_write(WriteOrigin::BlockOps, |txn| {
                txn.get_map(root.as_str()).delete(key)?;
                Ok(())
            })
            .map_err(|e| format!("{}: purging '{id}': {e:#}", self.entity))?;
        let change = FieldDelta::new(id, "id", Value::String(id.to_string()), Value::Null);
        Ok(OperationResult::new(
            vec![change],
            self.recreate(held.fields),
        ))
    }

    fn recreate(&self, mut fields: StorageEntity) -> Operation {
        fields.remove(TOMBSTONE_KEY);
        self.op(
            "create",
            fields.into_iter().map(|(k, v)| (k.to_string(), v)),
        )
    }

    fn op(&self, name: &str, params: impl IntoIterator<Item = (String, Value)>) -> Operation {
        Operation::from_params(self.entity.clone(), name, name, params)
    }
}

/// The root map `root` once the doc holds it. The look-up of a name costs Loro
/// a copy of the whole root, so a name that was found is taken by its typed id.
pub(crate) fn held_root(doc: &LoroDoc, root: &str) -> Option<LoroMap> {
    let Some(indexes) = crate::doc_lock::indexes_of(doc) else {
        return look_up_root(doc, root);
    };
    let held_once = indexes.held_roots.lock().unwrap().contains(root);
    if held_once {
        return Some(doc.get_map(ContainerID::new_root(root, ContainerType::Map)));
    }
    let found = look_up_root(doc, root);
    if found.is_some() {
        indexes.held_roots.lock().unwrap().insert(root.to_string());
    }
    found
}

/// The root map `root` once the doc holds it. `LoroDoc::get_map` would
/// register an empty root that shows in this peer's state alone, so only a
/// non-empty root of another kind, which wins the name, makes the read take
/// the map by its typed id.
fn look_up_root(doc: &LoroDoc, root: &str) -> Option<LoroMap> {
    match doc.get_by_path(&[loro::Index::Key(root.into())]) {
        None => None,
        Some(ValueOrContainer::Container(loro::Container::Map(m))) => Some(m),
        // An empty root never hides a non-empty one, so the map is empty too.
        Some(ValueOrContainer::Container(foreign)) if resolves_as_empty(&foreign) => None,
        Some(ValueOrContainer::Container(_)) => {
            Some(doc.get_map(ContainerID::new_root(root, ContainerType::Map)))
        }
        Some(ValueOrContainer::Value(v)) => {
            unreachable!("the root name {root:?} resolves to the value {v:?}, not a container")
        }
    }
}

/// The roots of a kind other than Map under the name `root`, whichever root
/// the name resolves to. Lists the doc's state, so it decodes every container.
fn roots_of_another_kind(doc: &LoroDoc, root: &str) -> Vec<ContainerID> {
    let LoroValue::Map(flat) = doc.with_state(|s| s.get_all_container_value_flat()) else {
        unreachable!("the flat state of a doc is a map")
    };
    // Every kind byte, so a kind this Loro version does not know is named too.
    (0..=u8::MAX)
        .map(|byte| ContainerType::try_from_u8(byte).expect("every byte names a container kind"))
        .filter(|kind| *kind != ContainerType::Map)
        .map(|kind| ContainerID::new_root(root, kind))
        .filter(|id| flat.contains_key(id.to_string().as_str()))
        .collect()
}

/// Loro's test for a root that name resolution passes over for a non-empty one.
fn resolves_as_empty(root: &loro::Container) -> bool {
    match root {
        loro::Container::List(l) => l.is_empty(),
        loro::Container::MovableList(l) => l.is_empty(),
        loro::Container::Text(t) => t.is_empty(),
        loro::Container::Tree(t) => t.is_empty(),
        loro::Container::Map(_) | loro::Container::Counter(_) | loro::Container::Unknown(_) => {
            false
        }
    }
}

/// Read one entity of the type whose root map is `root`, or `None` when the
/// key holds nothing. Resolves the root map per call: a loop over many keys
/// resolves it once and uses [`read_entity_in`].
pub fn read_entity(
    doc: &LoroDoc,
    root: &str,
    entity: &EntityName,
    key: &str,
) -> anyhow::Result<Option<StoredEntity>> {
    match held_root(doc, root) {
        Some(store) => read_entity_in(&store, root, entity, key),
        None => Ok(None),
    }
}

thread_local! {
    static ROWS_READ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many typed rows this thread has read from a document.
pub fn rows_read() -> u64 {
    ROWS_READ.get()
}

/// [`read_entity`] against the already-resolved root map `store`. An entity of
/// a shape that this version does not write is an error, which names the place
/// and tells no content: it reaches the log and the person's notices.
pub fn read_entity_in(
    store: &LoroMap,
    root: &str,
    entity: &EntityName,
    key: &str,
) -> anyhow::Result<Option<StoredEntity>> {
    ROWS_READ.set(ROWS_READ.get() + 1);
    let map = match store.get(key) {
        None => return Ok(None),
        Some(ValueOrContainer::Container(loro::Container::Map(m))) => m,
        Some(other) => anyhow::bail!("{root}/{key} is {}, not a map", kind_of(&other)),
    };
    let mut fields: StorageEntity = HashMap::new();
    let mut live = true;
    let mut unknown = Vec::new();
    map.for_each(|field, value| match value {
        ValueOrContainer::Value(v) if field == TOMBSTONE_KEY => live = v.is_null(),
        ValueOrContainer::Value(v) => match column_from_loro(&v) {
            Some(column) => {
                fields.insert(Arc::from(field), column);
            }
            None => unknown.push(format!(
                "field {field:?} is {}",
                kind_of(&ValueOrContainer::Value(v))
            )),
        },
        ValueOrContainer::Container(loro::Container::Map(bag))
            if field == WriteSchema::OVERFLOW_COLUMN =>
        {
            bag.for_each(|k, v| match v {
                ValueOrContainer::Value(LoroValue::String(json)) => {
                    match parse_property_json(&json) {
                        Ok(property) => {
                            fields.insert(Arc::from(k), property);
                        }
                        // The parser's error quotes the text.
                        Err(_) => unknown.push(format!("property {k:?} is no stored value")),
                    }
                }
                other => unknown.push(format!("property {k:?} is {}", kind_of(&other))),
            });
        }
        other => unknown.push(format!("field {field:?} is {}", kind_of(&other))),
    });
    anyhow::ensure!(
        unknown.is_empty(),
        "{root}/{key} has an unknown shape: {}",
        unknown.join(", ")
    );
    if fields.is_empty() && live {
        return Ok(None);
    }
    fields.insert(
        Arc::from("id"),
        Value::String(format!("{}:{key}", entity.as_str())),
    );
    Ok(Some(StoredEntity { live, fields }))
}

fn kind_of(held: &ValueOrContainer) -> String {
    match held {
        ValueOrContainer::Value(value) => {
            let kind = match value {
                LoroValue::Null => "null",
                LoroValue::Bool(_) => "boolean",
                LoroValue::Double(_) | LoroValue::I64(_) => "number",
                LoroValue::Binary(_) => "binary",
                LoroValue::String(_) => "text",
                LoroValue::List(_) => "list",
                LoroValue::Map(_) => "map",
                LoroValue::Container(_) => "container",
            };
            format!("a {kind} value")
        }
        ValueOrContainer::Container(container) => format!("a {:?} container", container.get_type()),
    }
}

fn column_to_loro(field: &str, value: &Value) -> anyhow::Result<LoroValue> {
    Ok(match value {
        Value::String(s) | Value::DateTime(s) | Value::Json(s) => LoroValue::from(s.as_str()),
        Value::Integer(i) => LoroValue::from(*i),
        Value::Float(f) => LoroValue::from(*f),
        Value::Boolean(b) => LoroValue::from(*b),
        Value::Null => LoroValue::Null,
        Value::Quantity(q) => LoroValue::from(q.original()),
        other => anyhow::bail!("column '{field}' cannot hold {other:?}"),
    })
}

/// `None` for a kind that no column holds.
fn column_from_loro(value: &LoroValue) -> Option<Value> {
    Some(match value {
        LoroValue::String(s) => Value::String(s.to_string()),
        LoroValue::I64(i) => Value::Integer(*i),
        LoroValue::Double(f) => Value::Float(*f),
        LoroValue::Bool(b) => Value::Boolean(*b),
        LoroValue::Null => Value::Null,
        LoroValue::List(_) | LoroValue::Map(_) | LoroValue::Binary(_) | LoroValue::Container(_) => {
            return None;
        }
    })
}

#[async_trait]
impl OperationProvider for LoroEntityOperations {
    fn operations(&self) -> Vec<OperationDescriptor> {
        holon_core::type_write_rule::crud_descriptors(
            &self.entity,
            self.entity.as_str(),
            TargetScope::Global,
            &self.schema,
            CrudDeclarations::undeclared(),
        )
    }

    async fn execute_operation(
        &self,
        entity_name: &EntityName,
        op_name: &str,
        params: StorageEntity,
    ) -> Result<OperationResult> {
        assert_eq!(
            entity_name, &self.entity,
            "LoroEntityOperations: expected entity '{}', got '{entity_name}'",
            self.entity
        );
        match op_name {
            "set_field" => self.set_field(&params),
            "create" => self.create(&params),
            "update" => self.update(&params),
            "delete" => self.delete(&params),
            "purge" => self.purge(&params),
            ScopeReplacement::OP => self.replace_scope(&params),
            other => Err(format!("{}: unknown operation '{other}'", self.entity).into()),
        }
    }
}

/// The Loro store as the write authority of every free-standing type, except
/// an integration mirror: its system of record is outside Holon, so it keeps
/// the SQL authority over the table its connector syncs. `mirrors` is `None`
/// in a session without Turso, which holds no mirror table.
pub struct LoroTypeWriteAuthority {
    doc: Arc<LoroDocument>,
    mirrors: Option<Arc<dyn holon_core::TypeWriteAuthority>>,
}

impl LoroTypeWriteAuthority {
    pub fn new(
        doc: Arc<LoroDocument>,
        mirrors: Option<Arc<dyn holon_core::TypeWriteAuthority>>,
    ) -> Self {
        Self { doc, mirrors }
    }
}

impl LoroTypeWriteAuthority {
    /// The authority of an integration mirror type, or `None` for a type the
    /// Loro store holds.
    fn mirror_authority(
        &self,
        type_def: &TypeDefinition,
    ) -> Result<Option<&Arc<dyn holon_core::TypeWriteAuthority>>> {
        let Some(integration) = type_def.owning_integration() else {
            return Ok(None);
        };
        Ok(Some(self.mirrors.as_ref().ok_or_else(|| {
            format!(
                "type '{}' mirrors integration '{integration}', whose table needs Turso; \
                 this session has none",
                type_def.name
            )
        })?))
    }
}

#[async_trait]
impl holon_core::TypeWriteAuthority for LoroTypeWriteAuthority {
    fn for_type(&self, type_def: &TypeDefinition) -> Result<Arc<dyn OperationProvider>> {
        if let Some(mirrors) = self.mirror_authority(type_def)? {
            return mirrors.for_type(type_def);
        }
        Ok(Arc::new(LoroEntityOperations::for_type(
            self.doc.clone(),
            type_def,
        )?))
    }

    async fn read(&self, type_def: &TypeDefinition, id: &str) -> Result<Option<StorageEntity>> {
        if let Some(mirrors) = self.mirror_authority(type_def)? {
            return mirrors.read(type_def, id).await;
        }
        Ok(LoroEntityOperations::for_type(self.doc.clone(), type_def)?
            .read(id)?
            .filter(|stored| stored.live)
            .map(|stored| stored.fields))
    }

    async fn read_all(&self, type_def: &TypeDefinition) -> Result<Vec<StorageEntity>> {
        if let Some(mirrors) = self.mirror_authority(type_def)? {
            return mirrors.read_all(type_def).await;
        }
        let entity = EntityName::new(type_def.name.clone());
        let root = entity_root_name(&entity);
        Ok(tracing::info_span!("loro.read_all.read_hold").in_scope(|| {
            self.doc.with_read(|doc| {
                let Some(store) = held_root(doc, &root) else {
                    return Ok(Vec::new());
                };
                let mut keys = Vec::new();
                store.for_each(|key, _| keys.push(key.to_string()));
                let mut rows = Vec::new();
                for key in &keys {
                    if let Some(StoredEntity { live: true, fields }) =
                        read_entity_in(&store, &root, &entity, key)?
                    {
                        rows.push(fields);
                    }
                }
                Ok(rows)
            })
        })?)
    }

    async fn store_definition(&self, type_def: &TypeDefinition) -> Result<()> {
        if let Some(mirrors) = self.mirror_authority(type_def)? {
            return mirrors.store_definition(type_def).await;
        }
        let definition = serde_json::to_string(type_def)
            .map_err(|e| format!("serializing the definition of '{}': {e}", type_def.name))?;
        self.doc
            .with_write(WriteOrigin::BlockOps, |txn| {
                txn.get_map(TYPE_DECLARATIONS_ROOT)
                    .insert(&type_def.name, definition)?;
                Ok(())
            })
            .map_err(|e| format!("storing the definition of '{}': {e}", type_def.name))?;
        Ok(())
    }

    async fn stored_definitions(&self) -> Result<StoredDefinitions> {
        let held: Vec<(String, std::result::Result<String, String>)> =
            self.doc.with_read(|doc| {
                let mut held = Vec::new();
                for foreign in roots_of_another_kind(doc, TYPE_DECLARATIONS_ROOT) {
                    let kind = foreign.container_type();
                    held.push((
                        foreign.to_string(),
                        Err(format!(
                            "a {kind} root under the name of the type declarations map; \
                             it stays, unread"
                        )),
                    ));
                }
                if let Some(root) = held_root(doc, TYPE_DECLARATIONS_ROOT) {
                    root.for_each(|key, value| {
                        let json = match value {
                            ValueOrContainer::Value(LoroValue::String(json)) => {
                                Ok(json.to_string())
                            }
                            other => Err(format!("holds {other:?}, not a JSON string")),
                        };
                        held.push((key.to_string(), json));
                    });
                }
                Ok(held)
            })?;
        let mut stored = match &self.mirrors {
            Some(mirrors) => mirrors.stored_definitions().await?,
            None => StoredDefinitions::default(),
        };
        for (key, json) in held {
            match json.and_then(|json| {
                serde_json::from_str::<TypeDefinition>(&json)
                    .map_err(|e| format!("not a TypeDefinition: {e}"))
            }) {
                Ok(definition) => stored.readable.push(definition),
                Err(error) => stored.unreadable.push(UnreadableDefinition { key, error }),
            }
        }
        stored.readable.sort_by(|a, b| a.name.cmp(&b.name));
        stored.unreadable.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(stored)
    }
}

/// The `(type root, store key)` pairs a `subscribe_root` event of the Global
/// doc names, read from the event alone: the callback must not touch the doc.
pub fn changed_entities(event: &loro::event::DiffEvent) -> BTreeSet<(String, String)> {
    let mut out = BTreeSet::new();
    for cd in event.events.iter() {
        // A mergeable child is a root container under a synthetic name, so the
        // key comes from the path element whose PREDECESSOR is the type root.
        for pair in cd.path.windows(2) {
            if let (loro::ContainerID::Root { name, .. }, _) = &pair[0]
                && name.starts_with(ENTITY_ROOT_PREFIX)
                && let (_, loro::Index::Key(key)) = &pair[1]
            {
                out.insert((name.to_string(), key.to_string()));
            }
        }
        // A purge, or the insert of a child: the type root's own map diff.
        if let (loro::ContainerID::Root { name, .. }, loro::event::Diff::Map(delta)) =
            (cd.target, &cd.diff)
            && name.starts_with(ENTITY_ROOT_PREFIX)
        {
            for key in delta.updated.keys() {
                out.insert((name.to_string(), key.to_string()));
            }
        }
    }
    out
}

pub type ChangedRows = HashMap<EntityName, Vec<(String, Option<StorageEntity>)>>;

/// The current row of each changed entity, per type: `None` when the store
/// holds it no longer (purged, or under the store's own tombstone). The second
/// part says which rows cannot be read, by their shape or by the name of their
/// type: a peer wrote them, and they do not keep the others back.
pub fn read_changed_rows(
    doc: &LoroDoc,
    changed: &BTreeSet<(String, String)>,
) -> (ChangedRows, Vec<String>) {
    let mut out = ChangedRows::new();
    let mut unreadable = BTreeSet::new();
    let mut stores: HashMap<&str, Option<LoroMap>> = HashMap::new();
    for (root, key) in changed {
        let raw = root
            .strip_prefix(ENTITY_ROOT_PREFIX)
            .expect("changed_entities yields type roots only");
        let entity = match EntityName::parse_named(raw) {
            Ok(entity) => entity,
            Err(e) => {
                unreadable.insert(format!("typed-entity root `{root}`: {e}"));
                continue;
            }
        };
        let store = stores
            .entry(root.as_str())
            .or_insert_with(|| held_root(doc, root));
        let stored = match store {
            Some(store) => read_entity_in(store, root, &entity, key),
            None => Ok(None),
        };
        let row = match stored {
            Ok(stored) => stored
                .filter(|stored| stored.live)
                .map(|stored| stored.fields),
            Err(e) => {
                unreadable.insert(format!("{e:#}"));
                continue;
            }
        };
        let uri = format!("{}:{key}", entity.as_str());
        out.entry(entity).or_default().push((uri, row));
    }
    (out, unreadable.into_iter().collect())
}

/// Each entity key the Global doc holds, as [`changed_entities`] names them.
pub fn held_entities(doc: &LoroDoc) -> BTreeSet<(String, String)> {
    let mut held = BTreeSet::new();
    for root in entity_roots(doc) {
        if let Some(store) = held_root(doc, &root) {
            store.for_each(|key, _| {
                held.insert((root.clone(), key.to_string()));
            });
        }
    }
    held
}

/// The names of the type roots the doc holds, whatever their kind.
fn entity_roots(doc: &LoroDoc) -> BTreeSet<String> {
    let LoroValue::Map(roots) = doc.get_value() else {
        unreachable!("the value of a doc is a map")
    };
    roots
        .keys()
        .filter(|name| name.starts_with(ENTITY_ROOT_PREFIX))
        .cloned()
        .collect()
}

/// What a join took over beside the blocks, and what only the archive has.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TypedReimport {
    /// The types declared on this device that the owner did not have.
    pub types: Vec<String>,
    /// How many rows were added, by entity.
    pub rows: std::collections::BTreeMap<String, usize>,
    /// The types the owner declares with other fields. None of this device's
    /// rows of them were added.
    pub replaced_types: Vec<String>,
    /// The ids of the rows that were not added.
    pub kept_rows: Vec<String>,
}

/// One row as this device holds it: its root, its key, its content, and its
/// stored map to copy.
struct OwnRow {
    root: String,
    key: String,
    entity: EntityName,
    stored: StoredEntity,
    raw: LoroValue,
}

/// Adds the types and typed rows of `own` to `joined`. On an id or a type name
/// that both hold with other content, the one of `joined` stays.
pub fn take_over_typed(own: &LoroDocument, joined: &LoroDocument) -> anyhow::Result<TypedReimport> {
    let (own_types, own_rows) = own.with_read(|doc| Ok((declarations(doc)?, stored_rows(doc)?)))?;
    joined.with_write(WriteOrigin::BlockOps, |txn| {
        let mut taken = TypedReimport::default();
        let types = txn.get_map(TYPE_DECLARATIONS_ROOT);
        for (name, json) in own_types {
            match types.get(&name) {
                None => {
                    types.insert(&name, json)?;
                    taken.types.push(name);
                }
                Some(ValueOrContainer::Value(LoroValue::String(theirs)))
                    if same_definition(&name, &theirs, &json) => {}
                Some(_) => taken.replaced_types.push(name),
            }
        }
        for row in own_rows {
            let replaced = (taken.replaced_types.iter())
                .any(|name| EntityName::new(name.as_str()) == row.entity);
            let store = txn.get_map(row.root.as_str());
            let theirs = read_entity_in(&store, &row.root, &row.entity, &row.key)?;
            if !replaced && theirs.is_none() {
                let to = match store.get(&row.key) {
                    // An empty map is no row, and Loro refuses a mergeable one
                    // on its key.
                    Some(ValueOrContainer::Container(loro::Container::Map(empty))) => empty,
                    _ => crate::mergeable_child::ensure_map(&store, &row.key)?,
                };
                copy_map(&row.raw, &to)?;
                if row.stored.live {
                    *taken.rows.entry(row.entity.to_string()).or_default() += 1;
                }
            } else if row.stored.live
                && (replaced || theirs.as_ref().map(seen) != Some(seen(&row.stored)))
            {
                taken
                    .kept_rows
                    .push(format!("{}:{}", row.entity.as_str(), row.key));
            }
        }
        Ok(taken)
    })
}

/// What a person sees of a row: its stamp holds the time of the write.
fn seen(row: &StoredEntity) -> (bool, StorageEntity) {
    let mut fields = row.fields.clone();
    fields.remove(holon_api::PROVENANCE_PROPERTY);
    (row.live, fields)
}

fn declarations(doc: &LoroDoc) -> anyhow::Result<Vec<(String, String)>> {
    let mut declared = Vec::new();
    let mut unreadable = Vec::new();
    if let Some(root) = held_root(doc, TYPE_DECLARATIONS_ROOT) {
        root.for_each(|name, value| match value {
            ValueOrContainer::Value(LoroValue::String(json)) => {
                declared.push((name.to_string(), json.to_string()));
            }
            _ => unreadable.push(name.to_string()),
        });
    }
    anyhow::ensure!(
        unreadable.is_empty(),
        "the declarations of the types {unreadable:?} are no text"
    );
    declared.sort();
    Ok(declared)
}

/// Another version of Holon can write the same definition as another text. A
/// text that does not parse is another definition, and the log says why.
fn same_definition(name: &str, a: &str, b: &str) -> bool {
    let normal =
        |json: &str| serde_json::from_str::<TypeDefinition>(json).and_then(serde_json::to_value);
    if a == b {
        return true;
    }
    match (normal(a), normal(b)) {
        (Ok(a), Ok(b)) => a == b,
        (Err(e), _) | (_, Err(e)) => {
            tracing::warn!("a stored definition of the type '{name}' does not parse: {e}");
            false
        }
    }
}

fn stored_rows(doc: &LoroDoc) -> anyhow::Result<Vec<OwnRow>> {
    let mut rows = Vec::new();
    for (root, key) in held_entities(doc) {
        let entity = EntityName::parse_named(&root[ENTITY_ROOT_PREFIX.len()..])
            .map_err(|e| anyhow::anyhow!("typed-entity root `{root}`: {e}"))?;
        let store = held_root(doc, &root).expect("a root that holds a key");
        let Some(stored) = read_entity_in(&store, &root, &entity, &key)? else {
            continue;
        };
        let Some(ValueOrContainer::Container(loro::Container::Map(map))) = store.get(&key) else {
            unreachable!("{root}/{key} was read as a map")
        };
        let raw = plain_map(&map)?;
        rows.push(OwnRow {
            root,
            key,
            entity,
            stored,
            raw,
        });
    }
    Ok(rows)
}

fn plain_map(map: &LoroMap) -> anyhow::Result<LoroValue> {
    let mut held = Vec::new();
    map.for_each(|field, value| held.push((field.to_string(), value)));
    let mut plain = HashMap::new();
    for (field, value) in held {
        let value = match value {
            ValueOrContainer::Value(value) => value,
            ValueOrContainer::Container(loro::Container::Map(child)) => plain_map(&child)?,
            other => anyhow::bail!("field {field:?} holds {other:?}"),
        };
        plain.insert(field, value);
    }
    Ok(LoroValue::from(plain))
}

/// A column never holds a map value, so each map in `from` is a container.
fn copy_map(from: &LoroValue, to: &LoroMap) -> anyhow::Result<()> {
    let LoroValue::Map(fields) = from else {
        unreachable!("the value of a map is a map")
    };
    for (field, value) in fields.iter() {
        match value {
            LoroValue::Map(_) => copy_map(value, &crate::mergeable_child::ensure_map(to, field)?)?,
            value => to.insert(field, value.clone())?,
        }
    }
    Ok(())
}

/// Where the projector lands typed-entity rows: the Turso table of the type.
#[async_trait]
pub trait TypedEntitySink: Send + Sync {
    /// Whether the type has a table in this session: it is declared, and its
    /// stored table is not refused.
    async fn has_table(&self, entity: &EntityName) -> anyhow::Result<bool>;

    /// Make `entity`'s table hold exactly `rows` for these ids: a row upserts,
    /// `None` removes it. Idempotent. Returns the ids of the rows that the
    /// table refuses; the others land.
    async fn project(
        &self,
        entity: &EntityName,
        rows: Vec<(String, Option<StorageEntity>)>,
    ) -> anyhow::Result<Vec<String>>;

    /// [`Self::project`] for all `rows` that the document has of `entity`: one
    /// read of the table, and a write for each row that differs.
    async fn fill(
        &self,
        entity: &EntityName,
        rows: Vec<(String, Option<StorageEntity>)>,
    ) -> anyhow::Result<Filled>;
}

/// What [`TypedEntitySink::fill`] leaves as it is.
#[derive(Debug, Default)]
pub struct Filled {
    /// The ids of the rows that the table refuses.
    pub refused: Vec<String>,
    /// The ids that the table has and `rows` does not name. A row can be the
    /// only copy of an entry.
    pub unnamed: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_root_that_names_no_entity_yields_no_row_and_says_so() {
        let changed = BTreeSet::from([(format!("{ENTITY_ROOT_PREFIX}bad name"), "k".to_string())]);
        let (rows, unreadable) = read_changed_rows(&LoroDoc::new(), &changed);
        assert!(rows.is_empty(), "{rows:?}");
        let [why] = unreadable.as_slice() else {
            panic!("{unreadable:?}")
        };
        assert!(why.contains("`entity:bad name`"), "{why}");
        assert!(why.contains("is not a valid entity name"), "{why}");
    }

    use std::sync::Mutex;

    use loro::ContainerID;
    use loro::ContainerType;
    use proptest::prelude::Strategy;

    use crate::foreign_root::ForeignRootKind;
    use crate::foreign_root::foreign_root_kind;

    const ROOT: &str = "entity:gen-t";

    #[derive(Clone, Copy, Debug)]
    enum MapRoot {
        Absent,
        Emptied,
        Holds,
    }

    #[derive(Clone, Copy, Debug)]
    enum Import {
        Snapshot,
        Updates,
    }

    /// A peer doc that holds a map root and, under the same name, maybe a root
    /// of another kind (emptied or not), written before or after the map.
    #[derive(Clone, Copy, Debug)]
    struct PeerDoc {
        map: MapRoot,
        foreign: Option<(ForeignRootKind, bool)>,
        foreign_first: bool,
        import: Import,
    }

    fn peer_doc() -> impl Strategy<Value = PeerDoc> {
        (
            proptest::sample::select(vec![MapRoot::Absent, MapRoot::Emptied, MapRoot::Holds]),
            proptest::option::of((foreign_root_kind(), proptest::bool::ANY)),
            proptest::bool::ANY,
            proptest::sample::select(vec![Import::Snapshot, Import::Updates]),
        )
            .prop_map(|(map, foreign, foreign_first, import)| PeerDoc {
                map,
                foreign,
                foreign_first,
                import,
            })
    }

    /// The peer doc of `case` with its roots under the name `root`;
    /// `write_map` writes the map root.
    fn write_peer(root: &str, case: PeerDoc, write_map: fn(&LoroDoc, MapRoot)) -> LoroDoc {
        let peer = LoroDoc::new();
        let foreign = |doc: &LoroDoc| {
            if let Some((kind, emptied)) = case.foreign {
                kind.plant(doc, root).unwrap();
                if emptied {
                    doc.commit();
                    kind.empty(doc, root).unwrap();
                }
            }
        };
        if case.foreign_first {
            foreign(&peer);
            peer.commit();
        }
        write_map(&peer, case.map);
        peer.commit();
        if !case.foreign_first {
            foreign(&peer);
        }
        peer.commit();
        peer
    }

    fn import(local: &LoroDoc, peer: &LoroDoc, import: Import) {
        let mode = match import {
            Import::Snapshot => loro::ExportMode::Snapshot,
            Import::Updates => loro::ExportMode::all_updates(),
        };
        local.import(&peer.export(mode).unwrap()).unwrap();
    }

    fn write_map(doc: &LoroDoc, map: MapRoot) {
        if let MapRoot::Absent = map {
            return;
        }
        let root = doc.get_map(ROOT);
        crate::mergeable_child::ensure_map(&root, "k1")
            .unwrap()
            .insert("title", "one")
            .unwrap();
        if let MapRoot::Emptied = map {
            doc.commit();
            root.delete("k1").unwrap();
        }
    }

    fn store_roots(doc: &LoroDoc) -> BTreeSet<String> {
        let LoroValue::Map(flat) = doc.with_state(|s| s.get_all_container_value_flat()) else {
            unreachable!("the flat state of a doc is a map")
        };
        flat.keys()
            .filter(|k| k.starts_with("cid:root-"))
            .cloned()
            .collect()
    }

    /// A peer doc as the sync controller meets it: imported into this peer's
    /// doc, its changed entities read from the import event.
    fn check_import(case: PeerDoc) {
        let peer = write_peer(ROOT, case, write_map);
        let local = LoroDoc::new();
        let changed = Arc::new(Mutex::new(BTreeSet::new()));
        let sink = changed.clone();
        let _sub = local.subscribe_root(Arc::new(move |event| {
            sink.lock().unwrap().extend(changed_entities(&event));
        }));
        import(&local, &peer, case.import);
        let changed = changed.lock().unwrap().clone();

        let roots_before = store_roots(&local);
        let deep_before = local.get_deep_value();
        let version_before = local.oplog_vv();

        let (rows, unreadable) = read_changed_rows(&local, &changed);
        assert!(unreadable.is_empty(), "{unreadable:?}");
        let entity = EntityName::parse_named("gen_t").unwrap();
        assert_eq!(entity_root_name(&entity), ROOT);
        let read = read_entity(&local, ROOT, &entity, "k1").unwrap();

        let title = |fields: &StorageEntity| fields.get("title").cloned();
        match case.map {
            MapRoot::Holds => {
                let key = (ROOT.to_string(), "k1".to_string());
                assert!(
                    changed.contains(&key),
                    "the import names {key:?}: {changed:?}"
                );
                let row = &rows[&entity];
                assert_eq!(row.len(), 1, "{rows:?}");
                assert_eq!(row[0].0, "gen-t:k1");
                assert_eq!(
                    row[0].1.as_ref().and_then(title),
                    Some(Value::String("one".into())),
                    "{rows:?}"
                );
                let read = read.expect("the map holds k1");
                assert!(read.live);
                assert_eq!(title(&read.fields), Some(Value::String("one".into())));
            }
            MapRoot::Emptied | MapRoot::Absent => {
                assert!(
                    rows.values().flatten().all(|(_, row)| row.is_none()),
                    "{rows:?}"
                );
                assert!(read.is_none());
            }
        }

        local.commit();
        assert_eq!(local.oplog_vv(), version_before, "a read writes nothing");
        assert_eq!(
            local.get_deep_value(),
            deep_before,
            "a read changes no value"
        );
        let map_id = ContainerID::new_root(ROOT, ContainerType::Map).to_string();
        let new_roots: Vec<_> = store_roots(&local)
            .difference(&roots_before)
            .cloned()
            .collect();
        assert!(
            new_roots.is_empty() || new_roots == [map_id.clone()],
            "a read registers no root but the map: {new_roots:?}"
        );
        if roots_before.contains(&map_id) || case.foreign.is_none() {
            assert!(new_roots.is_empty(), "{new_roots:?}");
        }
    }

    // Fixed case: a non-empty list root written after the map, so the map's
    // name resolves to the list on import.
    #[test]
    fn a_list_root_under_an_entity_map_name_leaves_the_rows_readable() {
        check_import(PeerDoc {
            map: MapRoot::Holds,
            foreign: Some((ForeignRootKind::List, false)),
            foreign_first: false,
            import: Import::Snapshot,
        });
    }

    proptest::proptest! {
        #[test]
        fn an_imported_root_of_another_kind_leaves_the_map_rows_readable(case in peer_doc()) {
            check_import(case);
        }
    }

    fn write_type_map(doc: &LoroDoc, map: MapRoot) {
        if let MapRoot::Absent = map {
            return;
        }
        let root = doc.get_map(TYPE_DECLARATIONS_ROOT);
        root.insert("e0", "not json").unwrap();
        if let MapRoot::Emptied = map {
            doc.commit();
            root.delete("e0").unwrap();
        }
    }

    /// The boot read of a doc imported from a peer: the report names every
    /// root of another kind under the type declarations name once, whichever
    /// root the name resolves to, beside the map's own entries.
    fn check_boot_report(case: PeerDoc) {
        use holon_core::TypeWriteAuthority;

        let peer = write_peer(TYPE_DECLARATIONS_ROOT, case, write_type_map);
        let doc = Arc::new(LoroDocument::new("boot".to_string()).unwrap());
        doc.with_write(WriteOrigin::SyncImport, |txn| {
            import(txn, &peer, case.import);
            Ok(())
        })
        .unwrap();
        let state = || {
            doc.with_read(|d| Ok((d.oplog_vv(), d.get_deep_value())))
                .unwrap()
        };
        let (version_before, deep_before) = state();

        let authority = LoroTypeWriteAuthority::new(doc.clone(), None);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let keys = |stored: &StoredDefinitions| -> Vec<String> {
            stored.unreadable.iter().map(|u| u.key.clone()).collect()
        };
        let first = runtime.block_on(authority.stored_definitions()).unwrap();
        let second = runtime.block_on(authority.stored_definitions()).unwrap();

        let mut expected = Vec::new();
        if let Some((kind, emptied)) = case.foreign {
            let id = kind.root_id(TYPE_DECLARATIONS_ROOT).to_string();
            let named = first.unreadable.iter().find(|u| u.key == id);
            // The report names the roots the doc's state holds; an update
            // import whose ops on a root net to its empty value leaves no
            // state for a List, Text or Counter root.
            let held = !emptied || matches!(case.import, Import::Snapshot);
            if held || named.is_some() {
                let kind_name = format!("a {} root", kind.container_type());
                assert!(
                    named.is_some_and(|u| u.error.contains(&kind_name)),
                    "{id} is named as {kind_name}: {:?}",
                    first.unreadable
                );
                expected.push(id);
            }
        }
        if let MapRoot::Holds = case.map {
            expected.push("e0".to_string());
        }
        expected.sort();
        assert_eq!(keys(&first), expected, "{:?}", first.unreadable);
        assert_eq!(keys(&second), expected, "a second boot read names the same");
        assert!(first.readable.is_empty(), "{:?}", first.readable);

        doc.with_write(WriteOrigin::SyncImport, |_| Ok(())).unwrap();
        let (version_after, deep_after) = state();
        assert_eq!(
            version_after, version_before,
            "the boot read writes nothing"
        );
        assert_eq!(deep_after, deep_before, "the boot read changes no value");
    }

    // Fixed cases: the map wins the name over a list root written before it,
    // or over an emptied one written after it; a counter arrives as updates.
    #[test]
    fn the_boot_report_names_a_root_of_another_kind_that_the_map_hides() {
        for (foreign, foreign_first, import) in [
            ((ForeignRootKind::List, false), true, Import::Snapshot),
            ((ForeignRootKind::List, true), false, Import::Snapshot),
            ((ForeignRootKind::Counter, false), true, Import::Updates),
        ] {
            check_boot_report(PeerDoc {
                map: MapRoot::Holds,
                foreign: Some(foreign),
                foreign_first,
                import,
            });
        }
    }

    proptest::proptest! {
        #[test]
        fn the_boot_report_names_every_root_of_another_kind_once(case in peer_doc()) {
            check_boot_report(case);
        }
    }

    /// A person as one device holds it: whether it is live, its email, a
    /// property, and the time of its stamp.
    type HeldPerson = (bool, Option<u8>, Option<u8>, Option<u8>);

    fn hold(doc: &LoroDocument, persons: &[Option<HeldPerson>]) {
        doc.with_write(WriteOrigin::BlockOps, |txn| {
            let store = txn.get_map("entity:person");
            for (n, person) in persons.iter().enumerate() {
                let Some((live, email, nickname, at)) = person else {
                    continue;
                };
                let row = crate::mergeable_child::ensure_map(&store, &format!("p{n}"))?;
                let bag = crate::mergeable_child::ensure_map(&row, WriteSchema::OVERFLOW_COLUMN)?;
                row.insert("role", "Painter")?;
                if let Some(email) = email {
                    row.insert("email", format!("{email}@example.org"))?;
                }
                if let Some(nickname) = nickname {
                    bag.insert("nickname", format!("\"{nickname}\""))?;
                }
                if let Some(at) = at {
                    let stamp = format!("{{\"at\":{at}}}");
                    bag.insert(holon_api::PROVENANCE_PROPERTY, stamp)?;
                }
                if !live {
                    row.insert(TOMBSTONE_KEY, "gone")?;
                }
            }
            Ok(())
        })
        .unwrap();
    }

    proptest::proptest! {
        /// A person reads "not added" only when the owner's version shows
        /// something else; the stamp is not shown.
        #[test]
        fn a_join_names_the_rows_that_look_different(
            persons in proptest::collection::vec(
                {
                    let cell = || proptest::option::of(0..2u8);
                    let held = move || {
                        let live = proptest::bool::weighted(0.8);
                        proptest::option::weighted(0.8, (live, cell(), cell(), cell()))
                    };
                    (held(), held())
                },
                0..6,
            ),
        ) {
            let (own, theirs): (Vec<_>, Vec<_>) = persons.iter().cloned().unzip();
            let own_doc = LoroDocument::new("own".to_string()).unwrap();
            let joined = LoroDocument::new("joined".to_string()).unwrap();
            hold(&own_doc, &own);
            hold(&joined, &theirs);
            let taken = take_over_typed(&own_doc, &joined).unwrap();
            let looks = |held: &Option<HeldPerson>| held.map(|(live, email, name, _)| (live, email, name));
            let wanted: Vec<String> = (persons.iter().enumerate())
                .filter(|(_, (own, theirs))| {
                    own.is_some_and(|own| own.0) && theirs.is_some() && looks(own) != looks(theirs)
                })
                .map(|(n, _)| format!("person:p{n}"))
                .collect();
            proptest::prop_assert_eq!(taken.kept_rows, wanted);
        }
    }

    proptest::proptest! {
        // `tsl_count` reads every text, so any string is a quantity text.
        #[test]
        fn a_quantity_column_keeps_its_original_text(text in ".*") {
            let format = holon_api::FieldFormat::named("tsl_count").unwrap();
            let cell = holon_api::QuantityCell::parse(format, text.clone()).unwrap();
            let stored = column_to_loro("count", &Value::Quantity(cell)).unwrap();
            proptest::prop_assert_eq!(column_from_loro(&stored), Some(Value::String(text)));
        }
    }
}
