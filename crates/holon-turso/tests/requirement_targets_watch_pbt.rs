//! A watch of `TASKS_WITH_TARGETS_SQL` delivers each transaction as one step:
//! no reader sees a task whose target is missing for a moment.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use holon_api::Value;
use holon_api::requires_sql::TASKS_WITH_TARGETS_SQL;
use holon_api::streaming::Change;
use holon_core::storage::StorageEntity;
use holon_turso::matview_manager::MatviewManager;
use proptest::prelude::*;
use tokio_stream::StreamExt;

use crate::antijoin_pbt::Mutation;
use crate::antijoin_pbt::StoredState;
use crate::antijoin_pbt::TODO;
use crate::antijoin_pbt::bid;
use crate::antijoin_pbt::block_schema;
use crate::antijoin_pbt::mutation_strategy;
use crate::antijoin_pbt::runtime;
use crate::antijoin_pbt::statement;

const DEADLINE: Duration = Duration::from_secs(5);
/// How long no batch comes after the last one of a transaction.
const SETTLED: Duration = Duration::from_millis(20);

const NO_STATE: StoredState = (None, None);
const DONE: StoredState = (Some("DONE"), None);

/// `None` = the target does not exist, `Some(None)` = it is no task.
type Target = Option<Option<String>>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Task {
    keyword: String,
    /// `None` = the row names no requirement.
    target: Option<Target>,
}

type Rows = BTreeMap<String, Task>;

#[derive(Default)]
struct Model {
    blocks: BTreeMap<u8, StoredState>,
    requires: BTreeSet<(u8, u8)>,
}

impl Model {
    /// `false` when the mutation changes nothing in the store.
    fn apply(&mut self, mutation: &Mutation) -> bool {
        match mutation {
            Mutation::SetBlock { id, state, .. } => {
                self.blocks.insert(*id, *state);
                true
            }
            Mutation::DeleteBlock { id } => self.blocks.remove(id).is_some(),
            Mutation::AddRequires { block, required } => self.requires.insert((*block, *required)),
            Mutation::RemoveRequires { block, required } => {
                self.requires.remove(&(*block, *required))
            }
            Mutation::AddTag { .. } | Mutation::RemoveTag { .. } => true,
        }
    }

    fn rows(&self) -> Rows {
        let target = |id| {
            let (keyword, _) = self.blocks.get(id)?;
            Some(keyword.map(str::to_string))
        };
        let mut rows = Rows::new();
        for (id, (keyword, _)) in &self.blocks {
            let Some(keyword) = keyword else { continue };
            let required: Vec<&u8> = self
                .requires
                .iter()
                .filter_map(|(block, required)| (block == id).then_some(required))
                .collect();
            let task = |target| Task {
                keyword: keyword.to_string(),
                target,
            };
            if required.is_empty() {
                rows.insert(key(&bid(*id), None), task(None));
            }
            for id_required in &required {
                rows.insert(
                    key(&bid(*id), Some(&bid(**id_required))),
                    task(Some(target(id_required))),
                );
            }
        }
        rows
    }
}

fn key(block: &str, required: Option<&str>) -> String {
    format!("{block} {required:?}")
}

fn task(row: &StorageEntity) -> Task {
    Task {
        keyword: text(row, "task_state").unwrap(),
        target: text(row, "required_id")
            .map(|_| text(row, "target_id").map(|_| text(row, "target_state"))),
    }
}

/// `None` for NULL.
fn text(row: &StorageEntity, column: &str) -> Option<String> {
    match row.get(column) {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Null) => None,
        other => panic!("{column}: unexpected {other:?}"),
    }
}

fn keyed(row: &StorageEntity) -> (String, Task) {
    let block = text(row, "task_id").unwrap();
    (key(&block, text(row, "required_id").as_deref()), task(row))
}

fn shown(rows: &BTreeMap<String, (String, Task)>) -> Rows {
    let shown: Rows = rows.values().cloned().collect();
    assert_eq!(
        shown.len(),
        rows.len(),
        "one requirement in two rows: {rows:?}"
    );
    shown
}

