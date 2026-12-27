//! A ROLLBACK that fails leaves its transaction open. No write that the store
//! tells as done may run inside it, because a later ROLLBACK takes it away.
//!
//! The oracle is a map of the writes that were told as done. The test drives
//! COMMITs and ROLLBACKs that fail between drawn writes, and reads the table
//! after each of them and from the file opened again.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use holon_api::Value;
use holon_core::storage::Resource;
use holon_core::storage::Result;
use holon_turso::turso::DbHandle;
use holon_turso::turso::TursoBackend;
use holon_turso::turso::TxNext;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;
use tokio::sync::broadcast;

/// id -> n
type Model = BTreeMap<i64, i64>;
type Counts = RefCell<BTreeMap<&'static str, u64>>;

const CASES: u32 = 200;

#[derive(Debug, Clone)]
enum Act {
    Single(i64, i64),
    /// `broken`: a statement after the writes breaks the NOT NULL of `n`.
    Transaction {
        writes: Vec<(i64, i64)>,
        broken: bool,
    },
    DecideNothing,
    DecidePanics,
    /// Has no answer that could carry an error.
    MarkAvailable(u8),
}

#[derive(Debug, Clone)]
struct Step {
    failed_commits: u32,
    failed_rollbacks: u32,
    act: Act,
}

fn put(id: i64, n: i64) -> (String, Vec<turso::Value>) {
    (
        "INSERT INTO cell (id, n) VALUES (?, ?) ON CONFLICT (id) DO UPDATE SET n = excluded.n"
            .into(),
        vec![turso::Value::Integer(id), turso::Value::Integer(n)],
    )
}

fn resource(k: u8) -> Resource {
    Resource::schema(format!("resource_{k}"))
}

async fn table(handle: &DbHandle) -> Result<Model> {
    let rows = handle
        .query_positional("SELECT id, n FROM cell", vec![])
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| match (&r["id"], &r["n"]) {
            (Value::Integer(id), Value::Integer(n)) => (*id, *n),
            _ => panic!("a row of another shape: {r:?}"),
        })
        .collect())
}

/// Runs the act. Gives what it was told, and the writes it is told for.
async fn run(handle: &DbHandle, act: &Act) -> (Result<()>, Vec<(i64, i64)>) {
    match act {
        Act::Single(id, n) => {
            let (sql, params) = put(*id, *n);
            (
                handle.execute(&sql, params).await.map(|_| ()),
                vec![(*id, *n)],
            )
        }
        Act::Transaction { writes, broken } => {
            let mut statements: Vec<_> = writes.iter().map(|(id, n)| put(*id, *n)).collect();
            if *broken {
                statements.push(("INSERT INTO cell (id, n) VALUES (100, NULL)".into(), vec![]));
            }
            (handle.transaction(statements).await, writes.clone())
        }
        Act::DecideNothing => (
            handle
                .transaction_decided(vec![], Box::new(|_| TxNext::Nothing))
                .await
                .map(|_| ()),
            vec![],
        ),
        Act::DecidePanics => (
            handle
                .transaction_decided(vec![], Box::new(|_| panic!("drawn panic")))
                .await
                .map(|_| ()),
            vec![],
        ),
        Act::MarkAvailable(k) => (handle.mark_available(vec![resource(*k)]).await, vec![]),
    }
}

