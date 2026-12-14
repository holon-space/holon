//! `holon_api::bridge_thread::block_on_runtime` waits on a future that needs
//! a free worker of `rt` (it spawns a task, awaits it and sleeps) while every
//! caller enters before any finishes. From every caller placement, at any
//! worker count, each wait returns the future's own output.

use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use holon_api::bridge_thread::block_on_runtime;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

const DEADLINE: Duration = Duration::from_secs(30);
const SITE: &str = "block_on_runtime_contract";

/// Lets no future finish before all `expected` have entered, then needs a
/// worker of the runtime it is polled on (a spawned task) and its timer.
struct Gate {
    arrived: tokio::sync::watch::Sender<usize>,
    expected: usize,
}

impl Gate {
    fn new(expected: usize) -> Arc<Self> {
        Arc::new(Self {
            arrived: tokio::sync::watch::channel(0).0,
            expected,
        })
    }

    async fn pass(&self) {
        let mut rx = self.arrived.subscribe();
        self.arrived.send_modify(|n| *n += 1);
        rx.wait_for(|n| *n >= self.expected)
            .await
            .expect("the gate's sender lives as long as the case");
        tokio::spawn(async {}).await.expect("the gate task joins");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[derive(Clone, Copy, Debug)]
enum Placement {
    Worker,
    OutsideRuntime,
    /// A blocking-pool thread of `rt`.
    BlockingPool,
    /// Inside `Handle::block_on` of `rt` on a thread of the caller's own.
    InsideRtBlockOn,
    /// Holding the enter guard of `rt`.
    EnteredRt,
    /// Inside `block_on` of a current-thread runtime of the caller's own.
    InsideCurrentThread,
    /// Holding the enter guard of a current-thread runtime of its own.
    EnteredCurrentThread,
}

fn current_thread() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("a current-thread runtime builds")
}

#[derive(Clone, Debug)]
struct Case {
    workers: usize,
    /// Per caller: where it runs and the output its future returns.
    callers: Vec<(Placement, Result<u64, String>)>,
}

#[derive(Clone, Debug, PartialEq)]
enum Outcome {
    Returned(Result<u64, String>),
    Panicked(String),
}

fn panic_text(payload: Box<dyn std::any::Any + Send>) -> String {
    match payload.downcast::<String>() {
        Ok(s) => *s,
        Err(payload) => match payload.downcast::<&'static str>() {
            Ok(s) => s.to_string(),
            Err(_) => "<non-string panic payload>".to_string(),
        },
    }
}

fn run_case(case: &Case) -> Result<(), String> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(case.workers)
        .enable_time()
        .build()
        .expect("a multi-thread runtime builds");
    let gate = Gate::new(case.callers.len());
    let (tx, rx) = mpsc::channel();
    for (i, (placement, output)) in case.callers.iter().enumerate() {
        let (gate, output, tx, handle) = (
            gate.clone(),
            output.clone(),
            tx.clone(),
            rt.handle().clone(),
        );
        let run = move || {
            let out = catch_unwind(AssertUnwindSafe(|| {
                block_on_runtime(SITE, &handle, async move {
                    gate.pass().await;
                    output
                })
            }))
            .map_or_else(|p| Outcome::Panicked(panic_text(p)), Outcome::Returned);
            tx.send((i, out))
                .expect("the test thread waits for every caller");
        };
        match placement {
            Placement::Worker => drop(rt.spawn(async move { run() })),
            Placement::OutsideRuntime => drop(std::thread::spawn(run)),
            Placement::BlockingPool => drop(rt.spawn_blocking(run)),
            Placement::InsideRtBlockOn => {
                let h = rt.handle().clone();
                drop(std::thread::spawn(move || h.block_on(async move { run() })))
            }
            Placement::EnteredRt => {
                let h = rt.handle().clone();
                drop(std::thread::spawn(move || {
                    let _entered = h.enter();
                    run()
                }))
            }
            Placement::InsideCurrentThread => drop(std::thread::spawn(move || {
                current_thread().block_on(async move { run() })
            })),
            Placement::EnteredCurrentThread => drop(std::thread::spawn(move || {
                let own = current_thread();
                let _entered = own.enter();
                run()
            })),
        }
    }
    drop(tx);
    let placements: Vec<Placement> = case.callers.iter().map(|(p, _)| *p).collect();
    let k = case.callers.len();
    let deadline = Instant::now() + DEADLINE;
    let mut outcomes: Vec<Option<Outcome>> = vec![None; k];
    for _ in 0..k {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok((i, out)) => outcomes[i] = Some(out),
            Err(e) => {
                let missing: Vec<usize> = (0..k).filter(|i| outcomes[*i].is_none()).collect();
                rt.shutdown_background();
                return Err(format!(
                    "W={} K={k} placements={placements:?}: callers {missing:?} did not return \
                     within {DEADLINE:?} ({e})",
                    case.workers
                ));
            }
        }
    }
    rt.shutdown_background();
    for (i, ((_, output), got)) in case.callers.iter().zip(outcomes).enumerate() {
        let got = got.expect("every caller returned");
        let expected = Outcome::Returned(output.clone());
        if got != expected {
            return Err(format!(
                "W={} K={k} placements={placements:?}: caller {i} returned {got:?}, expected \
                 {expected:?}",
                case.workers
            ));
        }
    }
    Ok(())
}

