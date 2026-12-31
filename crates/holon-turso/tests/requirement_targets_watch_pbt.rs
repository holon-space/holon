//! A watch of `TASKS_WITH_TARGETS_SQL` delivers each transaction as one step:
//! no reader sees a task whose target is missing for a moment. Its rows are
//! those of [`PLAIN_JOINS`], and its creation reads the vault once, not once
//! for each task.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use holon_api::Value;
use holon_api::requires_sql::TASKS_WITH_TARGETS_SQL;
use holon_api::streaming::Change;
use holon_core::storage::StorageEntity;
use holon_turso::matview_manager::MatviewManager;
use holon_turso::turso::DbHandle;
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
use crate::block_with_path_upkeep_scaling as scaling;
use crate::block_with_path_upkeep_scaling::FLAT;
use crate::block_with_path_upkeep_scaling::STEP_SIZES;
use crate::block_with_path_upkeep_scaling::Shape;
use crate::block_with_path_upkeep_scaling::exec;
use crate::block_with_path_upkeep_scaling::steps_of;
use crate::block_with_path_upkeep_scaling::vault;

const DEADLINE: Duration = Duration::from_secs(5);
/// How long no batch comes after the last one of a transaction.
const SETTLED: Duration = Duration::from_millis(20);

const COLUMNS: &str = "task_id, parent_id, sort_key, content, task_state, task_state_category, \
                       required_id, target_id, target_state";

/// What `TASKS_WITH_TARGETS_SQL` means. A view of it reads all blocks for each
/// task when it is created.
const PLAIN_JOINS: &str = "SELECT b.id AS task_id, b.parent_id, b.sort_key, b.content, \
     json_extract(b.properties, '$.task_state') AS task_state, \
     json_extract(b.properties, '$.task_state_category') AS task_state_category, br.required_id, \
     t.id AS target_id, json_extract(t.properties, '$.task_state') AS target_state \
     FROM block b LEFT JOIN block_requires br ON br.block_id = b.id \
     LEFT JOIN block t ON t.id = br.required_id \
     WHERE json_extract(b.properties, '$.task_state') IS NOT NULL";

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

/// The rows of `from`, sorted.
async fn all_columns(handle: &DbHandle, from: &str) -> Vec<Vec<Option<String>>> {
    let sql = format!("SELECT {COLUMNS} FROM {from}");
    let rows = handle.query(&sql, HashMap::new()).await.unwrap();
    let mut rows: Vec<Vec<_>> = rows
        .iter()
        .map(|row| {
            COLUMNS
                .split(", ")
                .map(|column| text(row, column))
                .collect()
        })
        .collect();
    rows.sort();
    rows
}

