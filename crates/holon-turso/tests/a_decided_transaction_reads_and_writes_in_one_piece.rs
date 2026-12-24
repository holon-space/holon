//! `transaction_decided` reads, decides and writes as one command: no other
//! write of the store comes between its reads and its writes.
//!
//! `decide` can ask for more reads; they belong to the same piece. A second
//! writer is sent to the actor from inside `decide`, in a drawn round, so it
//! waits in the queue while the transaction is open. The oracle is a map of the
//! table, kept by the test: the decided writes come first, then the second
//! writer.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

use holon_api::StorageEntity;
use holon_api::Value;
use holon_turso::turso::DbHandle;
use holon_turso::turso::TX_READ_ROUNDS;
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
type Pending = Pin<Box<dyn Future<Output = holon_core::storage::Result<u64>> + Send>>;

const CASES: u32 = 500;
const READ: &str = "SELECT n FROM cell WHERE id = ?";

#[derive(Debug, Clone)]
enum Read {
    Cell(i64),
    Broken,
}

#[derive(Debug, Clone)]
enum Write {
    /// Sets the row to the sum of all that was read, plus this.
    Set(i64, i64),
    /// Breaks the NOT NULL of `n`.
    Broken,
}

#[derive(Debug, Clone)]
struct Step {
    /// The reads of each round; never without a first one.
    rounds: Vec<Vec<Read>>,
    writes: Option<Vec<Write>>,
    writer: Option<Writer>,
}

/// Sets `id` to `n`, sent from inside the call of `decide` for `round`.
#[derive(Debug, Clone, Copy)]
struct Writer {
    round: usize,
    id: i64,
    n: i64,
}

#[derive(Debug, Clone, PartialEq)]
enum End {
    Committed(u64),
    Nothing,
    ReadError {
        round: usize,
        read: usize,
    },
    TooManyRounds,
    WriteError {
        write: usize,
        /// A write before it changed a row.
        after_a_change: bool,
    },
}

fn bump(counts: &Counts, what: &'static str) {
    *counts.borrow_mut().entry(what).or_default() += 1;
}

fn n_row(n: i64) -> StorageEntity {
    StorageEntity::from([(Arc::from("n"), Value::Integer(n))])
}

fn read_sql(read: &Read) -> (String, Vec<turso::Value>) {
    match read {
        Read::Cell(id) => (READ.into(), vec![turso::Value::Integer(*id)]),
        Read::Broken => ("SELECT nope FROM cell".into(), vec![]),
    }
}

fn sum(rows: &[Vec<StorageEntity>]) -> i64 {
    rows.iter()
        .flatten()
        .map(|r| match r["n"] {
            Value::Integer(n) => n,
            ref other => panic!("n is {other:?}"),
        })
        .sum()
}

/// The statements as `decide` gives them from the rows it got.
fn statements(writes: &[Write], rows: &[Vec<StorageEntity>]) -> Vec<(String, Vec<turso::Value>)> {
    let total = sum(rows);
    writes
        .iter()
        .map(|w| match w {
            Write::Set(id, add) => (
                "UPDATE cell SET n = ? WHERE id = ?".into(),
                vec![
                    turso::Value::Integer(total + add),
                    turso::Value::Integer(*id),
                ],
            ),
            Write::Broken => (
                "INSERT INTO cell (id, n) VALUES (?, NULL)".into(),
                vec![turso::Value::Integer(100)],
            ),
        })
        .collect()
}

/// The end and the table after the step and then the second writer.
fn predict(m: &Model, step: &Step) -> (End, Model) {
    let mut after = m.clone();
    let mut decided = 0;
    let end = (|| {
        for (round, reads) in step.rounds.iter().enumerate() {
            if round == TX_READ_ROUNDS {
                return End::TooManyRounds;
            }
            if let Some(read) = reads.iter().position(|r| matches!(r, Read::Broken)) {
                return End::ReadError {
                    round: round + 1,
                    read,
                };
            }
            decided = round + 1;
        }
        let Some(writes) = &step.writes else {
            return End::Nothing;
        };
        let total: i64 = step
            .rounds
            .iter()
            .flatten()
            .map(|r| match r {
                Read::Cell(id) => m.get(id).copied().unwrap_or(0),
                Read::Broken => unreachable!(),
            })
            .sum();
        let mut next = m.clone();
        let mut changed = 0;
        for (i, w) in writes.iter().enumerate() {
            match w {
                Write::Set(id, add) => {
                    if let Some(n) = next.get_mut(id) {
                        *n = total + add;
                        changed += 1;
                    }
                }
                Write::Broken => {
                    return End::WriteError {
                        write: i,
                        after_a_change: next != *m,
                    };
                }
            }
        }
        after = next;
        End::Committed(changed)
    })();
    if let Some(w) = step.writer
        && w.round < decided
        && let Some(v) = after.get_mut(&w.id)
    {
        *v = w.n;
    }
    (end, after)
}

