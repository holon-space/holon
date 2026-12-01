//! Polling utilities for waiting on async conditions

use std::future::Future;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use holon_frontend::geometry::ElementInfo;
use holon_frontend::geometry::GeometryProvider;

/// One look at a wait's target.
pub enum Probe<T> {
    Reached(T),
    /// The target is not reached; the value names where it stands now.
    NotYet(String),
}

/// A wait whose target was not reached before its hang deadline.
#[derive(Debug)]
pub struct WaitHung {
    pub target: String,
    pub waited: Duration,
    pub last_value: String,
}

impl std::fmt::Display for WaitHung {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "target {} not reached after {:?}; last value: {}",
            self.target, self.waited, self.last_value
        )
    }
}

impl std::error::Error for WaitHung {}

/// Probe `target` until it is reached. `deadline` only detects a hang: the
/// `Err` names the target and the last value the probe saw.
pub async fn wait_until<T, F, Fut>(
    target: &str,
    deadline: Duration,
    mut probe: F,
) -> Result<T, WaitHung>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Probe<T>>,
{
    let start = Instant::now();
    loop {
        let last_value = match probe().await {
            Probe::Reached(value) => return Ok(value),
            Probe::NotYet(last_value) => last_value,
        };
        if start.elapsed() >= deadline {
            return Err(WaitHung {
                target: target.to_string(),
                waited: start.elapsed(),
                last_value,
            });
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// What a [`wait_woken`] awaits between two probes. Each call starts a fresh
/// wait before the probe it follows, so a change during the probe still wakes.
pub type Wake = Box<dyn FnMut() -> futures::future::BoxFuture<'static, ()> + Send>;

/// Probe `target` once, then again after each `wake`. `deadline` only
/// detects a hang: the `Err` names the target and the last value the probe saw.
pub async fn wait_woken<T, F, Fut>(
    target: &str,
    deadline: Duration,
    mut wake: Wake,
    mut probe: F,
) -> Result<T, WaitHung>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Probe<T>>,
{
    let start = Instant::now();
    loop {
        let woken = wake();
        let last_value = match probe().await {
            Probe::Reached(value) => return Ok(value),
            Probe::NotYet(last_value) => last_value,
        };
        let left = deadline.saturating_sub(start.elapsed());
        if tokio::time::timeout(left, woken).await.is_err() {
            return Err(WaitHung {
                target: target.to_string(),
                waited: start.elapsed(),
                last_value,
            });
        }
    }
}

/// Wait until `reached()` holds or `task` ends, probing once and again after
/// each `wake` and at the task's end. `Some` holds the task's output when it
/// ended first.
pub async fn until_woken_or_joined<T>(
    wake: &mut Wake,
    task: &mut tokio::task::JoinHandle<T>,
    mut reached: impl FnMut() -> bool,
) -> Option<Result<T, tokio::task::JoinError>> {
    loop {
        let woken = wake();
        if reached() {
            return None;
        }
        tokio::select! {
            joined = &mut *task => return Some(joined),
            () = woken => {}
        }
    }
}

/// Wakes on each change of a watch: the engine's progress, the write-back
/// net's change counter, an integration's sync health.
pub fn watch_wake<T: Send + Sync + 'static>(rx: tokio::sync::watch::Receiver<T>) -> Wake {
    Box::new(move || {
        let mut rx = rx.clone();
        rx.mark_unchanged();
        Box::pin(async move {
            rx.changed()
                .await
                .expect("the watched source outlives its waiters")
        })
    })
}

/// Wakes on each change of what the engine reports: its emitted and routed
/// seq and the operations in flight.
pub fn engine_wake(progress: holon_api::query_engine::EngineProgress) -> Wake {
    watch_wake(progress.subscribe())
}

/// Wakes on each change of a frontend's applied state and of its engine's
/// progress.
pub fn ui_wake(watermark: std::sync::Arc<holon_frontend::render_epoch::UiWatermark>) -> Wake {
    Box::new(move || Box::pin(watermark.changed()))
}

/// Wakes on each condition the bus raises or clears.
pub fn bus_wake(bus: &holon_conditions::ConditionBus) -> Wake {
    let changes = bus.subscribe().changes;
    Box::new(move || {
        let mut changes = changes.resubscribe();
        Box::pin(async move {
            match changes.recv().await {
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    panic!("the condition bus closed under a waiter")
                }
            }
        })
    })
}

/// Wait until the file content satisfies `condition` (reads through the
/// `FileSystem` port — ADR 0011).
pub async fn wait_for_file_condition<F>(
    fs: &dyn holon_filesystem::FileSystem,
    file_path: &Path,
    condition: F,
    deadline: Duration,
) -> Result<String, WaitHung>
where
    F: Fn(&str) -> bool,
{
    wait_until(
        &format!("content of {} matches the condition", file_path.display()),
        deadline,
        || async {
            match fs.read_to_string(file_path).await {
                Ok(content) if condition(&content) => Probe::Reached(content),
                Ok(content) => Probe::NotYet(content),
                Err(e) => Probe::NotYet(format!("unreadable: {e}")),
            }
        },
    )
    .await
}

/// Wakes on each frame a geometry provider commits.
pub fn geometry_wake(geometry: Box<dyn GeometryProvider>) -> Wake {
    Box::new(move || geometry.changed())
}

/// Wait until `BoundsRegistry` has committed bounds for the given block
/// entity. `GpuiUserDriver` fails loud when bounds aren't available —
/// call this after any transition that creates or re-parents a block,
/// before driving user input against it.
///
/// The `BoundsRegistry` double-buffers staged → committed per render
/// pass, so a just-added element stays invisible to the driver until the
/// next `begin_pass`; the wait looks again on each committed frame.
pub async fn wait_for_element_bounds(
    geometry: &dyn GeometryProvider,
    entity_id: &str,
    timeout: Duration,
) -> Result<ElementInfo> {
    let el_id = format!("render-entity-{entity_id}");
    wait_woken(
        &format!(
            "committed bounds of entity {entity_id:?} (element id {el_id:?}): the element \
             entered the render tree and BoundsRegistry promoted staged → committed"
        ),
        timeout,
        geometry_wake(geometry.clone_box()),
        || async {
            match geometry.element_info(&el_id) {
                Some(info) => Probe::Reached(info),
                None => Probe::NotYet(format!(
                    "no committed element {el_id:?} at generation {}",
                    geometry.generation()
                )),
            }
        },
    )
    .await
    .with_context(|| format!("wait_for_element_bounds: entity {entity_id}"))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use proptest::prelude::*;

    use super::*;

    /// A target the probe reaches on its `reached_at`-th look, or never.
    async fn wait_for_count(reached_at: Option<u32>, deadline: Duration) -> Result<u32, WaitHung> {
        let looks = Cell::new(0u32);
        wait_until("the counter", deadline, || {
            looks.set(looks.get() + 1);
            let look = looks.get();
            async move {
                match reached_at {
                    Some(at) if look >= at => Probe::Reached(look),
                    _ => Probe::NotYet(format!("look {look}")),
                }
            }
        })
        .await
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]

        /// A reachable target returns its value on the first look that
        /// reaches it, however long that takes within the deadline.
        #[test]
        fn a_reached_target_returns_the_probe_value(at in 1u32..20) {
            let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
            let got = rt.block_on(wait_for_count(Some(at), Duration::from_secs(30)));
            prop_assert_eq!(got.map_err(|e| e.to_string()), Ok(at));
        }
    }

    /// A target never reached fails at the deadline, and the error names the
    /// target and the last value the probe saw.
    #[tokio::test]
    async fn a_hang_names_the_target_and_its_last_value() {
        let hung = wait_for_count(None, Duration::from_millis(50))
            .await
            .expect_err("the counter is never reached");
        let message = hung.to_string();
        assert!(
            message.starts_with("target the counter not reached after ")
                && message.ends_with(&format!("last value: {}", hung.last_value))
                && hung.last_value.starts_with("look "),
            "{message}"
        );
        assert!(hung.waited >= Duration::from_millis(50), "{message}");
    }

    /// Where a source's change lands relative to the probe that precedes it.
    #[derive(Debug, Clone, Copy)]
    enum Moment {
        /// While the probe runs: a wake made after the probe would miss it.
        DuringProbe,
        /// `ms` after the probe returned.
        After(u64),
    }

    #[derive(Debug, Clone, Copy)]
    enum Source {
        Watch,
        Bus,
    }

    fn moment() -> impl Strategy<Value = Moment> {
        prop_oneof![
            Just(Moment::DuringProbe),
            (1u64..2_000).prop_map(Moment::After)
        ]
    }

    /// Runs one wait whose target is reached after `changes.len()` changes of
    /// `source`, on a paused clock. Returns the probes run and the clock time
    /// the wait took.
    fn run_woken(source: Source, changes: Vec<Moment>) -> (Result<usize, WaitHung>, Duration) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        rt.block_on(async move {
            let (tx, rx) = tokio::sync::watch::channel(0u64);
            let bus = std::sync::Arc::new(holon_conditions::ConditionBus::new());
            let wake = match source {
                Source::Watch => watch_wake(rx),
                Source::Bus => bus_wake(&bus),
            };
            let change = {
                let bus = bus.clone();
                move |n: usize| match source {
                    Source::Watch => {
                        tx.send_replace(n as u64);
                    }
                    Source::Bus => bus.emit(holon_conditions::Condition {
                        subject: format!("change-{n}"),
                        reason: holon_conditions::ConditionKind::TaskPanicked {
                            message: format!("{n}"),
                            thread: "probe".into(),
                        },
                    }),
                }
            };
            let change = std::sync::Arc::new(std::sync::Mutex::new(change));
            let probes = Cell::new(0usize);
            let started = tokio::time::Instant::now();
            let result = wait_woken(
                "every change seen",
                Duration::from_secs(3_600),
                wake,
                || {
                    let look = probes.get();
                    probes.set(look + 1);
                    let (change, changes) = (change.clone(), changes.clone());
                    async move {
                        if look == changes.len() {
                            return Probe::Reached(look + 1);
                        }
                        match changes[look] {
                            Moment::DuringProbe => (change.lock().unwrap())(look),
                            Moment::After(ms) => {
                                tokio::spawn(async move {
                                    tokio::time::sleep(Duration::from_millis(ms)).await;
                                    (change.lock().unwrap())(look);
                                });
                            }
                        }
                        Probe::NotYet(format!("{look} of {} changes", changes.len()))
                    }
                },
            )
            .await;
            (result, started.elapsed())
        })
    }

    fn each_change_wakes_once(source: Source, changes: Vec<Moment>) -> Result<(), TestCaseError> {
        let delays: u64 = changes
            .iter()
            .map(|m| match m {
                Moment::DuringProbe => 0,
                Moment::After(ms) => *ms,
            })
            .sum();
        let (result, took) = run_woken(source, changes.clone());
        prop_assert_eq!(result.map_err(|e| e.to_string()), Ok(changes.len() + 1));
        prop_assert_eq!(took, Duration::from_millis(delays));
        Ok(())
    }

    fn fixed_wake_examples() -> Vec<(Source, Vec<Moment>)> {
        vec![
            (Source::Watch, vec![Moment::DuringProbe]),
            (Source::Bus, vec![Moment::DuringProbe]),
            (Source::Watch, vec![Moment::After(2_000)]),
            (Source::Bus, vec![Moment::After(2_000)]),
        ]
    }

    #[test]
    fn each_change_wakes_once_for_the_fixed_examples() {
        for (source, changes) in fixed_wake_examples() {
            each_change_wakes_once(source, changes.clone())
                .unwrap_or_else(|e| panic!("{source:?} {changes:?}: {e}"));
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

        /// A change of the source wakes the wait wherever it lands, a change
        /// during the probe included, so the wait probes once per change and
        /// takes the injected delays, never a poll interval per look.
        #[test]
        fn each_change_wakes_once_and_the_wait_takes_only_the_injected_delays(
            source in prop_oneof![Just(Source::Watch), Just(Source::Bus)],
            changes in proptest::collection::vec(moment(), 0..6),
        ) {
            each_change_wakes_once(source, changes)?;
        }
    }

    /// A task that moves a watch after each of `moves` (ms after the move
    /// before), sets the target after move `reached_at`, and ends `gap` ms
    /// after its last move.
    #[derive(Debug, Clone)]
    struct Run {
        moves: Vec<u64>,
        reached_at: Option<usize>,
        gap: u64,
    }

    fn run() -> impl Strategy<Value = Run> {
        (proptest::collection::vec(0u64..2_000, 0..5), 0u64..2_000)
            .prop_flat_map(|(moves, gap)| {
                let len = moves.len();
                let reached_at = if len == 0 {
                    Just(None).boxed()
                } else {
                    proptest::option::of(0..len).boxed()
                };
                (Just(moves), reached_at, Just(gap))
            })
            .prop_map(|(moves, reached_at, gap)| Run {
                moves,
                reached_at,
                gap,
            })
    }

    /// The wait returns at the first of the target and the task's end, at
    /// the clock time that event happened, whatever wakes came before it.
    fn the_wait_ends_on_the_first_event(run: Run) -> Result<(), TestCaseError> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        let (ended, took) = rt.block_on({
            let run = run.clone();
            async move {
                let (tx, rx) = tokio::sync::watch::channel(0usize);
                // The source outlives the task, as the engine outlives a write.
                let tx = std::sync::Arc::new(tx);
                let reached = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let mut task = tokio::spawn({
                    let reached = reached.clone();
                    let tx = tx.clone();
                    async move {
                        for (n, ms) in run.moves.iter().enumerate() {
                            tokio::time::sleep(Duration::from_millis(*ms)).await;
                            if run.reached_at == Some(n) {
                                reached.store(true, std::sync::atomic::Ordering::SeqCst);
                            }
                            tx.send_replace(n + 1);
                        }
                        tokio::time::sleep(Duration::from_millis(run.gap)).await;
                        "ended"
                    }
                });
                let started = tokio::time::Instant::now();
                let ended = tokio::time::timeout(
                    Duration::from_secs(3_600),
                    until_woken_or_joined(&mut watch_wake(rx), &mut task, || {
                        reached.load(std::sync::atomic::Ordering::SeqCst)
                    }),
                )
                .await
                .map(|joined| joined.map(|output| output.expect("the task does not panic")));
                (ended, started.elapsed())
            }
        });
        let (expected, at) = match run.reached_at {
            Some(n) => (None, run.moves[..=n].iter().sum::<u64>()),
            None => (Some("ended"), run.moves.iter().sum::<u64>() + run.gap),
        };
        prop_assert_eq!(ended.map_err(|_| "the wait hung"), Ok(expected));
        prop_assert_eq!(took, Duration::from_millis(at));
        Ok(())
    }

    fn fixed_run_examples() -> Vec<Run> {
        vec![
            Run {
                moves: vec![10],
                reached_at: None,
                gap: 200,
            },
            Run {
                moves: vec![],
                reached_at: None,
                gap: 0,
            },
            Run {
                moves: vec![5, 5],
                reached_at: Some(0),
                gap: 100,
            },
        ]
    }

    #[test]
    fn the_wait_ends_on_the_first_event_for_the_fixed_examples() {
        for run in fixed_run_examples() {
            the_wait_ends_on_the_first_event(run.clone())
                .unwrap_or_else(|e| panic!("{run:?}: {e}"));
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

        /// A task that ends after its last wake still ends the wait: the
        /// task's end is an event of the wait, not a state it may miss.
        #[test]
        fn the_wait_ends_on_the_target_or_the_task_end_never_later(run in run()) {
            the_wait_ends_on_the_first_event(run)?;
        }
    }
}
