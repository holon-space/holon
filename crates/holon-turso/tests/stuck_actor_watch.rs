//! Contract: a command that keeps the SQL actor busy past the hang bound
//! (`Timings::actor_hang`) is disclosed as `DatabaseStuck`, naming its kind
//! and its SQL with the literals blanked, and the disclosure clears when the
//! command finishes.
//!
//! A spinning command never yields, so a runtime that owns it can never finish
//! a drop: each runtime is `ManuallyDrop` and ends with `shutdown_background`,
//! which a failed assertion skips instead of hanging in the drop.

use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use holon_conditions::Condition;
use holon_conditions::ConditionBus;
use holon_conditions::ConditionChange;
use holon_conditions::ConditionKind;
use holon_turso::turso::DbHandle;
use holon_turso::turso::TursoBackend;
use tracing::Instrument;

/// A write whose WHERE counts an endless recursion, so it never finishes.
const SPINNING_WRITE: &str = "UPDATE block SET parent_id = 'b' WHERE id = 'a' AND \
     (WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT count(*) FROM c) > 0";

fn runtime() -> ManuallyDrop<tokio::runtime::Runtime> {
    ManuallyDrop::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test runtime"),
    )
}

fn open(rt: &tokio::runtime::Runtime, bus: &Arc<ConditionBus>, hang_bound: Duration) -> DbHandle {
    rt.block_on(async {
        let db = TursoBackend::open_database(":memory:").expect("in-memory db");
        let (cdc_tx, _) = tokio::sync::broadcast::channel(1024);
        let timings = holon_api::Timings {
            actor_hang: hang_bound,
            ..Default::default()
        };
        let (backend, handle) =
            TursoBackend::new_with_timings(db, cdc_tx, &timings).expect("backend");
        // The actor lives as long as a handle does; the backend only owns the
        // database file, which an in-memory database does not have.
        std::mem::forget(backend);
        handle.disclose_stuck_commands_on(bus.clone());
        handle
    })
}

struct Stuck {
    command: String,
    running_secs: u64,
    report: String,
}

fn stuck_now(bus: &ConditionBus) -> Option<Stuck> {
    bus.current().into_iter().find_map(|c| match c.reason {
        ConditionKind::DatabaseStuck {
            command,
            running_secs,
            report,
        } => Some(Stuck {
            command,
            running_secs,
            report,
        }),
        _ => None,
    })
}

