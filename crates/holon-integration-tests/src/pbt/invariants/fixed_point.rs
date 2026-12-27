//! The settle an invariant body waits on before it judges: the observed state
//! is final when two samples read across an engine turn are equal and no
//! tracked stage owes work.

use std::fmt::Debug;
use std::future::Future;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use futures::future::LocalBoxFuture;

/// Only a hang guard, below the nextest cap: a state still changing after it
/// fails naming what changed.
pub const HANG_GUARD: Duration = Duration::from_secs(20);

/// Paces the re-reads; a sample can be a full SQL or widget-tree read.
const POLL: Duration = Duration::from_millis(2);

/// Names every tracked stage that still owes work.
pub type OwedProbe = Rc<dyn Fn() -> LocalBoxFuture<'static, Vec<String>>>;

tokio::task_local! {
    static OWED: OwedProbe;
}

/// Runs `fut` so that every fixed point inside it also waits for `probe`.
pub async fn with_owed_probe<F: Future>(probe: OwedProbe, fut: F) -> F::Output {
    OWED.scope(probe, fut).await
}

/// For a SUT whose stores are synchronous: no stage can owe work.
pub fn no_tracked_stages() -> OwedProbe {
    Rc::new(|| Box::pin(async { Vec::new() }))
}

/// Owes what a frontend's watermark holds: undelivered subscription batches,
/// pending checks and hand-offs.
pub fn ui_watermark_owed(
    watermark: std::sync::Arc<holon_frontend::render_epoch::UiWatermark>,
) -> OwedProbe {
    Rc::new(move || {
        let owed = watermark.owed();
        Box::pin(async move { owed })
    })
}

/// Runs `pump` before each read of `probe`: a UI executor that runs only when
/// pumped, on the thread the fixed point blocks, applies its hand-offs only so.
/// Unconstrained, so the tasks it runs are not starved of the tokio budget of
/// the poll that pumps them.
pub fn pumped(pump: Rc<dyn Fn()>, probe: OwedProbe) -> OwedProbe {
    Rc::new(move || {
        let (pump, probe) = (pump.clone(), probe.clone());
        Box::pin(tokio::task::unconstrained(async move {
            pump();
            probe().await
        }))
    })
}

/// Owes what any of `probes` owes.
pub fn owed_by_any(probes: Vec<OwedProbe>) -> OwedProbe {
    Rc::new(move || {
        let pending: Vec<_> = probes.iter().map(|probe| probe()).collect();
        Box::pin(async move { futures::future::join_all(pending).await.concat() })
    })
}

async fn owed_now() -> Vec<String> {
    let probe = OWED.try_with(Rc::clone).expect(
        "a fixed point outside `with_owed_probe`: the caller must state which stages owe work",
    );
    probe().await
}

/// A task spawned now has run, so while the runtime's workers are held no
/// turn ends and no fixed point is declared.
async fn engine_turn() {
    tokio::spawn(async {})
        .await
        .expect("an empty task cannot fail");
    tokio::time::sleep(POLL).await;
}

/// The first sample equal to the one read before it, an engine turn apart,
/// with nothing owed. `first` is a sample the caller already holds.
pub async fn fixed_point<T, F, Fut>(what: &str, first: T, sample: F) -> Result<T, String>
where
    T: PartialEq + Debug,
    F: FnMut() -> Fut,
    Fut: Future<Output = T>,
{
    fixed_point_within(HANG_GUARD, what, first, sample).await
}

pub(crate) async fn fixed_point_within<T, F, Fut>(
    guard: Duration,
    what: &str,
    first: T,
    mut sample: F,
) -> Result<T, String>
where
    T: PartialEq + Debug,
    F: FnMut() -> Fut,
    Fut: Future<Output = T>,
{
    let started = Instant::now();
    let deadline = started + guard;
    let mut last = first;
    let mut trace: Vec<String> = Vec::new();
    loop {
        engine_turn().await;
        let owed = owed_now().await;
        let next = sample().await;
        trace.push(format!("{}ms {owed:?}", started.elapsed().as_millis()));
        if owed.is_empty() && next == last {
            if started.elapsed() > Duration::from_secs(1) {
                eprintln!("TRIAL SLOW {what} ok at {}ms, {} turns", started.elapsed().as_millis(), trace.len());
            }
            return Ok(next);
        }
        if Instant::now() >= deadline {
            eprintln!("TRIAL GAVE-UP {what} {} turns", trace.len());
            for line in trace.iter().take(15).chain(trace.iter().rev().take(15).rev()) {
                eprintln!("TRIAL TURN {line}");
            }
            return Err(format!(
                "[{what}] no fixed point within the {guard:?} hang guard: {}",
                still_changing(&last, &next, &owed)
            ));
        }
        last = next;
    }
}

