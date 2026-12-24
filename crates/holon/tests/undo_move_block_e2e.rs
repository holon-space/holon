//! End-to-end proof that an existing real inverse (`move_block`) flows through
//! the NEW undo machinery: a real `BackendEngine` (DI-built, with
//! `enable_undo_persistence` — `undo_log` table + live `block_raw` precondition
//! reader), the production `SqlBlockOperations` provider, C-shaped entry,
//! staleness verification against the projection, and `UndoOutcome::Applied`.

use std::collections::HashMap;
use std::sync::Arc;

use holon::api::backend_engine::BackendEngine;
use holon::core::queryable_cache::QueryableCache;
use holon::core::sql_block_operations::SqlBlockOperations;
use holon::core::sql_operation_provider::SqlOperationProvider;
use holon::di::test_helpers::create_test_engine_with_providers;
use holon::storage::BLOCK_WRITE_TABLE;
use holon_api::EntityName;
use holon_api::OpOrigin;
use holon_api::UndoOutcome;
use holon_api::Value;
use holon_api::block::Block;
use holon_core::OperationProvider;
use holon_core::storage::types::StorageEntity;
use holon_turso::schema_module::SchemaModule;
use holon_turso::schema_modules::BlockSchemaModule;

/// A real engine with the production SqlOnly block wiring: the CRUD authority
/// (`SqlOperationProvider`, create/set_field/delete) plus the structural
/// provider (`SqlBlockOperations`, which owns `move_block` and its inverse) —
/// the same two-provider split the assembly guard demands.
pub(crate) async fn block_engine() -> Arc<BackendEngine> {
    create_test_engine_with_providers(":memory:".into(), |module| {
        module
            .with_operation_provider_factory(|backend| {
                let db_handle =
                    tokio::task::block_in_place(|| backend.blocking_read().handle().clone());
                Arc::new(SqlOperationProvider::with_edge_fields(
                    db_handle,
                    BLOCK_WRITE_TABLE.to_string(),
                    "block".to_string(),
                    "block".to_string(),
                    BlockSchemaModule.edge_fields(),
                    std::sync::Arc::new(holon_api::SystemClock),
                )) as Arc<dyn OperationProvider>
            })
            .with_operation_provider_factory(|backend| {
                let db_handle =
                    tokio::task::block_in_place(|| backend.blocking_read().handle().clone());
                let descriptors = BlockSchemaModule.edge_fields();
                let sql_ops = Arc::new(SqlOperationProvider::with_edge_fields(
                    db_handle.clone(),
                    BLOCK_WRITE_TABLE.to_string(),
                    "block".to_string(),
                    "block".to_string(),
                    descriptors,
                    std::sync::Arc::new(holon_api::SystemClock),
                ));
                // Point the cache at `block_raw` so provider-internal reads
                // (`get_by_id`, sibling scans) see the rows the provider writes
                // — same pattern as the `sql_block_operations` unit tests.
                let mut block_raw_type_def = Block::type_definition();
                block_raw_type_def.name = BLOCK_WRITE_TABLE.to_string();
                let cache = tokio::task::block_in_place(|| {
                    let handle = tokio::runtime::Handle::current();
                    // ALLOW(block_on): sync provider-factory closure on a
                    // multi_thread test runtime; block_in_place makes the
                    // bridge deadlock-free.
                    handle.block_on(QueryableCache::<Block>::new(db_handle, block_raw_type_def))
                })
                .expect("block_raw cache");
                Arc::new(SqlBlockOperations::new(sql_ops, Arc::new(cache)))
                    as Arc<dyn OperationProvider>
            })
    })
    .await
    .expect("test engine with block provider")
}