fn placement() -> impl Strategy<Value = Placement> {
    prop_oneof![
        Just(Placement::Worker),
        Just(Placement::OutsideRuntime),
        Just(Placement::BlockingPool),
        Just(Placement::InsideRtBlockOn),
        Just(Placement::EnteredRt),
        Just(Placement::InsideCurrentThread),
        Just(Placement::EnteredCurrentThread),
    ]
}

fn output() -> impl Strategy<Value = Result<u64, String>> {
    prop_oneof![any::<u64>().prop_map(Ok), "[a-z ]{0,12}".prop_map(Err)]
}

fn helper_case() -> impl Strategy<Value = Case> {
    (2usize..=4).prop_flat_map(|w| {
        let all_workers =
            prop::collection::vec(output().prop_map(|o| (Placement::Worker, o)), 1..=2 * w + 1);
        let mixed = prop::collection::vec((placement(), output()), 1..=2 * w + 1);
        prop_oneof![all_workers, mixed].prop_map(move |callers| Case {
            workers: w,
            callers,
        })
    })
}

fn static_cases() -> Vec<Case> {
    use Placement::*;
    vec![
        Case {
            workers: 2,
            callers: vec![(Worker, Ok(1)), (Worker, Err("gone".into()))],
        },
        Case {
            workers: 2,
            callers: vec![
                (Worker, Ok(7)),
                (Worker, Ok(8)),
                (Worker, Ok(9)),
                (Worker, Ok(10)),
                (Worker, Ok(11)),
            ],
        },
        Case {
            workers: 3,
            callers: vec![
                (Worker, Ok(0)),
                (InsideRtBlockOn, Err(String::new())),
                (EnteredRt, Ok(u64::MAX)),
                (BlockingPool, Ok(3)),
                (Worker, Err("x".into())),
                (OutsideRuntime, Ok(5)),
            ],
        },
        Case {
            workers: 2,
            callers: vec![
                (Worker, Ok(1)),
                (InsideCurrentThread, Err("engine gone".into())),
                (EnteredCurrentThread, Ok(2)),
                (InsideCurrentThread, Ok(3)),
                (EnteredCurrentThread, Err("y".into())),
            ],
        },
    ]
}

#[test]
fn block_on_runtime_returns_the_future_output_from_every_caller_placement() {
    for case in static_cases() {
        run_case(&case).unwrap_or_else(|e| panic!("{e}"));
    }
    let mut runner = TestRunner::new(Config {
        cases: 64,
        max_shrink_iters: 8,
        max_shrink_time: 120_000,
        failure_persistence: None,
        ..Config::default()
    });
    runner
        .run(&helper_case(), |case| {
            run_case(&case).map_err(TestCaseError::fail)
        })
        .unwrap_or_else(|e| panic!("{e}"));
}
