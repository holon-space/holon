//! Operation log implementation for persistent undo/redo.
//!
//! This module provides `OperationLogStore`, which implements the
//! `OperationLogOperations` trait for persistent operation logging.
//!
//! The `operation` table it appends to is the today-side stub of the
//! append-only command outbox specified in
//! `docs/Architecture/Replication.md`, section "The durable form of this
//! channel (offline, future)"; its reader arrives with offline support.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use holon_api::Operation;
use holon_api::Value;
use holon_core::OperationLogEntry;
use holon_core::OperationLogOperations;
use holon_core::OperationStatus;
use holon_core::UndoAction;
use tracing::debug;
use tracing::info;
use tracing::warn;

use crate::storage::DbHandle;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Persistent operation log store backed by DbHandle.
///
/// Stores operations in the `operations` table and provides
/// undo/redo candidate queries.
pub struct OperationLogStore {
    db_handle: DbHandle,
    max_log_size: usize,
}

impl OperationLogStore {
    /// Create a new operation log store.
    pub fn new(db_handle: DbHandle) -> Self {
        Self {
            db_handle,
            max_log_size: 100,
        }
    }

    /// Create a new operation log store with custom max size.
    pub fn with_max_size(db_handle: DbHandle, max_log_size: usize) -> Self {
        Self {
            db_handle,
            max_log_size,
        }
    }

    /// Initialize the operations table schema.
    pub async fn initialize_schema(&self) -> Result<()> {
        let td = OperationLogEntry::type_definition();
        let create_table_sql = td.to_create_table_sql();
        let index_sqls = td.to_index_sql();

        debug!("Creating operations table: {}", create_table_sql);
        self.db_handle
            .execute_ddl(&create_table_sql)
            .await
            .map_err(|e| format!("Failed to create operations table: {}", e))?;

        for index_sql in index_sqls {
            debug!("Creating index: {}", index_sql);
            self.db_handle
                .execute_ddl(&index_sql)
                .await
                .map_err(|e| format!("Failed to create index: {}", e))?;
        }

        info!("Operation log schema initialized");
        Ok(())
    }

    /// Rewrite every stored row whose `operation` or `inverse` names an op of
    /// `descriptors` to the form the dispatcher hands the log: each
    /// [`holon_api::OperationParam::secret`] param holds
    /// [`holon_api::REDACTED`]. Returns how many rows changed, and logs it.
    ///
    /// A column that is no operation JSON is an Err naming the row when the
    /// row's own op has a secret param; any other such row is kept as it is
    /// and named in a warning. Every row is read before the first write, so a
    /// refused rewrite changes no row.
    pub async fn redact_stored_secrets(
        &self,
        descriptors: &[holon_api::OperationDescriptor],
    ) -> Result<usize> {
        let rows = self
            .db_handle
            .query(
                "SELECT id, operation, inverse, entity_name, op_name FROM operation ORDER BY id",
                HashMap::new(),
            )
            .await
            .map_err(|e| format!("Failed to read the operation log for redaction: {}", e))?;
        let marked = |entity: &str, op: &str| {
            descriptors
                .iter()
                .any(|d| d.entity_name == entity && d.name == op && d.has_secret_params())
        };
        let mut rewrites = Vec::new();
        let mut kept = Vec::new();
        for row in rows {
            let id = row
                .get("id")
                .and_then(|v| v.as_i64())
                .ok_or("an operation row has no integer id")?;
            let text = |column: &str| match row.get(column) {
                Some(Value::String(text)) => Ok(text.clone()),
                other => Err(format!("operation row {id}: {column} is {other:?}")),
            };
            let operation = text("operation")?;
            let (entity_name, op_name) = (text("entity_name")?, text("op_name")?);
            let inverse = match row.get("inverse") {
                None | Some(Value::Null) => None,
                Some(_) => Some(text("inverse")?),
            };
            let new_operation = redact_operation_json(&operation, descriptors)
                .map_err(|e| format!("operation column: {e}"));
            let new_inverse = match &inverse {
                Some(json) => redact_operation_json(json, descriptors)
                    .map_err(|e| format!("inverse column: {e}")),
                None => Ok(None),
            };
            let (new_operation, new_inverse) = match (new_operation, new_inverse) {
                (Ok(operation), Ok(inverse)) => (operation, inverse),
                (Err(e), _) | (_, Err(e)) if marked(&entity_name, &op_name) => {
                    return Err(
                        format!("operation row {id} of {entity_name}.{op_name}, {e}").into(),
                    );
                }
                _ => {
                    kept.push(id);
                    continue;
                }
            };
            if new_operation.is_none() && new_inverse.is_none() {
                continue;
            }
            rewrites.push((
                id,
                HashMap::from([
                    ("id".to_string(), Value::Integer(id)),
                    (
                        "operation".to_string(),
                        Value::String(new_operation.unwrap_or(operation)),
                    ),
                    (
                        "inverse".to_string(),
                        new_inverse
                            .or(inverse)
                            .map(Value::String)
                            .unwrap_or(Value::Null),
                    ),
                ]),
            ));
        }
        if !kept.is_empty() {
            warn!(
                "Kept stored operation rows {kept:?} as they are: a column holds no operation JSON and the row's op has no secret param"
            );
        }
        let changed = rewrites.len();
        for (id, params) in rewrites {
            self.db_handle
                .query(
                    "UPDATE operation SET operation = $operation, inverse = $inverse WHERE id = $id",
                    params,
                )
                .await
                .map_err(|e| format!("Failed to rewrite operation row {id}: {e}"))?;
        }
        info!("Redacted secret params in {changed} stored operation row(s)");
        Ok(changed)
    }