fn wait_for_stuck(bus: &ConditionBus, within: Duration) -> Stuck {
    let deadline = Instant::now() + within;
    loop {
        if let Some(stuck) = stuck_now(bus) {
            return stuck;
        }
        assert!(
            Instant::now() < deadline,
            "no DatabaseStuck condition within {within:?} while the actor is busy past the bound; \
             conditions in effect: {:?}",
            bus.current()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The watchdog clears a finished command's disclosure on its next tick.
const CLEAR_WITHIN: Duration = Duration::from_secs(2);

fn wait_for_clear(bus: &ConditionBus, within: Duration) {
    let deadline = Instant::now() + within;
    while stuck_now(bus).is_some() {
        assert!(
            Instant::now() < deadline,
            "the condition is still in effect {within:?} after the slow command finished: {:?}",
            bus.current()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Runs one healthy command that ends when `until` returns: the actor calls it
/// in the middle of the command.
async fn run_until(handle: &DbHandle, until: impl FnOnce() + Send + 'static) {
    handle
        .listen_from_snapshot("SELECT 1 AS n", |_| {}, move |_| until())
        .await
        .expect("the slow command");
}

/// Runs a healthy command that is still busy when the watchdog reports it.
async fn run_past_the_bound(handle: &DbHandle, bus: &Arc<ConditionBus>) {
    let bus = bus.clone();
    run_until(handle, move || {
        wait_for_stuck(&bus, Duration::from_secs(60));
    })
    .await;
}

/// The `DatabaseStuck` changes so far, a repeated raise once.
fn stuck_changes(changes: &mut tokio::sync::broadcast::Receiver<ConditionChange>) -> Vec<String> {
    let mut seen: Vec<String> = std::iter::from_fn(|| changes.try_recv().ok())
        .filter_map(|change| match change {
            ConditionChange::Raised(Condition {
                reason: ConditionKind::DatabaseStuck { command, .. },
                ..
            }) => Some(format!("raised {command}")),
            ConditionChange::Cleared(key) if key.kind == ConditionKind::DATABASE_STUCK => {
                Some("cleared".to_string())
            }
            _ => None,
        })
        .collect();
    seen.dedup();
    seen
}

#[test]
fn a_spinning_commit_is_disclosed_with_its_command_kind_and_redacted_sql() {
    let rt = runtime();
    let bus = Arc::new(ConditionBus::new());
    let handle = open(&rt, &bus, Duration::from_millis(500));
    rt.block_on(async {
        handle
            .execute_ddl("CREATE TABLE block (id TEXT PRIMARY KEY, parent_id TEXT)")
            .await
            .expect("create block");
        handle
            .execute_values(
                "INSERT INTO block VALUES ('a', 'sentinel:no_parent'), ('b', 'a')",
                vec![],
            )
            .await
            .expect("seed a tree");
    });

    let spinning = handle.clone();
    let started = Instant::now();
    rt.spawn(async move {
        let outcome = spinning.execute_values(SPINNING_WRITE, vec![]).await;
        panic!("the spinning write returned ({outcome:?}); this test needs it to spin");
    });

    let stuck = wait_for_stuck(&bus, Duration::from_secs(10));
    let waited = started.elapsed();
    assert_eq!(stuck.command, "Execute");
    assert!(
        stuck.report.contains("UPDATE block SET parent_id ="),
        "the report names the stuck statement: {}",
        stuck.report
    );
    assert!(
        !stuck.report.contains("'b'") && !stuck.report.contains("'a'"),
        "the report carries no SQL literal: {}",
        stuck.report
    );
    assert!(
        waited >= Duration::from_millis(500),
        "raised after {waited:?}, before the 500 ms bound"
    );
    eprintln!(
        "raised after {waited:?}, running_secs {}; report:\n{}",
        stuck.running_secs, stuck.report
    );
    ManuallyDrop::into_inner(rt).shutdown_background();
}

#[test]
fn a_slow_healthy_command_past_the_bound_is_disclosed_then_cleared() {
    let rt = runtime();
    let bus = Arc::new(ConditionBus::new());
    let handle = open(&rt, &bus, Duration::from_millis(100));
    let mut changes = bus.subscribe().changes;

    rt.block_on(run_past_the_bound(&handle, &bus));
    wait_for_clear(&bus, CLEAR_WITHIN);

    assert_eq!(
        stuck_changes(&mut changes),
        ["raised ListenFromSnapshot", "cleared"]
    );
    ManuallyDrop::into_inner(rt).shutdown_background();
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log poisoned").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The fmt layer sees the watchdog thread's events, as the app's global
/// subscriber does.
#[test]
fn the_stuck_report_is_logged_in_the_span_of_the_code_that_sent_the_command() {
    let log = Log::default();
    let writer = log.clone();
    let _scope = crate::scoped_tracing::Scope::new(
        "info",
        tracing_subscriber::fmt::layer()
            .with_writer(move || writer.clone())
            .with_ansi(false),
    );
    let rt = runtime();
    let bus = Arc::new(ConditionBus::new());
    let handle = open(&rt, &bus, Duration::from_millis(100));

    rt.block_on(
        run_past_the_bound(&handle, &bus)
            .instrument(tracing::info_span!("sender_of_the_slow_command")),
    );
    wait_for_clear(&bus, CLEAR_WITHIN);

    let text = String::from_utf8(log.0.lock().expect("log poisoned").clone()).expect("utf-8 log");
    let line = text
        .lines()
        .find(|l| {
            l.contains("ERROR")
                && l.contains("SQL actor stuck")
                && l.contains("sender_of_the_slow_command")
        })
        .unwrap_or_else(|| {
            panic!(
                "no ERROR line for the stuck command carries the sender's span in the log:\n{text}"
            )
        });
    eprintln!("{line}");
    ManuallyDrop::into_inner(rt).shutdown_background();
}

#[test]
fn a_slow_healthy_command_under_the_bound_is_not_disclosed() {
    let rt = runtime();
    let bus = Arc::new(ConditionBus::new());
    let handle = open(&rt, &bus, Duration::from_secs(120));
    let mut changes = bus.subscribe().changes;

    // Longer than the watchdog's longest check interval (1 s).
    rt.block_on(run_until(&handle, || {
        std::thread::sleep(Duration::from_millis(1600))
    }));

    assert!(
        changes.try_recv().is_err(),
        "a command that ran 1.6 s against a bound of 120 s raised a condition: {:?}",
        bus.current()
    );
    ManuallyDrop::into_inner(rt).shutdown_background();
}
