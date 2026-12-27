//! A start ends only when its boot ends, however long a step holds it, and the
//! log says meanwhile that it runs and which database command it waits for.
//!
//! @pbt kind harness
//! @pbt covers boot-wait — `finish_boot` over a boot that waits, blocks its
//! thread or waits for the database, ends well or fails, with or without a stop
//! signal

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;

use holon_api::SystemClock;
use holon_app::boot_wait::finish_boot;
use holon_app::stop_signal::StopSignal;
use holon_app::stop_signal::StopSignals;
use holon_turso::turso::DbHandle;
use holon_turso::turso::TursoBackend;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestRunner;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::layer::SubscriberExt;

const SHORT: Duration = Duration::from_millis(50);
const HANGS_AFTER: Duration = Duration::from_secs(20);
const FAILURE: &str = "the held boot failed";

#[derive(Clone, Copy, Debug)]
enum Hold {
    Waits,
    BlocksTheThread,
    WaitsForTheDatabase,
}

impl Hold {
    fn named_as(self) -> &'static str {
        match self {
            Hold::Waits | Hold::BlocksTheThread => "no database command runs",
            Hold::WaitsForTheDatabase => "SELECT",
        }
    }
}

#[derive(Clone, Debug)]
struct Start {
    holds: Vec<Hold>,
    fails: bool,
    stop_signal: bool,
}

fn starts() -> impl Strategy<Value = Start> {
    let hold = prop_oneof![
        Just(Hold::Waits),
        Just(Hold::BlocksTheThread),
        Just(Hold::WaitsForTheDatabase),
    ];
    (
        prop::collection::vec(hold, 0..4),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(|(holds, fails, stop_signal)| Start {
            holds,
            fails,
            stop_signal,
        })
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<(Instant, String)>>>);

impl Log {
    /// GLOBAL, not thread-local: the lines come from other threads.
    fn capture() -> Self {
        static LOG: OnceLock<Log> = OnceLock::new();
        LOG.get_or_init(|| {
            let log = Log::default();
            tracing::subscriber::set_global_default(
                tracing_subscriber::registry().with(log.clone()),
            )
            .expect("this test process installs the only global subscriber");
            log
        })
        .clone()
    }

    fn since(&self, start: Instant, text: &str) -> usize {
        let lines = self.0.lock().expect("log poisoned");
        lines
            .iter()
            .filter(|(at, line)| *at >= start && line.contains(text))
            .count()
    }
}

impl<S: tracing::Subscriber> Layer<S> for Log {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        if !event.metadata().target().starts_with("holon_app") {
            return;
        }
        event.record(
            &mut |field: &tracing::field::Field, value: &dyn std::fmt::Debug| {
                if field.name() == "message" {
                    let line = (Instant::now(), format!("{value:?}"));
                    self.0.lock().expect("log poisoned").push(line);
                }
            },
        );
    }
}

/// One hold: over when it lasted several times `SHORT` and the log named it.
struct Held {
    hold: Hold,
    began: Instant,
    log: Log,
    ended: Arc<Mutex<Vec<(Hold, bool)>>>,
}

impl Held {
    fn said(&self) -> bool {
        let lines = self.log.0.lock().expect("log poisoned");
        lines.iter().any(|(at, line)| {
            *at >= self.began
                && line.contains("start still runs")
                && line.contains(self.hold.named_as())
        })
    }

    fn over(&self) -> bool {
        let lasted = self.began.elapsed();
        lasted >= HANGS_AFTER || (lasted >= 4 * SHORT && self.said())
    }

    fn block(self) {
        while !self.over() {
            std::thread::sleep(Duration::from_millis(2));
        }
        self.end();
    }

    /// Notes at once whether the log named the hold: a line that comes when the
    /// hold is over is too late.
    fn end(self) {
        let said = self.said();
        let mut ended = self.ended.lock().expect("holds poisoned");
        ended.push((self.hold, said));
    }
}

async fn boot(
    start: Start,
    database: DbHandle,
    log: Log,
    ended: Arc<Mutex<Vec<(Hold, bool)>>>,
) -> Result<(), fluxdi::Error> {
    if start.stop_signal {
        let sent = std::process::Command::new("kill")
            .args(["-TERM", &std::process::id().to_string()])
            .status()
            .expect("run kill");
        assert!(sent.success(), "kill: {sent}");
    }
    for hold in start.holds {
        let held = Held {
            hold,
            began: Instant::now(),
            log: log.clone(),
            ended: ended.clone(),
        };
        match hold {
            Hold::Waits => {
                while !held.over() {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                held.end();
            }
            Hold::BlocksTheThread => {
                held.block();
                tokio::time::sleep(SHORT).await;
            }
            Hold::WaitsForTheDatabase => {
                database
                    .listen_from_snapshot("SELECT 1 AS n", |_| {}, move |_| held.block())
                    .await
                    .expect("the slow command");
            }
        }
    }
    match start.fails {
        true => Err(fluxdi::Error::module_lifecycle_failed(
            "CoreInfraModule",
            "start",
            FAILURE,
        )),
        false => Ok(()),
    }
}

fn check(start: Start) {
    let log = Log::capture();
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let mut stop = StopSignals::install().expect("install the handlers");
        let db = TursoBackend::open_database(":memory:").expect("in-memory db");
        let (changes, _) = tokio::sync::broadcast::channel(16);
        let (_backend, database) = TursoBackend::new(db, changes).expect("backend");
        let ended = Arc::new(Mutex::new(Vec::new()));
        let began = Instant::now();

        let booting = boot(start.clone(), database, log.clone(), ended.clone());
        let result = finish_boot(Arc::new(SystemClock), SHORT, booting).await;

        match (&result, start.fails) {
            (Ok(()), false) => {}
            (Err(e), true) if e.to_string().contains(FAILURE) => {}
            _ => panic!("{start:?}: the start ended with {result:?}, not with its boot"),
        }
        let ended = ended.lock().expect("holds poisoned").clone();
        assert_eq!(ended.len(), start.holds.len(), "{start:?}: a hold was cut");
        assert!(
            ended.iter().all(|(_, said)| *said),
            "{start:?}: no line in the log during a hold: {ended:?}"
        );
        assert_eq!(
            log.since(began, "Session ready"),
            usize::from(!start.fails),
            "{start:?}: lines \"Session ready\""
        );
        if start.stop_signal {
            let signal = tokio::time::timeout(HANGS_AFTER, stop.recv()).await;
            assert_eq!(signal, Ok(StopSignal::Terminate), "{start:?}");
        }
        while log.since(Instant::now() - 4 * SHORT, "start still runs") > 0 {
            assert!(
                began.elapsed() < 5 * HANGS_AFTER,
                "{start:?}: the log still says that the ended start runs"
            );
            tokio::time::sleep(SHORT).await;
        }
    });
}

#[test]
fn a_start_ends_with_its_boot_and_the_log_says_that_it_runs() {
    let ready = |hold| Start {
        holds: vec![hold],
        fails: false,
        stop_signal: false,
    };
    check(ready(Hold::Waits));
    check(ready(Hold::BlocksTheThread));
    check(ready(Hold::WaitsForTheDatabase));
    check(Start {
        holds: vec![Hold::BlocksTheThread],
        fails: true,
        stop_signal: true,
    });
    let config = Config {
        cases: 16,
        max_shrink_iters: 8,
        failure_persistence: None,
        ..Config::default()
    };
    TestRunner::new(config)
        .run(&starts(), |start| {
            check(start);
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{e}"));
}