    /// Trim old operations if we're over the max size.
    async fn trim_if_needed(&self) -> Result<()> {
        let count_result = self
            .db_handle
            .query("SELECT COUNT(*) as count FROM operation", HashMap::new())
            .await
            .map_err(|e| format!("Failed to count operations: {}", e))?;

        let count = count_result
            .first()
            .and_then(|row| row.get("count"))
            .and_then(|v| v.as_i64())
            .expect("COUNT(*) query must return a numeric result") as usize;

        if count > self.max_log_size {
            let to_delete = count - self.max_log_size;
            debug!(
                "Trimming {} old operations (current: {}, max: {})",
                to_delete, count, self.max_log_size
            );

            // Delete oldest entries (lowest IDs)
            let delete_sql = format!(
                "DELETE FROM operation WHERE id IN (
                    SELECT id FROM operation ORDER BY id ASC LIMIT {}
                )",
                to_delete
            );

            self.db_handle
                .query(&delete_sql, HashMap::new())
                .await
                .map_err(|e| format!("Failed to trim old operations: {}", e))?;
        }

        Ok(())
    }
}

/// The stored JSON of one [`Operation`] with its secret params redacted by
/// each descriptor of its op, or `None` when it holds no secret param to
/// redact.
fn redact_operation_json(
    json: &str,
    descriptors: &[holon_api::OperationDescriptor],
) -> Result<Option<String>> {
    let mut operation: Operation = serde_json::from_str(json)?;
    let matching: Vec<_> = descriptors
        .iter()
        .filter(|d| d.entity_name == operation.entity_name && d.name == operation.op_name)
        .collect();
    let before = operation.params.clone();
    for descriptor in matching {
        descriptor.redact_secrets(&mut operation.params);
    }
    if operation.params == before {
        return Ok(None);
    }
    Ok(Some(serde_json::to_string(&operation)?))
}

#[async_trait]
impl OperationLogOperations for OperationLogStore {
    async fn log_operation(&self, operation: Operation, inverse: UndoAction) -> Result<i64> {
        let entry = OperationLogEntry::new(operation, inverse.into_option())?;

        // Clear redo stack (new operation invalidates redo history)
        self.clear_redo_stack().await?;

        // INSERT RETURNING id: combines insert + get ID in one round-trip.
        // Saves 1 SQL query vs separate INSERT + SELECT last_insert_rowid().
        let insert_sql = "INSERT INTO operation (operation, inverse, status, created_at, \
                          display_name, entity_name, op_name)
                          VALUES ($operation, $inverse, $status, $created_at, $display_name, \
                          $entity_name, $op_name)
                          RETURNING id";

        let mut params = HashMap::new();
        params.insert(
            "operation".to_string(),
            Value::String(entry.operation.clone()),
        );
        params.insert(
            "inverse".to_string(),
            entry
                .inverse
                .as_ref()
                .map(|s| Value::String(s.clone()))
                .unwrap_or(Value::Null),
        );
        params.insert("status".to_string(), Value::String(entry.status.clone()));
        params.insert("created_at".to_string(), Value::Integer(entry.created_at));
        params.insert(
            "display_name".to_string(),
            Value::String(entry.display_name.clone()),
        );
        params.insert(
            "entity_name".to_string(),
            Value::String(entry.entity_name.clone()),
        );
        params.insert("op_name".to_string(), Value::String(entry.op_name.clone()));

        let id_result = self
            .db_handle
            .query(insert_sql, params)
            .await
            .map_err(|e| format!("Failed to insert operation log entry: {}", e))?;

        let id = id_result
            .first()
            .and_then(|row| row.get("id"))
            .and_then(|v| v.as_i64())
            .ok_or("Failed to get inserted operation ID from RETURNING clause")?;

        // Amortize trim: only check every 10th operation to avoid per-op
        // COUNT(*).
        if id % 10 == 0 {
            self.trim_if_needed().await?;
        }

        debug!("Logged operation {} with id {}", entry.display_name, id);
        Ok(id)
    }

    async fn mark_undone(&self, id: i64) -> Result<()> {
        let sql = "UPDATE operation SET status = $status WHERE id = $id";
        let mut params = HashMap::new();
        params.insert(
            "status".to_string(),
            Value::String(OperationStatus::Undone.as_str().to_string()),
        );
        params.insert("id".to_string(), Value::Integer(id));

        self.db_handle
            .query(sql, params)
            .await
            .map_err(|e| format!("Failed to mark operation as undone: {}", e))?;

        debug!("Marked operation {} as undone", id);
        Ok(())
    }

    async fn mark_redone(&self, id: i64) -> Result<()> {
        let sql = "UPDATE operation SET status = $status WHERE id = $id";
        let mut params = HashMap::new();
        params.insert(
            "status".to_string(),
            Value::String(OperationStatus::PendingSync.as_str().to_string()),
        );
        params.insert("id".to_string(), Value::Integer(id));

        self.db_handle
            .query(sql, params)
            .await
            .map_err(|e| format!("Failed to mark operation as redone: {}", e))?;

        debug!("Marked operation {} as redone", id);
        Ok(())
    }

    async fn clear_redo_stack(&self) -> Result<()> {
        let sql = "UPDATE operation SET status = $new_status WHERE status = $old_status";
        let mut params = HashMap::new();
        params.insert(
            "new_status".to_string(),
            Value::String(OperationStatus::Cancelled.as_str().to_string()),
        );
        params.insert(
            "old_status".to_string(),
            Value::String(OperationStatus::Undone.as_str().to_string()),
        );

        self.db_handle
            .query(sql, params)
            .await
            .map_err(|e| format!("Failed to clear redo stack: {}", e))?;

        debug!("Cleared redo stack");
        Ok(())
    }

    fn max_log_size(&self) -> usize {
        self.max_log_size
    }
}

/// Observer that logs operations to the persistent OperationLogStore.
///
/// This observer implements OperationObserver and delegates to
/// OperationLogStore. It observes all operations (entity_filter = "*") and logs
/// them for undo/redo.
pub struct OperationLogObserver {
    store: Arc<OperationLogStore>,
}

impl OperationLogObserver {
    /// Create a new operation log observer wrapping the given store.
    pub fn new(store: Arc<OperationLogStore>) -> Self {
        Self { store }
    }
}