async fn run_case(
    handle: &DbHandle,
    steps: &[Step],
    counts: &Counts,
) -> std::result::Result<Model, TestCaseError> {
    let bump = |what| *counts.borrow_mut().entry(what).or_default() += 1;
    let mut told = Model::new();
    let mut marked = BTreeSet::new();
    for step in steps {
        handle
            .fail_next_ends(step.failed_commits, step.failed_rollbacks)
            .await
            .expect("plan the failures");
        let (end, writes) = run(handle, &step.act).await;
        match &end {
            Ok(()) => {
                told.extend(writes);
                if let Act::MarkAvailable(k) = step.act {
                    marked.insert(k);
                }
            }
            Err(e) if e.to_string().contains("not run:") => bump("refused: a transaction is open"),
            Err(_) => bump("failed"),
        }
        let valid = !matches!(
            step.act,
            Act::DecidePanics | Act::Transaction { broken: true, .. }
        );
        if valid && step.failed_commits + step.failed_rollbacks == 0 {
            prop_assert!(
                end.is_ok(),
                "no failure was planned, but the store gave {end:?}"
            );
            bump("done");
        }
        match table(handle).await {
            Ok(rows) => prop_assert_eq!(&rows, &told, "the table is not what was told as done"),
            Err(e) => {
                prop_assert!(
                    step.failed_rollbacks > 0,
                    "a read failed with no failed ROLLBACK: {e}"
                );
                bump("a read was refused");
            }
        }
    }
    handle.fail_next_ends(0, 0).await.expect("end the failures");
    for k in marked {
        // The first command after the failures ends the open transaction.
        prop_assert_eq!(&table(handle).await.expect("a clean read"), &told);
        prop_assert!(
            handle.resource_exists(&resource(k)).await.expect("ask"),
            "a mark was lost while a transaction was open"
        );
        bump("a mark was kept");
    }
    handle
        .transaction(vec![put(50, 1)])
        .await
        .map_err(|e| TestCaseError::fail(format!("the store does not recover: {e}")))?;
    told.insert(50, 1);
    Ok(told)
}

fn step() -> impl Strategy<Value = Step> {
    let write = || (0i64..5, -9i64..10);
    let act = prop_oneof![
        4 => write().prop_map(|(id, n)| Act::Single(id, n)),
        6 => (prop::collection::vec(write(), 1..4), any::<bool>())
            .prop_map(|(writes, broken)| Act::Transaction { writes, broken }),
        1 => Just(Act::DecideNothing),
        1 => Just(Act::DecidePanics),
        1 => (0u8..3).prop_map(Act::MarkAvailable),
    ];
    (
        prop_oneof![2 => Just(0u32), 1 => Just(1u32)],
        prop_oneof![1 => Just(0u32), 2 => 1u32..5],
        act,
    )
        .prop_map(|(failed_commits, failed_rollbacks, act)| Step {
            failed_commits,
            failed_rollbacks,
            act,
        })
}

fn open(path: &Path) -> (TursoBackend, DbHandle) {
    let db = TursoBackend::open_database(path).expect("open the database file");
    TursoBackend::new(db, broadcast::channel(64).0).expect("backend")
}

#[test]
fn no_told_write_goes_with_a_failed_rollback() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let counts: Counts = RefCell::default();
    let mut runner = TestRunner::new(Config {
        cases: CASES,
        failure_persistence: None,
        ..Config::default()
    });
    let result = runner.run(&prop::collection::vec(step(), 1..12), |steps| {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("holon.db");
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(60), async {
                let (backend, handle) = open(&path);
                handle
                    .execute_ddl("CREATE TABLE cell (id INTEGER PRIMARY KEY, n INTEGER NOT NULL)")
                    .await
                    .expect("create cell");
                let told = run_case(&handle, &steps, &counts).await?;
                handle.shutdown().await.expect("shutdown");
                drop((backend, handle));
                let (_backend, handle) = open(&path);
                prop_assert_eq!(
                    &table(&handle).await.expect("read the file"),
                    &told,
                    "the file opened again is not what was told as done"
                );
                handle.shutdown().await.expect("shutdown");
                Ok::<(), TestCaseError>(())
            })
            .await
            .expect("hang guard: one case did not end")
        })
    });
    let counts = counts.into_inner();
    for (what, n) in &counts {
        eprintln!("COUNT {what}: {n}");
    }
    result.unwrap();
    for what in [
        "refused: a transaction is open",
        "failed",
        "done",
        "a read was refused",
        "a mark was kept",
    ] {
        assert!(counts.contains_key(what), "never came up: {what}");
    }
}