fn answers(actual: &Result<Option<u64>, String>, end: &End) -> bool {
    match (actual, end) {
        (Ok(Some(changed)), End::Committed(n)) => changed == n,
        (Ok(None), End::Nothing) => true,
        (Err(e), End::ReadError { round, read }) => {
            e.contains(&format!("round {round}: read {read} did not run"))
        }
        (Err(e), End::TooManyRounds) => {
            e.contains(&format!("more than {TX_READ_ROUNDS} rounds of reads"))
        }
        (Err(e), End::WriteError { write, .. }) => {
            e.contains(&format!("Failed to execute statement {write}:"))
        }
        _ => false,
    }
}

async fn table(handle: &DbHandle) -> Model {
    handle
        .query_positional("SELECT id, n FROM cell ORDER BY id", vec![])
        .await
        .expect("read the table")
        .into_iter()
        .map(|r| match (&r["id"], &r["n"]) {
            (Value::Integer(id), Value::Integer(n)) => (*id, *n),
            _ => panic!("a row of another shape: {r:?}"),
        })
        .collect()
}

/// A BEGIN of its own fails while a transaction is still open; a plain
/// `transaction` must work after every end.
async fn no_open_transaction(handle: &DbHandle) -> Result<(), TestCaseError> {
    handle
        .execute("BEGIN", vec![])
        .await
        .map_err(|e| TestCaseError::fail(format!("a transaction is still open: {e}")))?;
    handle.execute("ROLLBACK", vec![]).await.expect("ROLLBACK");
    let changed = handle
        .transaction_changes(vec![(
            "UPDATE cell SET n = n WHERE id = ?".into(),
            vec![turso::Value::Integer(-1)],
        )])
        .await
        .map_err(|e| TestCaseError::fail(format!("a plain transaction after the end: {e}")))?;
    prop_assert_eq!(changed, 0);
    Ok(())
}

/// Starts the write and leaves it in the actor's queue.
fn send_now(handle: &DbHandle, id: i64, n: i64) -> Pending {
    let h = handle.clone();
    let mut write: Pending = Box::pin(async move {
        h.execute(
            "UPDATE cell SET n = ? WHERE id = ?",
            vec![turso::Value::Integer(n), turso::Value::Integer(id)],
        )
        .await
    });
    let mut cx = Context::from_waker(std::task::Waker::noop());
    assert!(
        matches!(write.as_mut().poll(&mut cx), Poll::Pending),
        "the second write ended before the transaction did"
    );
    write
}