use holon_core::OperationObserver;

#[async_trait]
impl OperationObserver for OperationLogObserver {
    fn entity_filter(&self) -> &str {
        "*" // Observe all entities for undo/redo
    }

    async fn on_operation_executed(
        &self,
        operation: &holon_api::Operation,
        undo_action: &UndoAction,
    ) {
        if let Err(e) = self
            .store
            .log_operation(operation.clone(), undo_action.clone())
            .await
        {
            tracing::error!("Failed to log operation for undo: {}", e);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::storage::turso::TursoBackend;

    async fn make_db_handle() -> DbHandle {
        let (_backend, db_handle) = TursoBackend::new_in_memory()
            .await
            .expect("Failed to create backend");
        db_handle
    }

    #[tokio::test]
    async fn test_operation_log_store_basic() {
        let db_handle = make_db_handle().await;
        let store = OperationLogStore::new(db_handle.clone());
        store
            .initialize_schema()
            .await
            .expect("Failed to initialize schema");

        let op = Operation::new(
            "test-entity",
            "test_op",
            "Test Operation",
            HashMap::from([("id".to_string(), Value::String("123".to_string()))]),
        );
        let inverse = Operation::new(
            "test-entity",
            "test_op_inverse",
            "Undo Test Operation",
            HashMap::from([("id".to_string(), Value::String("123".to_string()))]),
        );

        let id = store
            .log_operation(op, UndoAction::Undo(inverse))
            .await
            .expect("Failed to log operation");
        assert!(id > 0);

        let result = db_handle
            .query(
                "SELECT * FROM operation WHERE id = $id",
                HashMap::from([("id".to_string(), Value::Integer(id))]),
            )
            .await
            .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(
            result[0].get("display_name").and_then(|v| v.as_string()),
            Some("Test Operation")
        );
        assert_eq!(
            result[0].get("status").and_then(|v| v.as_string()),
            Some("pending_sync")
        );
    }

    #[tokio::test]
    async fn test_mark_undone_and_redone() {
        let db_handle = make_db_handle().await;
        let store = OperationLogStore::new(db_handle.clone());
        store
            .initialize_schema()
            .await
            .expect("Failed to initialize schema");

        let op = Operation::new("test", "op1", "Op 1", HashMap::new());
        let id = store
            .log_operation(op, UndoAction::DeclaredIrreversible("test op"))
            .await
            .unwrap();

        store.mark_undone(id).await.unwrap();

        let result = db_handle
            .query(
                "SELECT status FROM operation WHERE id = $id",
                HashMap::from([("id".to_string(), Value::Integer(id))]),
            )
            .await
            .unwrap();
        assert_eq!(
            result[0].get("status").and_then(|v| v.as_string()),
            Some("undone")
        );

        store.mark_redone(id).await.unwrap();

        let result = db_handle
            .query(
                "SELECT status FROM operation WHERE id = $id",
                HashMap::from([("id".to_string(), Value::Integer(id))]),
            )
            .await
            .unwrap();
        assert_eq!(
            result[0].get("status").and_then(|v| v.as_string()),
            Some("pending_sync")
        );
    }

    #[tokio::test]
    async fn test_clear_redo_stack_on_new_operation() {
        let db_handle = make_db_handle().await;
        let store = OperationLogStore::new(db_handle.clone());
        store
            .initialize_schema()
            .await
            .expect("Failed to initialize schema");

        let op1 = Operation::new("test", "op1", "Op 1", HashMap::new());
        let id1 = store
            .log_operation(op1, UndoAction::DeclaredIrreversible("test op"))
            .await
            .unwrap();

        store.mark_undone(id1).await.unwrap();

        let op2 = Operation::new("test", "op2", "Op 2", HashMap::new());
        store
            .log_operation(op2, UndoAction::DeclaredIrreversible("test op"))
            .await
            .unwrap();

        let result = db_handle
            .query(
                "SELECT status FROM operation WHERE id = $id",
                HashMap::from([("id".to_string(), Value::Integer(id1))]),
            )
            .await
            .unwrap();
        assert_eq!(
            result[0].get("status").and_then(|v| v.as_string()),
            Some("cancelled")
        );
    }

    #[tokio::test]
    async fn test_trim_old_operations() {
        let db_handle = make_db_handle().await;
        let store = OperationLogStore::with_max_size(db_handle.clone(), 5);
        store
            .initialize_schema()
            .await
            .expect("Failed to initialize schema");

        for i in 0..10 {
            let op = Operation::new(
                "test",
                format!("op{}", i),
                format!("Op {}", i),
                HashMap::new(),
            );
            store
                .log_operation(op, UndoAction::DeclaredIrreversible("test op"))
                .await
                .unwrap();
        }

        let count_result = db_handle
            .query("SELECT COUNT(*) as count FROM operation", HashMap::new())
            .await
            .unwrap();
        let count = count_result
            .first()
            .and_then(|row| row.get("count"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        assert_eq!(count, 5);
    }

    #[tokio::test]
    async fn test_operations_survive_new_store_instance() {
        let db_handle = make_db_handle().await;

        {
            let store = OperationLogStore::new(db_handle.clone());
            store.initialize_schema().await.unwrap();

            let op = Operation::new("test", "op1", "Op 1", HashMap::new());
            let inverse = Operation::new("test", "op1_inv", "Undo Op 1", HashMap::new());
            store
                .log_operation(op, UndoAction::Undo(inverse))
                .await
                .unwrap();

            let op2 = Operation::new("test", "op2", "Op 2", HashMap::new());
            store
                .log_operation(op2, UndoAction::DeclaredIrreversible("test op"))
                .await
                .unwrap();
        }

        let store2 = OperationLogStore::new(db_handle.clone());
        store2.initialize_schema().await.unwrap();

        let result = db_handle
            .query("SELECT COUNT(*) as count FROM operation", HashMap::new())
            .await
            .unwrap();
        let count = result
            .first()
            .and_then(|row| row.get("count"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        assert_eq!(count, 2, "Operations should persist across store instances");

        let ops = db_handle
            .query(
                "SELECT inverse FROM operation ORDER BY id ASC LIMIT 1",
                HashMap::new(),
            )
            .await
            .unwrap();
        let inverse_val = ops[0].get("inverse");
        assert!(
            inverse_val.is_some() && !matches!(inverse_val, Some(Value::Null)),
            "Inverse operation should persist across store instances, got: {:?}",
            inverse_val
        );
    }

    #[tokio::test]
    async fn test_trim_does_not_remove_undone_operations() {
        let db_handle = make_db_handle().await;
        let store = OperationLogStore::with_max_size(db_handle.clone(), 3);
        store.initialize_schema().await.unwrap();

        let mut ids = Vec::new();
        for i in 0..3 {
            let op = Operation::new(
                "test",
                format!("op{}", i),
                format!("Op {}", i),
                HashMap::new(),
            );
            let inverse = Operation::new(
                "test",
                format!("op{}_inv", i),
                format!("Undo Op {}", i),
                HashMap::new(),
            );
            let id = store
                .log_operation(op, UndoAction::Undo(inverse))
                .await
                .unwrap();
            ids.push(id);
        }

        store.mark_undone(ids[2]).await.unwrap();

        let op = Operation::new("test", "op_new", "New Op", HashMap::new());
        store
            .log_operation(op, UndoAction::DeclaredIrreversible("test op"))
            .await
            .unwrap();

        let result = db_handle
            .query(
                "SELECT status FROM operation WHERE id = $id",
                HashMap::from([("id".to_string(), Value::Integer(ids[2]))]),
            )
            .await
            .unwrap();
        assert_eq!(
            result[0].get("status").and_then(|v| v.as_string()),
            Some("cancelled"),
            "Undone operation should be cancelled after new operation"
        );
    }

    #[tokio::test]
    async fn test_concurrent_log_operations_all_persist() {
        let db_handle = make_db_handle().await;
        let store = Arc::new(OperationLogStore::new(db_handle.clone()));
        store.initialize_schema().await.unwrap();

        let mut handles = Vec::new();
        for i in 0..10 {
            let store_clone = store.clone();
            handles.push(tokio::spawn(async move {
                let op = Operation::new(
                    "test",
                    format!("op{}", i),
                    format!("Op {}", i),
                    HashMap::new(),
                );
                store_clone
                    .log_operation(op, UndoAction::DeclaredIrreversible("test op"))
                    .await
                    .unwrap()
            }));
        }

        for handle in handles {
            handle.await.unwrap();
        }

        let result = db_handle
            .query("SELECT COUNT(*) as count FROM operation", HashMap::new())
            .await
            .unwrap();
        let count = result
            .first()
            .and_then(|row| row.get("count"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        assert_eq!(count, 10, "All concurrent operations should persist");
    }

    pub(crate) mod secret_params {
        use std::sync::Mutex;

        use holon_api::OperationDescriptor;
        use holon_api::OperationParam;
        use holon_api::REDACTED;
        use holon_api::Secret;
        use holon_api::StorageEntity;
        use holon_core::OperationObserver;
        use holon_core::OperationProvider;
        use holon_core::OperationResult;
        use proptest::prelude::*;

        use super::*;
        use crate::api::operation_dispatcher::OperationDispatcher;

        pub(crate) const ENTITY: &str = "vault";
        /// Irreversible, as an op with a secret param must be.
        pub(crate) const MARKED_OP: &str = "pair_with_owner";
        /// Wrongly reversible: answers with itself as its inverse.
        const REVERSIBLE_MARKED_OP: &str = "rejoin";
        /// Unmarked, but answers with a [`MARKED_OP`] as its inverse.
        const UNDONE_BY_MARKED_OP: &str = "leave";
        /// Answers with an inverse that no descriptor describes.
        const UNDONE_BY_UNKNOWN_OP: &str = "drift";
        const UNKNOWN_OP: &str = "vanish";
        const PLAIN_OP: &str = "note";

        /// One drawn param: a marked one holds a generated credential, an
        /// unmarked one any text or integer.
        #[derive(Clone)]
        pub(crate) enum Drawn {
            Marked(String),
            Text(String),
            Number(i64),
        }

        /// A failing case prints a credential by its length only.
        impl std::fmt::Debug for Drawn {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                match self {
                    Drawn::Marked(secret) => write!(f, "Marked(<{} chars>)", secret.len()),
                    Drawn::Text(text) => write!(f, "Text({text:?})"),
                    Drawn::Number(n) => write!(f, "Number({n})"),
                }
            }
        }

        impl Drawn {
            fn value(&self) -> Value {
                match self {
                    Drawn::Marked(text) | Drawn::Text(text) => Value::String(text.clone()),
                    Drawn::Number(n) => Value::Integer(*n),
                }
            }
        }

        fn drawn_params() -> impl Strategy<Value = Vec<Drawn>> {
            let one = prop_oneof![
                "[A-Za-z0-9+/=]{16,64}".prop_map(|s| Drawn::Marked(format!("cred-{s}"))),
                any::<String>().prop_map(Drawn::Text),
                any::<i64>().prop_map(Drawn::Number),
            ];
            prop::collection::vec(one, 1..6)
        }

        fn name(i: usize) -> String {
            format!("p{i}")
        }

        pub(crate) fn descriptor(op: &str, drawn: &[Drawn]) -> OperationDescriptor {
            // Odd-numbered params are optional, so both lists carry marks.
            let (optional_params, required_params): (Vec<_>, Vec<_>) = drawn
                .iter()
                .enumerate()
                .map(|(i, d)| match d {
                    Drawn::Marked(_) => {
                        OperationParam::of_type::<Secret<String>>(&name(i), ENTITY, None)
                    }
                    Drawn::Text(_) => OperationParam::of_type::<String>(&name(i), ENTITY, None),
                    Drawn::Number(_) => OperationParam::of_type::<i64>(&name(i), ENTITY, None),
                })
                .enumerate()
                .partition(|(i, _)| i % 2 == 1);
            let required_params = required_params.into_iter().map(|(_, p)| p).collect();
            let optional_params = optional_params.into_iter().map(|(_, p)| p).collect();
            OperationDescriptor {
                entity_name: ENTITY.into(),
                entity_short_name: ENTITY.to_string(),
                id_column: "id".to_string(),
                name: op.to_string(),
                display_name: op.to_string(),
                description: String::new(),
                required_params,
                optional_params,
                affected_fields: vec![],
                target_scope: holon_api::TargetScope::Block,
                boundary_behavior: holon_api::BoundaryBehavior::Unclassified,
                menu_exposure: holon_api::MenuExposure::NotListed {
                    surface: holon_api::NonMenuSurface::Test,
                },
                trigger: None,
                bound_params: Default::default(),
                marking_delta: holon_api::marking::MarkingDelta::Undeclared,
                guard: holon_api::pattern::OpGuard::None,
                arcs: holon_api::arcs::TransitionArcs::Undeclared,
            }
        }

        fn params_of(drawn: &[Drawn]) -> HashMap<String, Value> {
            drawn
                .iter()
                .enumerate()
                .map(|(i, d)| (name(i), d.value()))
                .collect()
        }

        /// Answers each op by its name: see [`MARKED_OP`],
        /// [`REVERSIBLE_MARKED_OP`], [`UNDONE_BY_MARKED_OP`] and
        /// [`UNDONE_BY_UNKNOWN_OP`].
        pub(crate) struct EchoProvider(pub(crate) Vec<OperationDescriptor>);

        #[async_trait]
        impl OperationProvider for EchoProvider {
            fn operations(&self) -> Vec<OperationDescriptor> {
                self.0.clone()
            }

            async fn execute_operation(
                &self,
                entity_name: &holon_api::EntityName,
                op_name: &str,
                params: StorageEntity,
            ) -> Result<OperationResult> {
                let params: HashMap<String, Value> = params
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.clone()))
                    .collect();
                let inverse =
                    |op: &str| Operation::new(entity_name.clone(), op, "", params.clone());
                Ok(match op_name {
                    MARKED_OP => {
                        OperationResult::declared_irreversible(vec![], "a test credential")
                    }
                    REVERSIBLE_MARKED_OP => OperationResult::new(vec![], inverse(op_name)),
                    UNDONE_BY_MARKED_OP => OperationResult::new(vec![], inverse(MARKED_OP)),
                    UNDONE_BY_UNKNOWN_OP => OperationResult::new(vec![], inverse(UNKNOWN_OP)),
                    other => panic!("the echo provider has no op {other}"),
                })
            }
        }

        /// What every observer can print of what it is handed.
        struct DebugRecorder(Mutex<Vec<String>>);

        #[async_trait]
        impl OperationObserver for DebugRecorder {
            fn entity_filter(&self) -> &str {
                "*"
            }

            async fn on_operation_executed(&self, operation: &Operation, undo: &UndoAction) {
                self.0
                    .lock()
                    .unwrap()
                    .push(format!("{operation:?} {undo:?}"));
            }
        }

        #[derive(Clone, Default)]
        pub(crate) struct Captured(Arc<Mutex<Vec<u8>>>);

        impl std::io::Write for Captured {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl Captured {
            pub(crate) fn text(&self) -> String {
                String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
            }
        }

        /// Every log line at every level, on this thread, while the guard
        /// lives.
        pub(crate) fn capture_logs() -> (Captured, tracing::subscriber::DefaultGuard) {
            let captured = Captured::default();
            let writer = captured.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish();
            (captured, tracing::subscriber::set_default(subscriber))
        }

        pub(crate) fn holds(text: &str, secret: &str) -> bool {
            let quoted = serde_json::to_string(secret).unwrap();
            text.contains(secret) || text.contains(&quoted[1..quoted.len() - 1])
        }

        /// A marked value never reaches a stored row, an observer's `Debug`
        /// or a log line; every unmarked value round-trips equal.
        fn assert_redacted(
            stored: &str,
            drawn: &[Drawn],
        ) -> std::result::Result<(), TestCaseError> {
            let op: Operation = serde_json::from_str(stored)
                .map_err(|e| TestCaseError::fail(format!("stored row is no Operation: {e}")))?;
            for (i, d) in drawn.iter().enumerate() {
                let got = op.params.get(&name(i));
                match d {
                    Drawn::Marked(secret) => {
                        prop_assert!(
                            got == Some(&Value::String(REDACTED.to_string())),
                            "{} holds no marker",
                            name(i)
                        );
                        prop_assert!(!holds(stored, secret), "{} is stored verbatim", name(i));
                    }
                    _ => prop_assert_eq!(got, Some(&d.value()), "{} changed", name(i)),
                }
            }
            Ok(())
        }

        fn runtime() -> tokio::runtime::Runtime {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        }

        async fn store() -> (DbHandle, Arc<OperationLogStore>) {
            let db_handle = make_db_handle().await;
            let store = Arc::new(OperationLogStore::new(db_handle.clone()));
            store.initialize_schema().await.unwrap();
            (db_handle, store)
        }

        async fn stored_rows(db_handle: &DbHandle) -> Vec<(String, Option<String>)> {
            db_handle
                .query(
                    "SELECT operation, inverse FROM operation ORDER BY id",
                    HashMap::new(),
                )
                .await
                .unwrap()
                .iter()
                .map(|row| {
                    (
                        row.get("operation")
                            .and_then(|v| v.as_string())
                            .unwrap()
                            .to_string(),
                        row.get("inverse")
                            .and_then(|v| v.as_string())
                            .map(str::to_string),
                    )
                })
                .collect()
        }

        /// The same op with every param unmarked.
        fn unmarked(drawn: &[Drawn]) -> Vec<Drawn> {
            drawn
                .iter()
                .map(|d| match d {
                    Drawn::Marked(text) => Drawn::Text(text.clone()),
                    other => other.clone(),
                })
                .collect()
        }

        fn dispatch_case(
            drawn: &[Drawn],
            shadowed: bool,
        ) -> std::result::Result<(), TestCaseError> {
            let mut descriptors = vec![descriptor(MARKED_OP, drawn)];
            if shadowed {
                descriptors.insert(0, descriptor(MARKED_OP, &unmarked(drawn)));
            }
            runtime().block_on(async {
                let (db_handle, store) = store().await;
                let recorder = Arc::new(DebugRecorder(Mutex::new(vec![])));
                let dispatcher = OperationDispatcher::with_observers(
                    vec![Arc::new(EchoProvider(descriptors))],
                    vec![
                        Arc::new(OperationLogObserver::new(store)) as Arc<dyn OperationObserver>,
                        recorder.clone(),
                    ],
                );
                let (logs, guard) = capture_logs();
                dispatcher
                    .execute_operation(
                        &ENTITY.into(),
                        MARKED_OP,
                        params_of(drawn)
                            .into_iter()
                            .map(|(k, v)| (k.into(), v))
                            .collect(),
                    )
                    .await
                    .unwrap();
                let rows = stored_rows(&db_handle).await;
                drop(guard);

                prop_assert_eq!(rows.len(), 1);
                let (operation, inverse) = &rows[0];
                assert_redacted(operation, drawn)?;
                prop_assert_eq!(inverse, &None);
                let printed = recorder.0.lock().unwrap().join("\n");
                let logs = logs.text();
                for d in drawn {
                    if let Drawn::Marked(secret) = d {
                        prop_assert!(
                            !holds(&printed, secret),
                            "an observer's Debug shows a secret"
                        );
                        prop_assert!(!holds(&logs, secret), "a log line shows a secret");
                    }
                }
                Ok(())
            })
        }

        /// One drawn stored row: its params, whether its op is marked, whether
        /// it sits in the inverse column, whether an unmarked descriptor of its
        /// op is listed before the marked one, and whether a column holds text
        /// that is no operation JSON: the `inverse` column of an inverse row,
        /// else the `operation` column.
        type StoredRow = (Vec<Drawn>, bool, bool, bool, bool);

        const CORRUPT: &str = "pbt-mark";

        /// A row of `op` whose `operation` column holds `CORRUPT`, or with
        /// `in_inverse` the op's JSON and `CORRUPT` in its `inverse` column.
        async fn store_corrupt_row(
            db_handle: &DbHandle,
            op: &str,
            drawn: &[Drawn],
            in_inverse: bool,
        ) -> i64 {
            let (operation, inverse) = if in_inverse {
                let op = Operation::new(ENTITY, op, "", params_of(drawn));
                (
                    serde_json::to_string(&op).unwrap(),
                    Value::String(CORRUPT.to_string()),
                )
            } else {
                (CORRUPT.to_string(), Value::Null)
            };
            let params = HashMap::from([
                ("operation".to_string(), Value::String(operation)),
                ("inverse".to_string(), inverse),
                ("op_name".to_string(), Value::String(op.to_string())),
                ("entity_name".to_string(), Value::String(ENTITY.to_string())),
            ]);
            db_handle
                .query(
                    "INSERT INTO operation (operation, inverse, status, created_at, \
                     display_name, entity_name, op_name) \
                     VALUES ($operation, $inverse, 'pending_sync', 0, '', $entity_name, $op_name) \
                     RETURNING id",
                    params,
                )
                .await
                .unwrap()[0]
                .get("id")
                .and_then(|v| v.as_i64())
                .unwrap()
        }

        fn rewrite_case(rows: &[StoredRow]) -> std::result::Result<(), TestCaseError> {
            runtime().block_on(async {
                let (db_handle, store) = store().await;
                let mut descriptors = vec![];
                let mut expected_changed = 0;
                let mut refused_row = None;
                let mut kept = vec![];
                for (i, (drawn, marked_op, as_inverse, shadowed, corrupt)) in
                    rows.iter().enumerate()
                {
                    let op = format!("{}{i}", if *marked_op { MARKED_OP } else { PLAIN_OP });
                    let secret_inside =
                        *marked_op && drawn.iter().any(|d| matches!(d, Drawn::Marked(_)));
                    if *shadowed {
                        descriptors.push(descriptor(&op, &unmarked(drawn)));
                    }
                    descriptors.push(if *marked_op {
                        descriptor(&op, drawn)
                    } else {
                        descriptor(&op, &[])
                    });
                    if *corrupt {
                        let id = store_corrupt_row(&db_handle, &op, drawn, *as_inverse).await;
                        if secret_inside {
                            refused_row.get_or_insert(id);
                        } else {
                            kept.push(id);
                        }
                        continue;
                    }
                    expected_changed += usize::from(secret_inside);
                    let logged = Operation::new(ENTITY, op.as_str(), "", params_of(drawn));
                    let (forward, inverse) = if *as_inverse {
                        (Operation::new(ENTITY, "plain", "", HashMap::new()), logged)
                    } else {
                        (logged, Operation::new(ENTITY, "plain", "", HashMap::new()))
                    };
                    store
                        .log_operation(forward, UndoAction::Undo(inverse))
                        .await
                        .unwrap();
                }

                let before = stored_rows(&db_handle).await;
                let count = |f: fn(&StoredRow) -> bool| rows.iter().filter(|r| f(r)).count();
                eprintln!(
                    "rewrite-tally rows={} as_inverse={} corrupt={} marked_op={} refused={}",
                    rows.len(),
                    count(|r| r.2),
                    count(|r| r.4),
                    count(|r| r.1),
                    refused_row.is_some()
                );
                let (logs, guard) = capture_logs();
                let result = store.redact_stored_secrets(&descriptors).await;
                drop(guard);
                if let Some(id) = refused_row {
                    let error = result.expect_err("a corrupt row of a marked op is refused");
                    prop_assert!(
                        error.to_string().contains(&format!("operation row {id}")),
                        "the refusal does not name row {}: {}",
                        id,
                        error
                    );
                    for (drawn, ..) in rows {
                        for d in drawn {
                            if let Drawn::Marked(secret) = d {
                                prop_assert!(!holds(&error.to_string(), secret));
                                prop_assert!(!holds(&logs.text(), secret));
                            }
                        }
                    }
                    prop_assert_eq!(
                        stored_rows(&db_handle).await,
                        before,
                        "a refused rewrite changed a row"
                    );
                    return Ok(());
                }
                let changed = result.unwrap();
                prop_assert_eq!(
                    changed,
                    expected_changed,
                    "the rewrite changed a row count other than the stored rows that hold a secret"
                );
                let logged = format!("Redacted secret params in {changed} stored operation row(s)");
                prop_assert!(logs.text().contains(&logged), "the count is not logged");
                let warned = format!("Kept stored operation rows {kept:?} as they are");
                prop_assert_eq!(
                    logs.text().contains(&warned),
                    !kept.is_empty(),
                    "the kept rows {:?} are not named once in the log",
                    kept
                );

                let stored = stored_rows(&db_handle).await;
                prop_assert_eq!(stored.len(), rows.len());
                for (((drawn, marked_op, as_inverse, _, corrupt), (operation, inverse)), earlier) in
                    rows.iter().zip(&stored).zip(&before)
                {
                    if *corrupt {
                        prop_assert_eq!(&(operation.clone(), inverse.clone()), earlier);
                        continue;
                    }
                    let column = if *as_inverse {
                        inverse.as_deref().unwrap()
                    } else {
                        operation.as_str()
                    };
                    if *marked_op {
                        assert_redacted(column, drawn)?;
                    } else {
                        let op: Operation = serde_json::from_str(column).unwrap();
                        prop_assert_eq!(op.params, params_of(drawn));
                    }
                }
                prop_assert_eq!(store.redact_stored_secrets(&descriptors).await.unwrap(), 0);
                Ok(())
            })
        }

        /// Explicit states the stored-row rewrite must hold for.
        #[test]
        fn the_stored_row_rewrite_redacts_marked_params_once_fixed_cases() {
            let marked = || vec![Drawn::Marked("cred-c3ludGhldGljLXJvdw".to_string())];
            let text = || vec![Drawn::Text("plain text".to_string())];
            rewrite_case(&[(marked(), true, false, true, false)]).unwrap();
            // A row that is no operation JSON, of an op without a mark: kept
            // as it is, and the rows around it are still redacted.
            rewrite_case(&[
                (text(), false, false, false, true),
                (marked(), true, false, false, false),
            ])
            .unwrap();
            // The same row of a marked op: refused, naming the row, and no
            // row changes, also the one before it that holds a secret.
            rewrite_case(&[
                (marked(), true, false, false, false),
                (marked(), true, false, false, true),
            ])
            .unwrap();
            // The same two cases in the `inverse` column.
            rewrite_case(&[(text(), false, true, false, true)]).unwrap();
            rewrite_case(&[(marked(), true, true, false, true)]).unwrap();
        }

        /// Explicit states the dispatch property must hold for.
        #[test]
        fn a_dispatched_marked_param_is_never_stored_logged_or_printed_fixed_cases() {
            let shadowed_by_an_unmarked_twin = vec![
                Drawn::Marked("cred-c3ludGhldGljLWZpeGVk".to_string()),
                Drawn::Text("plain".to_string()),
            ];
            dispatch_case(&shadowed_by_an_unmarked_twin, true).unwrap();
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(24))]

            /// Through the dispatch boundary: the descriptor's mark decides
            /// what the operation log, the observers and the log lines see,
            /// also when an unmarked descriptor of the same op is listed first.
            #[test]
            fn a_dispatched_marked_param_is_never_stored_logged_or_printed(
                drawn in drawn_params(),
                shadowed in any::<bool>(),
            ) {
                dispatch_case(&drawn, shadowed)?;
            }

            /// Rows written before the mark existed: the rewrite redacts every
            /// marked param in both columns, also when an unmarked descriptor
            /// of the same op is listed first; it counts and logs the rows it
            /// changed, keeps every other value and every row, and finds
            /// nothing left on a second run. A row that is no operation JSON
            /// stays as it is; of a marked op it is refused by its id, and then
            /// no row changes.
            #[test]
            fn the_stored_row_rewrite_redacts_marked_params_once(
                rows in prop::collection::vec(
                    (drawn_params(), any::<bool>(), any::<bool>(), any::<bool>(), any::<bool>()),
                    1..6,
                )
            ) {
                rewrite_case(&rows)?;
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(4))]

            /// A database an earlier version wrote holds its secrets verbatim;
            /// the first boot over it leaves only the marker and logs the count.
            #[test]
            fn a_boot_redacts_the_rows_an_earlier_version_stored(drawn in drawn_params()) {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("holon.db");
                let op = Operation::new(ENTITY, MARKED_OP, "", params_of(&drawn));
                runtime().block_on(async {
                    let db = TursoBackend::open_database(&path).unwrap();
                    let (cdc, _) = tokio::sync::broadcast::channel(16);
                    let (_backend, db_handle) = TursoBackend::new(db, cdc).unwrap();
                    let store = OperationLogStore::new(db_handle);
                    store.initialize_schema().await.unwrap();
                    store.log_operation(op.clone(), UndoAction::Undo(op)).await.unwrap();
                });

                let provider = Arc::new(EchoProvider(vec![descriptor(MARKED_OP, &drawn)]));
                let (logs, guard) = capture_logs();
                let rows = runtime().block_on(async {
                    let engine = crate::di::test_helpers::create_test_engine_with_providers(
                        path.clone(),
                        |module| module.with_operation_provider(provider),
                    )
                    .await
                    .unwrap();
                    stored_rows(engine.db_handle()).await
                });
                drop(guard);

                let marked_rows: Vec<_> = rows
                    .iter()
                    .filter(|(operation, _)| {
                        serde_json::from_str::<Operation>(operation).unwrap().op_name == MARKED_OP
                    })
                    .collect();
                prop_assert_eq!(marked_rows.len(), 1);
                let (operation, inverse) = marked_rows[0];
                assert_redacted(operation, &drawn)?;
                assert_redacted(inverse.as_deref().unwrap(), &drawn)?;
                let changed = usize::from(drawn.iter().any(|d| matches!(d, Drawn::Marked(_))));
                let logged = format!("Redacted secret params in {changed} stored operation row(s)");
                prop_assert!(logs.text().contains(&logged), "the boot does not log the count");
            }
        }

        fn with_a_mark() -> impl Strategy<Value = Vec<Drawn>> {
            (drawn_params(), "[A-Za-z0-9+/=]{16,64}").prop_map(|(mut drawn, s)| {
                drawn.push(Drawn::Marked(format!("cred-{s}")));
                drawn
            })
        }

        /// A user op that returns an inverse which a secret param touches, or
        /// which no descriptor describes: the engine answers Err naming the
        /// op, and no undo entry, stored row, error text or log line holds the
        /// secret.
        fn reversible_case(drawn: &[Drawn], op: &str) -> std::result::Result<(), TestCaseError> {
            let (descriptors, named) = match op {
                REVERSIBLE_MARKED_OP => (vec![descriptor(op, drawn)], format!("{ENTITY}.{op} ran")),
                UNDONE_BY_MARKED_OP => (
                    vec![
                        descriptor(op, &unmarked(drawn)),
                        descriptor(MARKED_OP, drawn),
                    ],
                    format!("{ENTITY}.{op} ran"),
                ),
                UNDONE_BY_UNKNOWN_OP => (
                    vec![descriptor(op, &unmarked(drawn))],
                    format!(
                        "{ENTITY}.{op} ran, but its operation log and undo entries were not \
                             written: {ENTITY}.{UNKNOWN_OP} has no descriptor"
                    ),
                ),
                other => panic!("no reversible case for {other}"),
            };
            let provider = Arc::new(EchoProvider(descriptors));
            let (logs, guard) = capture_logs();
            let (refused, can_undo, journal, rows) = runtime().block_on(async {
                let engine = crate::di::test_helpers::create_test_engine_with_providers(
                    ":memory:".into(),
                    |module| module.with_operation_provider(provider),
                )
                .await
                .unwrap();
                let refused = engine
                    .execute_operation(
                        &ENTITY.into(),
                        op,
                        params_of(drawn)
                            .into_iter()
                            .map(|(k, v)| (k.into(), v))
                            .collect(),
                        holon_api::OpOrigin::User,
                    )
                    .await
                    .map(|_| ())
                    .map_err(|e| format!("{e:#}"));
                let journal: Vec<String> = engine
                    .db_handle()
                    .query("SELECT state_json FROM undo_log", HashMap::new())
                    .await
                    .unwrap()
                    .iter()
                    .map(|row| {
                        row.get("state_json")
                            .and_then(|v| v.as_string())
                            .unwrap()
                            .to_string()
                    })
                    .collect();
                (
                    refused,
                    engine.can_undo().await,
                    journal,
                    stored_rows(engine.db_handle()).await,
                )
            });
            drop(guard);

            // The records come first, so a missing refusal shows what leaked.
            let logs = logs.text();
            for secret in drawn.iter().filter_map(|d| match d {
                Drawn::Marked(secret) => Some(secret),
                _ => None,
            }) {
                prop_assert!(
                    !journal.iter().any(|j| holds(j, secret)),
                    "the undo journal holds a secret"
                );
                for (operation, inverse) in &rows {
                    prop_assert!(
                        !holds(operation, secret),
                        "a stored operation holds a secret"
                    );
                    prop_assert!(
                        !inverse.as_deref().is_some_and(|i| holds(i, secret)),
                        "a stored inverse holds a secret"
                    );
                }
                prop_assert!(!holds(&logs, secret), "a log line shows a secret");
                if let Err(refusal) = &refused {
                    prop_assert!(!holds(refusal, secret), "the refusal shows a secret");
                }
            }
            prop_assert!(!can_undo, "the refused op is on the undo stack");
            let Err(refusal) = refused else {
                return Err(TestCaseError::fail(format!(
                    "{ENTITY}.{op} was not refused"
                )));
            };
            prop_assert!(refusal.contains(&named), "the refusal does not name the op");
            Ok(())
        }

        /// Explicit states the reversible-op property must hold for.
        #[test]
        fn a_reversible_op_with_a_secret_is_refused_before_any_record_fixed_cases() {
            let drawn = vec![Drawn::Marked("cred-c3ludGhldGljLXVuZG8".to_string())];
            reversible_case(&drawn, REVERSIBLE_MARKED_OP).unwrap();
            reversible_case(&drawn, UNDONE_BY_MARKED_OP).unwrap();
            reversible_case(&drawn, UNDONE_BY_UNKNOWN_OP).unwrap();
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn a_reversible_op_with_a_secret_is_refused_before_any_record(
                drawn in with_a_mark(),
                op in prop_oneof![
                    Just(REVERSIBLE_MARKED_OP),
                    Just(UNDONE_BY_MARKED_OP),
                    Just(UNDONE_BY_UNKNOWN_OP),
                ],
            ) {
                reversible_case(&drawn, op)?;
            }
        }

        #[test]
        fn a_secret_prints_and_serializes_only_the_marker() {
            let secret = Secret::new("cred-QUJDRA==".to_string());
            for shown in [
                format!("{secret:?}"),
                format!("{secret}"),
                serde_json::to_string(&secret).unwrap(),
            ] {
                assert!(!shown.contains("cred-QUJDRA=="), "{shown}");
                assert!(shown.contains(REDACTED), "{shown}");
            }
            assert_eq!(secret.expose(), "cred-QUJDRA==");
        }
    }
}
