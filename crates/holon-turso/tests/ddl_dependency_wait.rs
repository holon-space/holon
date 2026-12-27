//! Contract: a statement that creates a view ends in an error only when a table
//! that it needs does not come (`Timings::ddl_dependency_wait`), and the error
//! names exactly the tables that did not come. Work of the database, its own or
//! in front of it, never ends it.

use std::time::Duration;
use std::time::Instant;

use holon_core::storage::Resource;
use holon_turso::scalar_fns::ScalarFn;
use holon_turso::turso::DbHandle;
use holon_turso::turso::TursoBackend;
use holon_turso::turso::priority;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;

const LIMIT: Duration = Duration::from_millis(600);
/// How long one piece of slow work holds the database.
const HOLD: Duration = Duration::from_millis(900);

#[derive(Debug, Clone, Copy)]
enum Request {
    Ddl,
    Lease,
    Pin,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Dependency {
    /// Created after this many pieces of slow work, one after the other.
    After(u8),
    Never,
}

#[derive(Debug, Clone, Copy)]
struct Case {
    request: Request,
    held_in_front: bool,
    slow_build: bool,
    dependencies: [Dependency; 2],
}

const TABLES: [&str; 2] = ["dep_a", "dep_b"];

fn cases() -> impl Strategy<Value = Case> {
    let dependency = || {
        prop_oneof![
            3 => (0u8..=2).prop_map(Dependency::After),
            1 => Just(Dependency::Never),
        ]
    };
    (
        prop_oneof![Just(Request::Ddl), Just(Request::Lease), Just(Request::Pin)],
        any::<bool>(),
        any::<bool>(),
        [dependency(), dependency()],
    )
        .prop_map(|(request, held_in_front, slow_build, dependencies)| Case {
            request,
            held_in_front,
            slow_build,
            dependencies,
        })
}

fn slow_echo(args: &[turso_core::Value]) -> Result<turso_core::Value, String> {
    std::thread::sleep(HOLD);
    Ok(args[0].clone())
}

/// Holds the database for [`HOLD`]; `started` hears when that begins.
async fn hold(handle: &DbHandle, started: Option<tokio::sync::oneshot::Sender<()>>) {
    handle
        .listen_from_snapshot(
            "SELECT 1 AS n",
            |_| {},
            move |_| {
                if let Some(started) = started {
                    started.send(()).expect("the case waits for the hold");
                }
                std::thread::sleep(HOLD)
            },
        )
        .await
        .expect("hold the database");
}

async fn create_view(handle: &DbHandle, request: Request, select: &str) -> Result<(), String> {
    match request {
        Request::Ddl => {
            handle
                .execute_ddl_with_deps(
                    &format!("CREATE MATERIALIZED VIEW watch_view_case AS {select}"),
                    vec![Resource::schema("watch_view_case")],
                    ["seed", "dep_a", "dep_b"].map(Resource::schema).to_vec(),
                    priority::DDL_MATVIEW,
                )
                .await
        }
        Request::Lease => handle
            .acquire_view_lease("watch_view_case", select)
            .await
            .map(|_| ()),
        Request::Pin => handle.ensure_pinned_view("watch_view_case", select).await,
    }
    .map_err(|e| e.to_string())
}

async fn outcome(case: Case) -> (Result<(), String>, Duration) {
    let (backend, handle) = TursoBackend::new_in_memory_with_scalar_fns(
        &[ScalarFn {
            name: "slow_echo",
            arg_count: 1,
            version: 1,
            func: slow_echo,
        }],
        &holon_api::Timings {
            ddl_dependency_wait: LIMIT,
            ..Default::default()
        },
    )
    .await
    .expect("in-memory db");
    std::mem::forget(backend);
    for sql in [
        "CREATE TABLE seed (id TEXT PRIMARY KEY)",
        "INSERT INTO seed VALUES ('row')",
    ] {
        handle.execute_ddl(sql).await.expect("seed");
    }

    if case.held_in_front {
        let (started, held) = tokio::sync::oneshot::channel();
        let holder = handle.clone();
        tokio::spawn(async move { hold(&holder, Some(started)).await });
        held.await.expect("the hold starts");
    }
    for (table, dependency) in TABLES.into_iter().zip(case.dependencies) {
        if let Dependency::After(holds) = dependency {
            let provider = handle.clone();
            tokio::spawn(async move {
                for _ in 0..holds {
                    hold(&provider, None).await;
                }
                provider
                    .execute_ddl(&format!("CREATE TABLE {table} (id TEXT PRIMARY KEY)"))
                    .await
                    .expect("create the dependency");
            });
        }
    }

    let id = if case.slow_build {
        "slow_echo(id)"
    } else {
        "id"
    };
    let select = format!(
        "SELECT {id} AS id FROM seed UNION ALL SELECT id FROM dep_a UNION ALL SELECT id FROM dep_b"
    );
    let asked = Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(60),
        create_view(&handle, case.request, &select),
    )
    .await
    .expect("the request ends");
    (result, asked.elapsed())
}

fn check(case: Case) -> Result<(), TestCaseError> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("test runtime");
    let (result, took) = rt.block_on(outcome(case));
    rt.shutdown_background();

    let (missing, came): (Vec<_>, Vec<_>) = TABLES
        .into_iter()
        .zip(case.dependencies)
        .partition(|(_, d)| *d == Dependency::Never);
    if missing.is_empty() {
        prop_assert!(result.is_ok(), "{case:?} ended after {took:?}: {result:?}");
        if case.slow_build {
            prop_assert!(took >= HOLD, "{case:?}: the slow build took {took:?}");
        }
        return Ok(());
    }
    let Err(error) = result else {
        return Err(TestCaseError::fail(format!(
            "{case:?}: the view was built without {missing:?}"
        )));
    };
    prop_assert!(took >= LIMIT, "{case:?} ended after {took:?}: {error}");
    for (table, _) in missing {
        prop_assert!(
            error.contains(&format!("{table:?}")),
            "{case:?}: the error does not name {table}: {error}"
        );
    }
    for (table, _) in came {
        prop_assert!(
            !error.contains(&format!("{table:?}")),
            "{case:?}: the error names {table}, which came: {error}"
        );
    }
    Ok(())
}

#[test]
fn only_a_table_that_does_not_come_ends_the_creation_of_a_view() {
    use Dependency::After;
    use Dependency::Never;
    let fixed = [
        (Request::Ddl, false, true, [After(0), After(0)]),
        (Request::Lease, false, true, [After(0), After(0)]),
        (Request::Pin, true, false, [After(0), After(0)]),
        (Request::Ddl, false, false, [After(2), After(0)]),
        (Request::Ddl, false, false, [Never, After(0)]),
        (Request::Lease, true, false, [After(0), Never]),
    ]
    .map(|(request, held_in_front, slow_build, dependencies)| Case {
        request,
        held_in_front,
        slow_build,
        dependencies,
    });
    let red: Vec<String> = fixed
        .into_iter()
        .filter_map(|case| check(case).err().map(|e| e.to_string()))
        .collect();
    assert!(
        red.is_empty(),
        "{} fixed cases red:\n{}",
        red.len(),
        red.join("\n")
    );

    TestRunner::new(ProptestConfig {
        cases: 10,
        max_shrink_iters: 10,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&cases(), check)
    .unwrap();
}