async fn run_case(
    handle: &DbHandle,
    events: &AtomicU64,
    counts: &Counts,
    start: Model,
    steps: Vec<Step>,
) -> Result<Model, TestCaseError> {
    let mut reset = vec![("DELETE FROM cell".to_string(), vec![])];
    for (id, n) in &start {
        reset.push((
            "INSERT INTO cell (id, n) VALUES (?, ?)".into(),
            vec![turso::Value::Integer(*id), turso::Value::Integer(*n)],
        ));
    }
    handle.transaction(reset).await.expect("start state");
    let mut model = start;
    for step in steps {
        let (end, after) = predict(&model, &step);
        let seen: Arc<Mutex<Vec<Vec<Vec<StorageEntity>>>>> = Arc::default();
        let pending: Arc<Mutex<Option<Pending>>> = Arc::default();
        let decide = {
            let (seen, pending, step, handle) =
                (seen.clone(), pending.clone(), step.clone(), handle.clone());
            Box::new(move |rows: Vec<Vec<StorageEntity>>| {
                let mut seen = seen.lock().unwrap();
                if let Some(w) = step.writer
                    && w.round == seen.len()
                {
                    *pending.lock().unwrap() = Some(send_now(&handle, w.id, w.n));
                }
                seen.push(rows);
                if let Some(more) = step.rounds.get(seen.len()) {
                    return TxNext::Read(more.iter().map(read_sql).collect());
                }
                match &step.writes {
                    Some(writes) => TxNext::Write(statements(writes, &seen.concat())),
                    None => TxNext::Nothing,
                }
            })
        };
        let events_before = events.load(Ordering::SeqCst);
        let actual = handle
            .transaction_decided(step.rounds[0].iter().map(read_sql).collect(), decide)
            .await
            .map_err(|e| e.to_string());
        // Turso calls the listener inside COMMIT, before the actor answers.
        let events_after = events.load(Ordering::SeqCst);
        let second = pending.lock().unwrap().take();
        if let Some(write) = second {
            write.await.expect("the second writer");
        }
        let seen = std::mem::take(&mut *seen.lock().unwrap());
        let calls = match end {
            End::ReadError { round, .. } => round - 1,
            End::TooManyRounds => TX_READ_ROUNDS,
            _ => step.rounds.len(),
        };
        let want: Vec<Vec<Vec<StorageEntity>>> = step.rounds[..calls]
            .iter()
            .map(|reads| {
                reads
                    .iter()
                    .map(|r| match r {
                        Read::Cell(id) => {
                            model.get(id).map(|n| vec![n_row(*n)]).unwrap_or_default()
                        }
                        Read::Broken => unreachable!(),
                    })
                    .collect()
            })
            .collect();
        prop_assert_eq!(seen, want, "decide got other rows than the table held");
        prop_assert!(
            answers(&actual, &end),
            "the store answered {:?}, the model says {:?}",
            actual,
            end
        );
        if step.writer.is_none() {
            match end {
                End::Committed(_) if after != model => prop_assert!(
                    events_after > events_before,
                    "a commit that changed rows sent no change event"
                ),
                End::Committed(_) => {}
                _ => prop_assert_eq!(
                    events_after,
                    events_before,
                    "an end without a commit sent a change event"
                ),
            }
        }
        no_open_transaction(handle).await?;
        let now = table(handle).await;
        prop_assert_eq!(&now, &after, "the table differs from the model");

        bump(
            counts,
            match &end {
                End::Committed(_) => "end: committed",
                End::Nothing => "end: decide gave no writes",
                End::ReadError { round: 1, .. } => "end: a read did not run",
                End::ReadError { .. } => "end: a read of a later round did not run",
                End::TooManyRounds => "end: too many rounds",
                End::WriteError {
                    after_a_change: true,
                    ..
                } => "end: a write broke after an earlier write changed a row",
                End::WriteError { .. } => "end: a write broke with nothing changed",
            },
        );
        if let (End::Committed(_), Some(w)) = (&end, step.writer)
            && step.rounds.iter().skip(w.round + 1).flatten().any(
                |r| matches!(r, Read::Cell(id) if *id == w.id && model.get(id).is_some_and(|n| *n != w.n)),
            )
        {
            bump(
                counts,
                "second writer: before a later read of its row, with another value",
            );
        }
        if let (End::Committed(_), Some(Writer { id, n, .. }), Some(writes)) =
            (&end, step.writer, &step.writes)
        {
            let decided = predict(
                &model,
                &Step {
                    writer: None,
                    ..step.clone()
                },
            )
            .1;
            let planned = writes
                .iter()
                .any(|w| matches!(w, Write::Set(t, _) if *t == id));
            if planned && model.contains_key(&id) && decided[&id] != n {
                bump(
                    counts,
                    "second writer: on a row the decision wrote, with another value",
                );
            }
        }
        model = now;
    }
    Ok(model)
}

fn id() -> impl Strategy<Value = i64> {
    0i64..5
}

fn read() -> impl Strategy<Value = Read> {
    prop_oneof![8 => id().prop_map(Read::Cell), 1 => Just(Read::Broken)]
}

fn write() -> impl Strategy<Value = Write> {
    prop_oneof![
        8 => (id(), -3i64..4).prop_map(|(id, add)| Write::Set(id, add)),
        1 => Just(Write::Broken),
    ]
}