pub(crate) async fn create_block(engine: &BackendEngine, id: &str, parent_id: &str, content: &str) {
    let mut params: StorageEntity = HashMap::new();
    params.insert("id".into(), Value::String(id.to_string()));
    params.insert("content".into(), Value::String(content.to_string()));
    params.insert("parent_id".into(), Value::String(parent_id.to_string()));
    // Fixture setup, not the user action under test: use a non-User origin so
    // these pre-existing blocks don't land on the undo stack. (Since Wave 1,
    // `create` carries a real inverse and a User-origin create IS undoable, so
    // a User fixture here would pollute the stack the move-block assertions
    // inspect.)
    engine
        .execute_operation(&EntityName::new("block"), "create", params, OpOrigin::Sync)
        .await
        .unwrap_or_else(|e| panic!("create {id}: {e:#}"));
}

async fn parent_of(engine: &BackendEngine, id: &str) -> String {
    let rows = engine
        .db_handle()
        .query(
            &format!(
                "SELECT parent_id FROM {BLOCK_WRITE_TABLE} WHERE id = '{}'",
                id.replace('\'', "''")
            ),
            HashMap::new(),
        )
        .await
        .expect("parent_id query");
    rows.first()
        .and_then(|r| r.get("parent_id"))
        .and_then(|v| v.as_string())
        .map(str::to_string)
        .unwrap_or_else(|| panic!("block {id} not found or parent_id NULL"))
}

#[tokio::test(flavor = "multi_thread")]
async fn move_block_then_undo_restores_state_through_new_machinery() {
    let engine = block_engine().await;

    create_block(&engine, "block:parent-a", "sentinel:no_parent", "Parent A").await;
    create_block(&engine, "block:parent-b", "sentinel:no_parent", "Parent B").await;
    create_block(&engine, "block:child", "block:parent-a", "Child").await;
    assert_eq!(parent_of(&engine, "block:child").await, "block:parent-a");

    // The user moves the child from A to B — the op with a REAL inverse.
    let mut params: StorageEntity = HashMap::new();
    params.insert("id".into(), Value::String("block:child".to_string()));
    params.insert(
        "parent_id".into(),
        Value::String("block:parent-b".to_string()),
    );
    engine
        .execute_operation(
            &EntityName::new("block"),
            "move_block",
            params,
            OpOrigin::User,
        )
        .await
        .expect("move_block dispatch");
    assert_eq!(parent_of(&engine, "block:child").await, "block:parent-b");
    assert!(
        engine.can_undo().await,
        "move_block must push an undo entry"
    );

    // Undo through the new machinery: precondition verified against live
    // block_raw, stored inverse replayed, entry moved to redo.
    let outcome = engine.undo().await.expect("undo call");
    assert_eq!(
        outcome,
        UndoOutcome::Applied,
        "fresh entry must verify and apply"
    );
    assert_eq!(
        parent_of(&engine, "block:child").await,
        "block:parent-a",
        "undo must restore the original parent"
    );
    assert!(engine.can_redo().await, "undone entry must be redoable");
}