async fn assert_rows_of_plain_joins(handle: &DbHandle, view: &str, after: &str) {
    assert_eq!(
        all_columns(handle, view).await,
        all_columns(handle, &format!("({PLAIN_JOINS})")).await,
        "the view (left) and the plain joins (right) after {after}"
    );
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
    assert_rows_of_plain_joins(&handle, &watch.view_name, "the creation").await;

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
        let after = format!("{transaction:?}");
        assert_rows_of_plain_joins(&handle, &watch.view_name, &after).await;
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

#[tokio::test]
async fn tasks_that_require_each_other_or_themselves() {
    let require = |block, required| Mutation::AddRequires { block, required };
    let ring = [require(0, 1), require(1, 2), require(2, 0), require(2, 2)];
    let tasks = [set(0, TODO), set(1, TODO), set(2, TODO)];
    let steps = [
        vec![set(1, DONE)],
        vec![Mutation::DeleteBlock { id: 2 }],
        vec![set(2, TODO)],
    ];
    check(&[&tasks[..], &ring[..]].concat(), &steps).await;
    check(&tasks, &ring.map(|requirement| vec![requirement])).await;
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

/// Which blocks of a vault are tasks, and what they require. Each number `n`
/// takes every `n`-th.
#[derive(Debug, Clone, Copy)]
struct Tasks {
    task_every: usize,
    /// Of the requirements, the ones that stay.
    required_every: usize,
    /// Of the ones that stay, the ones without a target.
    missing_every: usize,
}

fn tasks() -> impl Strategy<Value = Tasks> {
    (1usize..=12, 1usize..=12, 1usize..=6).prop_map(
        |(task_every, required_every, missing_every)| Tasks {
            task_every,
            required_every,
            missing_every,
        },
    )
}

/// VM steps of the creation of the view, then of each later change.
async fn steps_at(tasks: Tasks, size: usize) -> Vec<(&'static str, u64)> {
    let Tasks {
        task_every,
        required_every,
        missing_every,
    } = tasks;
    let vault = vault(&Shape::FANOUT_8.parents(size)).await;
    let conn = &vault.conn;
    let todo = r#"{"task_state":"TODO"}"#;
    let done = r#"{"task_state":"DONE"}"#;
    for sql in [
        format!("UPDATE block_raw SET properties = '{todo}' WHERE rowid % {task_every} = 0"),
        format!("DELETE FROM block_requires WHERE rowid % {required_every} != 0"),
        format!(
            "UPDATE block_requires SET required_id = 'block:gone-' || rowid WHERE rowid / {required_every} % {missing_every} = 0"
        ),
    ] {
        exec(conn, &sql);
    }
    let new_task = |id| {
        format!(
            "INSERT INTO block_raw (id, parent_id, properties) VALUES ('{id}', 'block:b0', '{todo}')"
        )
    };
    let steps = [
        (
            "creation",
            format!("CREATE MATERIALIZED VIEW tasks AS {TASKS_WITH_TARGETS_SQL}"),
        ),
        (
            "new text of a block",
            "UPDATE block_raw SET content = 'new' WHERE id = 'block:b1'".into(),
        ),
        ("new task", new_task("block:t")),
        (
            "new requirement",
            "INSERT INTO block_requires (block_id, required_id) VALUES ('block:t', 'block:late')"
                .into(),
        ),
        ("target arrives", new_task("block:late")),
        (
            "target changes",
            format!("UPDATE block_raw SET properties = '{done}' WHERE id = 'block:late'"),
        ),
        (
            "target goes",
            "DELETE FROM block_raw WHERE id = 'block:late'".into(),
        ),
    ]
    .map(|(what, sql)| (what, steps_of(conn, &sql)));
    assert_rows_of_plain_joins(&vault.handle, "tasks", "the changes").await;
    vault.close().await;
    steps.into()
}

fn check_steps(rt: &tokio::runtime::Runtime, tasks: Tasks) -> Result<(), TestCaseError> {
    let [small, large] = STEP_SIZES;
    let (at_small, at_large) =
        rt.block_on(async { (steps_at(tasks, small).await, steps_at(tasks, large).await) });
    let mut grown = Vec::new();
    for ((what, small_steps), (_, large_steps)) in at_small.into_iter().zip(at_large) {
        // The creation reads each block, a change only what it touches.
        let limit = if what == "creation" {
            1.25 * large as f64 / small as f64
        } else {
            FLAT
        };
        let ratio = large_steps as f64 / small_steps as f64;
        let line = format!(
            "{what}: {small_steps} -> {large_steps} VM steps, {ratio:.2}x of at most {limit}x"
        );
        eprintln!("[waiting-tasks] {tasks:?} {line}");
        if ratio > limit {
            grown.push(line);
        }
    }
    prop_assert!(
        grown.is_empty(),
        "from {small} to {large} blocks, {tasks:?}: {grown:?}"
    );
    Ok(())
}

#[test]
fn creation_reads_the_vault_once_and_a_change_only_what_it_touches() {
    let rt = scaling::runtime();
    for (task_every, required_every, missing_every) in [(1, 1, 2), (12, 1, 2), (1, 12, 1)] {
        check_steps(
            &rt,
            Tasks {
                task_every,
                required_every,
                missing_every,
            },
        )
        .unwrap_or_else(|e| panic!("{e}"));
    }
    let config = ProptestConfig {
        cases: 4,
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    proptest!(config, |(tasks in tasks())| {
        check_steps(&rt, tasks)?;
    });
}