fn step() -> impl Strategy<Value = Step> {
    let reads = || prop::collection::vec(read(), 0..4);
    (
        prop_oneof![
            3 => prop::collection::vec(reads(), 1..=1),
            5 => prop::collection::vec(reads(), 2..=TX_READ_ROUNDS),
            1 => prop::collection::vec(reads(), TX_READ_ROUNDS + 1..=TX_READ_ROUNDS + 1),
        ],
        prop::option::weighted(0.8, prop::collection::vec(write(), 1..4)),
        prop::option::weighted(0.7, (0..TX_READ_ROUNDS, id(), -20i64..20)),
    )
        .prop_map(|(rounds, writes, writer)| {
            let writer = writer.map(|(round, id, n)| Writer {
                round: round % rounds.len(),
                id,
                n,
            });
            Step {
                rounds,
                writes,
                writer,
            }
        })
}

fn case() -> impl Strategy<Value = (Model, Vec<Step>)> {
    (
        prop::collection::btree_map(id(), -5i64..6, 0..5),
        prop::collection::vec(step(), 1..5),
    )
}

/// One open of the database file, and the only strong reference to it
/// outside the actor.
struct Db {
    backend: TursoBackend,
    handle: DbHandle,
    file: Weak<turso_core::Database>,
}

async fn open_file(path: &Path) -> Db {
    let db = TursoBackend::open_database(path).expect("open the database file");
    let file = Arc::downgrade(&db);
    let (backend, handle) = TursoBackend::new(db, broadcast::channel(64).0).expect("backend");
    Db {
        backend,
        handle,
        file,
    }
}

async fn count_view_events(handle: &DbHandle, events: &Arc<AtomicU64>) {
    let seen = events.clone();
    handle
        .listen_from_snapshot(
            "SELECT id FROM cell_view",
            move |event| {
                if event.relation() == "cell_view" {
                    seen.fetch_add(1, Ordering::SeqCst);
                }
            },
            |_| {},
        )
        .await
        .expect("listen");
}

/// Ends the process's hold on the file and opens it again, so that every read
/// after it comes from the disk, not from the engine's pages in memory.
async fn reopen(db: Db, path: &Path) -> Db {
    db.handle.shutdown().await.expect("shutdown");
    let Db {
        backend,
        handle,
        file,
    } = db;
    drop(handle);
    drop(backend);
    // The engine keeps one open instance per path while anyone holds it.
    while file.strong_count() > 0 {
        tokio::task::yield_now().await;
    }
    open_file(path).await
}

#[test]
fn a_decided_transaction_reads_and_writes_in_one_piece() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("runtime");
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("holon.db");
    let events = Arc::new(AtomicU64::new(0));
    let db = rt.block_on(async {
        let db = open_file(&path).await;
        db.handle
            .execute_ddl("CREATE TABLE cell (id INTEGER PRIMARY KEY, n INTEGER NOT NULL)")
            .await
            .expect("create cell");
        db.handle
            .execute_ddl("CREATE MATERIALIZED VIEW cell_view AS SELECT id, n FROM cell")
            .await
            .expect("create cell_view");
        count_view_events(&db.handle, &events).await;
        db
    });
    let db = RefCell::new(Some(db));
    let counts: Counts = RefCell::default();
    let mut runner = TestRunner::new(Config {
        cases: CASES,
        failure_persistence: None,
        ..Config::default()
    });
    let result = runner.run(&case(), |(start, steps)| {
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(60), async {
                let handle = db
                    .borrow()
                    .as_ref()
                    .expect("an open database")
                    .handle
                    .clone();
                let model = run_case(&handle, &events, &counts, start, steps).await?;
                let old = db.borrow_mut().take().expect("an open database");
                let new = reopen(old, &path).await;
                let on_disk = table(&new.handle).await;
                count_view_events(&new.handle, &events).await;
                *db.borrow_mut() = Some(new);
                bump(&counts, "end: file opened again");
                prop_assert_eq!(
                    &on_disk,
                    &model,
                    "the file opened again holds another table than the commits"
                );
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
    let every = [
        "end: committed",
        "end: decide gave no writes",
        "end: a read did not run",
        "end: a read of a later round did not run",
        "end: too many rounds",
        "end: a write broke after an earlier write changed a row",
        "end: a write broke with nothing changed",
        "second writer: before a later read of its row, with another value",
        "second writer: on a row the decision wrote, with another value",
        "end: file opened again",
    ];
    let zero: Vec<_> = every
        .iter()
        .filter(|w| counts.get(*w).copied().unwrap_or(0) == 0)
        .collect();
    assert!(zero.is_empty(), "ends that never came up: {zero:?}");
}