#[tokio::test(flavor = "multi_thread")]
async fn rule_fired_move_never_enters_user_stack_e2e() {
    let engine = block_engine().await;
    create_block(&engine, "block:parent-a", "sentinel:no_parent", "Parent A").await;
    create_block(&engine, "block:parent-b", "sentinel:no_parent", "Parent B").await;
    create_block(&engine, "block:child", "block:parent-a", "Child").await;

    let mut params: StorageEntity = HashMap::new();
    params.insert("id".into(), Value::String("block:child".to_string()));
    params.insert(
        "parent_id".into(),
        Value::String("block:parent-b".to_string()),
    );
    engine
        .execute_operation(
            &EntityName::new("block"),
            "move_block",
            params,
            OpOrigin::Rule {
                transition_id: "rule:auto-file".to_string(),
            },
        )
        .await
        .expect("rule-fired move_block");
    assert_eq!(parent_of(&engine, "block:child").await, "block:parent-b");
    assert!(
        !engine.can_undo().await,
        "a rule-fired op must not be undoable by the user"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stale_move_undo_drops_loudly_e2e() {
    let engine = block_engine().await;
    create_block(&engine, "block:parent-a", "sentinel:no_parent", "Parent A").await;
    create_block(&engine, "block:parent-b", "sentinel:no_parent", "Parent B").await;
    create_block(&engine, "block:parent-c", "sentinel:no_parent", "Parent C").await;
    create_block(&engine, "block:child", "block:parent-a", "Child").await;

    let mut params: StorageEntity = HashMap::new();
    params.insert("id".into(), Value::String("block:child".to_string()));
    params.insert(
        "parent_id".into(),
        Value::String("block:parent-b".to_string()),
    );
    engine
        .execute_operation(
            &EntityName::new("block"),
            "move_block",
            params,
            OpOrigin::User,
        )
        .await
        .expect("move_block dispatch");

    // A non-user write (e.g. sync) moves the child AGAIN before the undo:
    // the entry's precondition (parent = B) no longer holds.
    let mut params: StorageEntity = HashMap::new();
    params.insert("id".into(), Value::String("block:child".to_string()));
    params.insert(
        "parent_id".into(),
        Value::String("block:parent-c".to_string()),
    );
    engine
        .execute_operation(
            &EntityName::new("block"),
            "move_block",
            params,
            OpOrigin::Sync,
        )
        .await
        .expect("concurrent sync move");
    assert_eq!(parent_of(&engine, "block:child").await, "block:parent-c");

    let outcome = engine.undo().await.expect("undo call");
    assert!(
        matches!(outcome, UndoOutcome::StaleDropped { .. }),
        "undo over a superseded move must drop loudly, got {outcome:?}"
    );
    assert_eq!(
        parent_of(&engine, "block:child").await,
        "block:parent-c",
        "a dropped entry must not mutate state"
    );
    assert!(!engine.can_undo().await, "stale entry is dropped, not kept");
}

// ---------------------------------------------------------------------------
// Same-parent reorders are one undo step each.
// ---------------------------------------------------------------------------

use proptest::prelude::*;

const PARENT: &str = "block:parent";

#[derive(Clone, Debug)]
enum Step {
    MoveUp(usize),
    MoveDown(usize),
    /// `move_block` of the child at the first index, after the child at the
    /// second (`None` = first child), under the same parent.
    MoveBlock(usize, Option<usize>),
    Undo,
    Redo,
}

#[derive(Clone, Debug)]
struct ReorderCase {
    children: usize,
    steps: Vec<Step>,
}

/// The reference: the child order, and the orders undo and redo restore.
/// A move is journaled exactly when it changes the order.
struct Model {
    order: Vec<String>,
    undo: Vec<Vec<String>>,
    redo: Vec<Vec<String>>,
}

fn child(i: usize) -> String {
    format!("block:c{i}")
}

fn reorder_case() -> impl Strategy<Value = ReorderCase> {
    let step = prop_oneof![
        3 => any::<usize>().prop_map(Step::MoveUp),
        3 => any::<usize>().prop_map(Step::MoveDown),
        4 => (any::<usize>(), proptest::option::of(any::<usize>()))
            .prop_map(|(i, a)| Step::MoveBlock(i, a)),
        3 => Just(Step::Undo),
        2 => Just(Step::Redo),
    ];
    (2usize..=6, proptest::collection::vec(step, 1..12))
        .prop_map(|(children, steps)| ReorderCase { children, steps })
}

pub(crate) fn cases(cases: u32) -> ProptestConfig {
    ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

pub(crate) fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
}

async fn children_of(engine: &BackendEngine, parent: &str) -> Vec<String> {
    engine
        .db_handle()
        .query(
            &format!(
                "SELECT id FROM {BLOCK_WRITE_TABLE} WHERE parent_id = '{parent}' \
                 ORDER BY sort_key, id"
            ),
            HashMap::new(),
        )
        .await
        .expect("children query")
        .iter()
        .map(|r| r["id"].as_string().expect("id is a string").to_string())
        .collect()
}

async fn user_op(engine: &BackendEngine, op: &str, params: StorageEntity) {
    let shown = format!("{params:?}");
    engine
        .execute_operation(&EntityName::new("block"), op, params, OpOrigin::User)
        .await
        .unwrap_or_else(|e| panic!("{op} {shown}: {e:#}"));
}

fn move_block_params(id: &str, parent: &str, after: Option<&str>) -> StorageEntity {
    let mut params: StorageEntity = HashMap::new();
    params.insert("id".into(), Value::String(id.to_string()));
    params.insert("parent_id".into(), Value::String(parent.to_string()));
    if let Some(after) = after {
        params.insert("after_block_id".into(), Value::String(after.to_string()));
    }
    params
}

fn id_params(id: &str) -> StorageEntity {
    HashMap::from([("id".into(), Value::String(id.to_string()))])
}

/// Undo restores the order before the move (`Applied`), redo restores the
/// order after it (`Applied`), and a move into the current slot journals
/// nothing, so undo reaches the entry underneath; checked over one
/// drawn step list.
fn reorders_are_one_undo_step(case: &ReorderCase) -> Result<(), TestCaseError> {
    runtime().block_on(async {
        let engine = block_engine().await;
        create_block(&engine, PARENT, "sentinel:no_parent", "Parent").await;
        for i in 0..case.children {
            create_block(&engine, &child(i), PARENT, &format!("Child {i}")).await;
        }
        let mut m = Model {
            order: children_of(&engine, PARENT).await,
            undo: Vec::new(),
            redo: Vec::new(),
        };
        prop_assert_eq!(m.order.len(), case.children);
        let n = case.children;
        for (k, step) in case.steps.iter().enumerate() {
            let before = m.order.clone();
            match *step {
                Step::Undo | Step::Redo => {
                    let undo = matches!(step, Step::Undo);
                    let (from, to) = if undo {
                        (&mut m.undo, &mut m.redo)
                    } else {
                        (&mut m.redo, &mut m.undo)
                    };
                    let expected = match from.pop() {
                        Some(order) => {
                            to.push(std::mem::replace(&mut m.order, order));
                            UndoOutcome::Applied
                        }
                        None => UndoOutcome::Empty,
                    };
                    let outcome = if undo {
                        engine.undo().await
                    } else {
                        engine.redo().await
                    }
                    .expect("undo/redo call");
                    prop_assert_eq!(
                        outcome,
                        expected,
                        "step {} {:?} from order {:?}",
                        k,
                        step,
                        before
                    );
                }
                Step::MoveUp(i) | Step::MoveDown(i) => {
                    let up = matches!(step, Step::MoveUp(_));
                    let at = if up { i % (n - 1) + 1 } else { i % (n - 1) };
                    let other = if up { at - 1 } else { at + 1 };
                    let id = m.order[at].clone();
                    user_op(
                        &engine,
                        if up { "move_up" } else { "move_down" },
                        id_params(&id),
                    )
                    .await;
                    m.order.swap(at, other);
                }
                Step::MoveBlock(i, anchor) => {
                    let at = i % n;
                    let id = m.order[at].clone();
                    let after = anchor.map(|a| {
                        let a = a % (n - 1);
                        m.order[if a >= at { a + 1 } else { a }].clone()
                    });
                    user_op(
                        &engine,
                        "move_block",
                        move_block_params(&id, PARENT, after.as_deref()),
                    )
                    .await;
                    m.order.remove(at);
                    let slot = after.map_or(0, |a| {
                        m.order.iter().position(|x| *x == a).expect("anchor stays") + 1
                    });
                    m.order.insert(slot, id);
                }
            }
            if !matches!(step, Step::Undo | Step::Redo) && m.order != before {
                m.undo.push(before.clone());
                m.redo.clear();
            }
            prop_assert_eq!(
                children_of(&engine, PARENT).await,
                m.order.clone(),
                "order after step {} {:?} from {:?}",
                k,
                step,
                before
            );
        }
        Ok(())
    })
}

#[test]
fn same_parent_reorders_are_one_undo_step() {
    let examples = [
        // Regression: move_up of the last of three, then undo.
        ReorderCase {
            children: 3,
            steps: vec![Step::MoveUp(1), Step::Undo],
        },
        // Regression: move_down of the first of three, then undo.
        ReorderCase {
            children: 3,
            steps: vec![Step::MoveDown(0), Step::Undo],
        },
        // Drag of the second child to first, undo, redo.
        ReorderCase {
            children: 3,
            steps: vec![Step::MoveBlock(1, None), Step::Undo, Step::Redo],
        },
        // A move into its own slot journals nothing: undo reaches the
        // reorder underneath.
        ReorderCase {
            children: 3,
            steps: vec![
                Step::MoveDown(0),
                Step::MoveBlock(2, Some(1)),
                Step::Undo,
                Step::Undo,
            ],
        },
    ];
    for case in &examples {
        reorders_are_one_undo_step(case).unwrap_or_else(|e| panic!("{case:?}: {e}"));
    }
    proptest!(cases(24), |(case in reorder_case())| {
        reorders_are_one_undo_step(&case)?;
    });
}

/// A move to another parent still journals with the `parent_id`
/// fingerprint: undo restores both sibling lists, and a later non-user move
/// of the block makes the undo drop loudly.
fn cross_parent_move_keeps_parent_fingerprint(
    in_a: usize,
    in_b: usize,
    pick: usize,
    anchor: Option<usize>,
    superseded: bool,
) -> Result<(), TestCaseError> {
    runtime().block_on(async {
        let engine = block_engine().await;
        for p in ["block:parent-a", "block:parent-b", "block:parent-c"] {
            create_block(&engine, p, "sentinel:no_parent", p).await;
        }
        for i in 0..in_a {
            create_block(&engine, &format!("block:a{i}"), "block:parent-a", "a").await;
        }
        for i in 0..in_b {
            create_block(&engine, &format!("block:b{i}"), "block:parent-b", "b").await;
        }
        let a_before = children_of(&engine, "block:parent-a").await;
        let b_before = children_of(&engine, "block:parent-b").await;
        let id = a_before[pick % in_a].clone();
        let after = anchor
            .filter(|_| in_b > 0)
            .map(|a| b_before[a % in_b].clone());
        user_op(
            &engine,
            "move_block",
            move_block_params(&id, "block:parent-b", after.as_deref()),
        )
        .await;
        prop_assert_eq!(parent_of(&engine, &id).await, "block:parent-b");
        if superseded {
            engine
                .execute_operation(
                    &EntityName::new("block"),
                    "move_block",
                    move_block_params(&id, "block:parent-c", None),
                    OpOrigin::Sync,
                )
                .await
                .expect("sync move");
            let outcome = engine.undo().await.expect("undo call");
            prop_assert!(
                matches!(outcome, UndoOutcome::StaleDropped { .. }),
                "undo over a superseded move must drop loudly, got {:?}",
                outcome
            );
            prop_assert_eq!(parent_of(&engine, &id).await, "block:parent-c");
        } else {
            prop_assert_eq!(
                engine.undo().await.expect("undo call"),
                UndoOutcome::Applied
            );
            prop_assert_eq!(children_of(&engine, "block:parent-a").await, a_before);
            prop_assert_eq!(children_of(&engine, "block:parent-b").await, b_before);
        }
        Ok(())
    })
}

#[test]
fn cross_parent_move_still_journals_with_parent_fingerprint() {
    proptest!(cases(12), |(
        in_a in 1usize..=4,
        in_b in 0usize..=4,
        pick in any::<usize>(),
        anchor in proptest::option::of(any::<usize>()),
        superseded in any::<bool>(),
    )| {
        cross_parent_move_keeps_parent_fingerprint(in_a, in_b, pick, anchor, superseded)?;
    });
}