fn still_changing<T: PartialEq + Debug>(last: &T, next: &T, owed: &[String]) -> String {
    let mut parts = Vec::new();
    if !owed.is_empty() {
        parts.push(format!("stages still owe work: {owed:?}"));
    }
    if last != next {
        let (a, b) = (format!("{last:#?}"), format!("{next:#?}"));
        let (line, before, after) = a
            .lines()
            .zip(b.lines())
            .enumerate()
            .find(|(_, (x, y))| x != y)
            .map(|(i, (x, y))| (i, x.to_string(), y.to_string()))
            .unwrap_or_else(|| {
                let i = a.lines().count().min(b.lines().count());
                let at = |s: &str| s.lines().nth(i).unwrap_or("<end>").to_string();
                (i, at(&a), at(&b))
            });
        parts.push(format!(
            "the sample still changed between two engine turns, first at line {line}:\n  \
             before: {before}\n  after:  {after}"
        ));
    }
    parts.join("; ")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;

    use proptest::prelude::*;

    use super::*;

    /// A state that a chain of runtime tasks advances one step per task; the
    /// probe owes work until the last step has run.
    struct Chain {
        value: Arc<AtomicU64>,
        steps: u64,
    }

    impl Chain {
        fn start(rt: &tokio::runtime::Runtime, steps: u64) -> Self {
            let value = Arc::new(AtomicU64::new(0));
            fn step(value: Arc<AtomicU64>, steps: u64) {
                if value.load(Ordering::SeqCst) < steps {
                    value.fetch_add(1, Ordering::SeqCst);
                    tokio::spawn(async move { step(value, steps) });
                }
            }
            let v = value.clone();
            rt.spawn(async move { step(v, steps) });
            Self { value, steps }
        }

        fn probe(&self) -> OwedProbe {
            let (value, steps) = (self.value.clone(), self.steps);
            Rc::new(move || {
                let now = value.load(Ordering::SeqCst);
                Box::pin(async move {
                    if now < steps {
                        vec![format!("chain at step {now} of {steps}")]
                    } else {
                        Vec::new()
                    }
                })
            })
        }
    }

    /// Blocks every worker of `rt` for `hold`, as a loaded host does.
    fn hold_workers(rt: &tokio::runtime::Runtime, hold: Duration) {
        for _ in 0..rt.metrics().num_workers() {
            rt.spawn(async move { std::thread::sleep(hold) });
        }
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test runtime")
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 24, failure_persistence: None, ..ProptestConfig::default() })]

        /// Whatever the chain length and however long the workers are held
        /// while it runs, the fixed point is the chain's final value.
        #[test]
        fn the_fixed_point_is_the_final_state(steps in 0u64..6, hold_ms in prop_oneof![Just(0u64), 1u64..400]) {
            let rt = runtime();
            hold_workers(&rt, Duration::from_millis(hold_ms));
            let chain = Chain::start(&rt, steps);
            let probe = chain.probe();
            let value = chain.value.clone();
            let settled = rt.block_on(with_owed_probe(probe, async {
                let first = value.load(Ordering::SeqCst);
                fixed_point("chain", first, || {
                    let value = value.clone();
                    async move { value.load(Ordering::SeqCst) }
                })
                .await
            }));
            prop_assert_eq!(settled, Ok(steps));
        }

        /// A write queued behind held workers, with no stage tracking it, lands
        /// before the fixed point. The test spawns from the `block_on` thread
        /// into the one worker's FIFO queue, so the engine turn's empty task
        /// runs after the write. A fixed point without that turn fails here
        /// only when the poll timer fires before the worker drains the queue.
        #[test]
        fn the_fixed_point_waits_an_engine_turn(hold_ms in 50u64..400) {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .expect("test runtime");
            hold_workers(&rt, Duration::from_millis(hold_ms));
            let value = Arc::new(AtomicU64::new(0));
            let settled = rt.block_on(with_owed_probe(no_tracked_stages(), async {
                for _ in 0..10_000 {
                    tokio::spawn(async {});
                }
                let write = value.clone();
                tokio::spawn(async move { write.store(1, Ordering::SeqCst) });
                let first = value.load(Ordering::SeqCst);
                fixed_point("queued write", first, || {
                    let value = value.clone();
                    async move { value.load(Ordering::SeqCst) }
                })
                .await
            }));
            prop_assert_eq!(settled, Ok(1));
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Body {
        Matview,
        EngineViews,
        ReadModel,
    }

    type MatviewSnapshot = Vec<(String, Vec<Vec<String>>, Vec<Vec<String>>)>;

    /// The three observables of the bodies with a one-method SUT, each
    /// agreeing or diverging as one flag says.
    #[derive(Clone, Default)]
    struct Scripted {
        diverged: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Scripted {
        fn diverged(&self) -> bool {
            self.diverged.load(Ordering::SeqCst)
        }
    }

    fn rows(n: usize) -> Vec<Vec<String>> {
        (0..n).map(|i| vec![format!("id={i}")]).collect()
    }

    #[async_trait::async_trait(?Send)]
    impl holon_pbt_core::capabilities::SutMatviews for Scripted {
        async fn matview_recompute_snapshot(&self) -> MatviewSnapshot {
            let recompute = if self.diverged() { rows(1) } else { rows(2) };
            vec![("block".to_string(), rows(2), recompute)]
        }
    }

    #[async_trait::async_trait(?Send)]
    impl holon_pbt_core::capabilities::SutEngineViews for Scripted {
        async fn engine_views(&self) -> holon_pbt_core::capabilities::EngineViewsObservation {
            let view = |n| vec![("main".to_string(), rows(n).concat())];
            holon_pbt_core::capabilities::EngineViewsObservation {
                engine: Ok(view(if self.diverged() { 1 } else { 2 })),
                authority: view(2),
            }
        }
    }

    #[async_trait::async_trait(?Send)]
    impl holon_pbt_core::capabilities::SutReadModel for Scripted {
        async fn read_model_triple(&self) -> holon_pbt_core::capabilities::ReadModelObservation {
            holon_pbt_core::capabilities::ReadModelObservation {
                model: if self.diverged() { rows(1) } else { rows(2) },
                live: rows(2),
                sql: rows(2),
                sql_only_diagnostics: Vec::new(),
            }
        }
    }

    async fn check(body: Body, sut: &Scripted) -> holon_pbt_core::invariant::InvariantResult {
        use holon_pbt_core::invariant::Invariant;

        use crate::pbt::invariants::bodies::engine_views_match_reference::InvEngineViewsMatchReference;
        use crate::pbt::invariants::bodies::matview_recompute_matches::InvMatviewRecomputeMatches;
        use crate::pbt::invariants::bodies::view_model_matches_store::InvViewModelMatchesStore;
        match body {
            Body::Matview => InvMatviewRecomputeMatches.check(&(), sut).await,
            Body::EngineViews => InvEngineViewsMatchReference.check(&(), sut).await,
            Body::ReadModel => InvViewModelMatchesStore.check(&(), sut).await,
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 24, failure_persistence: None, ..ProptestConfig::default() })]

        /// A body judges the state its owed work ends in: a state that agrees
        /// while the runtime is held, and that the held work turns into a
        /// divergence, fails.
        #[test]
        fn a_body_judges_the_state_its_owed_work_ends_in(
            body in prop_oneof![Just(Body::Matview), Just(Body::EngineViews), Just(Body::ReadModel)],
            steps in 1u64..5,
            ends_diverged in any::<bool>(),
            hold_ms in prop_oneof![Just(0u64), 1u64..400],
        ) {
            let rt = runtime();
            hold_workers(&rt, Duration::from_millis(hold_ms));
            let sut = Scripted::default();
            let chain = Chain::start(&rt, steps);
            let (value, diverged) = (chain.value.clone(), sut.diverged.clone());
            rt.spawn(async move {
                while value.load(Ordering::SeqCst) < steps {
                    tokio::task::yield_now().await;
                }
                diverged.store(ends_diverged, Ordering::SeqCst);
            });
            let probe = chain.probe();
            let flag = sut.diverged.clone();
            let probe: OwedProbe = Rc::new(move || {
                let owed = probe();
                let flag = flag.clone();
                Box::pin(async move {
                    let mut owed = owed.await;
                    if ends_diverged && !flag.load(Ordering::SeqCst) {
                        owed.push("the divergence is still to be published".to_string());
                    }
                    owed
                })
            });
            let result = rt.block_on(with_owed_probe(probe, check(body, &sut)));
            match (ends_diverged, &result) {
                (true, holon_pbt_core::invariant::InvariantResult::Fail(_))
                | (false, holon_pbt_core::invariant::InvariantResult::Ok) => {}
                _ => prop_assert!(false, "{body:?} ending diverged={ends_diverged} judged {result:?}"),
            }
        }
    }

    /// A sample that changes on every read fails at the guard, naming the
    /// observable and the line that changed.
    #[test]
    fn a_state_that_never_settles_fails_at_the_hang_guard_naming_what_changed() {
        let rt = runtime();
        let reads = Arc::new(AtomicU64::new(0));
        let guard = Duration::from_millis(200);
        let result = rt.block_on(with_owed_probe(
            no_tracked_stages(),
            fixed_point_within(guard, "ticking counter", 0u64, || {
                let reads = reads.clone();
                async move { reads.fetch_add(1, Ordering::SeqCst) + 1 }
            }),
        ));
        let message = result.expect_err("a counter that ticks on every read has no fixed point");
        assert!(
            message.starts_with("[ticking counter] no fixed point within the 200ms hang guard")
                && message.contains("the sample still changed between two engine turns"),
            "{message}"
        );
    }

    /// Owed work alone holds the fixed point, and the failure names the stage.
    #[test]
    fn owed_work_holds_the_fixed_point_and_is_named() {
        let rt = runtime();
        let probe: OwedProbe = Rc::new(|| Box::pin(async { vec!["org-writeback".to_string()] }));
        let result = rt.block_on(with_owed_probe(
            probe,
            fixed_point_within(Duration::from_millis(200), "steady", 7u64, || async {
                7u64
            }),
        ));
        let message =
            result.expect_err("a stage that always owes work never lets the state settle");
        assert!(
            message.contains("stages still owe work: [\"org-writeback\"]"),
            "{message}"
        );
    }
}