/// Runs `before`, starts the watch, then runs each transaction and compares
/// what the watch shows after each batch with the model.
async fn check(before: &[Mutation], transactions: &[Vec<Mutation>]) {
    let handle = block_schema().await;
    let mut model = Model::default();
    for mutation in before {
        if model.apply(mutation) {
            let (sql, params) = statement(mutation);
            handle.execute(&sql, params).await.unwrap();
        }
    }
    let manager = MatviewManager::new(handle.clone(), Arc::new(tokio::sync::Mutex::new(())));
    let mut watch = manager.watch(TASKS_WITH_TARGETS_SQL).await.unwrap();
    // By row id, as the engine names a row.
    let mut rows = BTreeMap::new();
    for row in &watch.initial_rows {
        let Some(Value::Integer(row_id)) = row.get("_rowid") else {
            panic!("no row id: {row:?}");
        };
        rows.insert(row_id.to_string(), keyed(row));
    }
    assert_eq!(shown(&rows), model.rows(), "first rows");

    for transaction in transactions {
        let old = model.rows();
        let statements: Vec<_> = transaction
            .iter()
            .filter(|mutation| model.apply(mutation))
            .map(statement)
            .collect();
        let new = model.rows();
        handle.transaction(statements).await.unwrap();
        let mut steps = Vec::from_iter((old != new).then(|| new.clone()));
        loop {
            let limit = if steps.is_empty() { SETTLED } else { DEADLINE };
            let batch = match tokio::time::timeout(limit, watch.stream.next()).await {
                Ok(batch) => batch.expect("the watch ended"),
                Err(_) if steps.is_empty() => break,
                Err(_) => panic!("{transaction:?}: shown {:?}, stored {new:?}", shown(&rows)),
            };
            let before = shown(&rows);
            let changes: Vec<Change<StorageEntity>> =
                batch.inner.items.into_iter().map(Into::into).collect();
            let sent = format!("{changes:?}");
            for change in changes {
                match change {
                    Change::Created { data, .. } | Change::Updated { data, .. } => {
                        rows.insert(text(&data, "_rowid").unwrap(), keyed(&data));
                    }
                    Change::Deleted { id, .. } => {
                        rows.remove(&id);
                    }
                    Change::FieldsChanged { .. } => panic!("a watch sent changed fields"),
                }
            }
            // A batch can also write a row again as it was.
            if shown(&rows) != before {
                let expected = steps.pop();
                assert_eq!(
                    Some(shown(&rows)),
                    expected,
                    "{transaction:?} after {old:?}: {sent}"
                );
            }
        }
    }
}

fn set(id: u8, state: StoredState) -> Mutation {
    Mutation::SetBlock {
        id,
        state,
        gate: "G1",
    }
}

const REQUIRE: Mutation = Mutation::AddRequires {
    block: 0,
    required: 1,
};

#[tokio::test]
async fn target_exists_before_the_task() {
    check(&[set(1, TODO)], &[vec![set(0, TODO), REQUIRE]]).await;
}

#[tokio::test]
async fn target_comes_later_and_goes() {
    let remove = Mutation::DeleteBlock { id: 1 };
    let steps = [
        vec![set(0, TODO), REQUIRE],
        vec![set(1, NO_STATE)],
        vec![set(1, TODO)],
        vec![set(1, DONE)],
        vec![remove],
    ];
    check(&[], &steps).await;
}

#[tokio::test]
async fn target_replaced_in_one_transaction() {
    let replace = vec![Mutation::DeleteBlock { id: 1 }, set(1, DONE)];
    check(&[set(0, TODO), REQUIRE, set(1, TODO)], &[replace]).await;
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 24, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn each_transaction_is_one_step(
        before in prop::collection::vec(mutation_strategy(), 0..12),
        transactions in prop::collection::vec(
            prop::collection::vec(mutation_strategy(), 1..5), 1..8),
    ) {
        runtime().block_on(check(&before, &transactions));
    }
}
