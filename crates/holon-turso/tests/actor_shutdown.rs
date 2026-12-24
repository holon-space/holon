//! What `DbHandle::shutdown` answers, and what the commands behind it get.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::future::join_all;
use holon_core::storage::types::StorageError;
use holon_turso::turso::DbHandle;
use holon_turso::turso::TursoBackend;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;
use tokio::sync::broadcast;
use turso_core::LimboError;
use turso_core::foreign::ForeignCursor;
use turso_core::foreign::ForeignDataWrapper;
use turso_core::foreign::KeyColumn;

use crate::actor_end::ActorEnd;

/// A close that panics is not a stop: the caller gets an error. The planted
/// panic comes also when an actor without a subscriber ends first.
#[test]
fn a_close_that_panics_is_an_error_of_shutdown() {
    let dir = tempfile::tempdir().expect("tempdir");
    let runtime = ActorEnd::Panics.runtime();
    shut_down_before(&[]);
    runtime.block_on(async {
        let db = TursoBackend::open_database(dir.path().join("panics.db")).expect("open");
        let (_backend, handle) = TursoBackend::new(db, broadcast::channel(64).0).expect("backend");
        let answer = tokio::time::timeout(Duration::from_secs(60), handle.shutdown())
            .await
            .expect("shutdown answers");
        assert!(
            matches!(&answer, Err(StorageError::OutcomeUnknown { request }) if request == "Shutdown"),
            "{answer:?}"
        );
    });
}

#[derive(Debug, Clone, Copy)]
enum Behind {
    Query,
    Ddl,
    Shutdown,
}

const EACH: [Behind; 3] = [Behind::Query, Behind::Ddl, Behind::Shutdown];

impl Behind {
    fn send(self, handle: &DbHandle) -> BoxFuture<'_, Result<(), StorageError>> {
        match self {
            Behind::Query => Box::pin(async {
                handle
                    .query("SELECT id FROM kept", HashMap::new())
                    .await
                    .map(drop)
            }),
            Behind::Ddl => Box::pin(handle.execute_ddl("CREATE TABLE late (id TEXT PRIMARY KEY)")),
            Behind::Shutdown => Box::pin(handle.shutdown()),
        }
    }
}

/// The first shutdown is answered and frees the file; each command that is in
/// the queue behind it, a second shutdown too, gets an error and does not wait.
#[test]
fn a_shutdown_refuses_all_commands_behind_it_and_frees_the_file() {
    for one in EACH {
        shut_down_before(&[one]);
    }
    TestRunner::new(ProptestConfig::with_cases(48))
        .run(
            &prop::collection::vec(prop::sample::select(EACH.to_vec()), 0..12),
            |behind| {
                shut_down_before(&behind);
                Ok(())
            },
        )
        .unwrap_or_else(|e| panic!("{e}"));
}

/// One thread: all commands are in the queue before the actor takes the first.
fn shut_down_before(behind: &[Behind]) {
    let dir = tempfile::tempdir().expect("tempdir");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let db = TursoBackend::open_database(dir.path().join("queue.db")).expect("open");
        let open = Arc::downgrade(&db);
        let (backend, handle) = TursoBackend::new(db, broadcast::channel(64).0).expect("backend");
        handle
            .execute_ddl("CREATE TABLE kept (id TEXT PRIMARY KEY)")
            .await
            .expect("create a table");

        let commands = std::iter::once(&Behind::Shutdown)
            .chain(behind)
            .map(|command| command.send(&handle));
        let answers = tokio::time::timeout(Duration::from_secs(60), join_all(commands))
            .await
            .unwrap_or_else(|_| panic!("a command behind the shutdown waits for ever: {behind:?}"));

        assert!(answers[0].is_ok(), "{:?}", answers[0]);
        for (command, answer) in behind.iter().zip(&answers[1..]) {
            assert!(
                matches!(answer, Err(StorageError::OutcomeUnknown { .. })),
                "{command:?} behind the shutdown: {answer:?}"
            );
        }
        assert!(
            matches!(handle.shutdown().await, Err(StorageError::ActorGone)),
            "a shutdown after the end finds no actor"
        );
        drop(backend);
        assert_eq!(open.strong_count(), 0, "the database is still open");
    });
}

#[derive(Debug, Clone, Copy)]
enum Close {
    TakesLong,
    Panics,
}

/// A foreign table goes away with the last owner of the database, so its drop
/// is a part of the close.
#[derive(Debug)]
struct GoesWithTheDatabase {
    close: Close,
    closed: Arc<AtomicBool>,
}

impl ForeignDataWrapper for GoesWithTheDatabase {
    fn key_columns(&self) -> &[KeyColumn] {
        &[]
    }

    fn schema_sql(&self) -> String {
        "CREATE TABLE guard(id TEXT)".to_string()
    }

    fn open_cursor(
        &self,
        _: Arc<turso_core::Connection>,
    ) -> Result<Box<dyn ForeignCursor>, LimboError> {
        unreachable!("no test reads the guard table")
    }
}

impl Drop for GoesWithTheDatabase {
    fn drop(&mut self) {
        match self.close {
            Close::TakesLong => std::thread::sleep(Duration::from_millis(500)),
            Close::Panics => panic!("planted: the drop of the database panics"),
        }
        self.closed.store(true, Ordering::SeqCst);
    }
}

/// The actor is the last owner here, so the close is the drop of its
/// connections: the answer comes after it, and a panic in it is an error.
#[test]
fn shutdown_answers_what_the_drop_of_the_connections_did() {
    for close in [Close::TakesLong, Close::Panics] {
        let dir = tempfile::tempdir().expect("tempdir");
        let closed = Arc::new(AtomicBool::new(false));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let db = TursoBackend::open_database(dir.path().join("drop.db")).expect("open");
            let (backend, handle) =
                TursoBackend::new(db, broadcast::channel(64).0).expect("backend");
            let guard = GoesWithTheDatabase {
                close,
                closed: closed.clone(),
            };
            handle
                .register_foreign_table("guard", Arc::new(guard))
                .await
                .expect("register the guard table");
            drop(backend);

            let answer = tokio::time::timeout(Duration::from_secs(60), handle.shutdown())
                .await
                .expect("shutdown answers");
            match close {
                Close::TakesLong => {
                    answer.expect("shutdown");
                    assert!(
                        closed.load(Ordering::SeqCst),
                        "shutdown answered before the connections were dropped"
                    );
                }
                Close::Panics => assert!(
                    matches!(&answer, Err(StorageError::OutcomeUnknown { request }) if request == "Shutdown"),
                    "a panic in the drop is a clean stop: {answer:?}"
                ),
            }
        });
    }
}
