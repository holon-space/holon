//! `inv-no-observed-errors` — no SWALLOWED error/panic escaped this transition.
//!
//! ## Why this exists (the advice `No id found` escape, 2026-07-09)
//! The advice weaver's suppression watch enriched an id-less junction row and
//! panicked on a background `tokio-rt-worker`. Task isolation SWALLOWED it: the
//! deterministic `advice_step6` stayed green with the panic sitting in its log,
//! and the keystone only felt it indirectly (dropped blocks). The existing
//! `inv-no-errors` watches the frontend publish-error tracker only, so it was
//! blind to a raw panic / `tracing::error!`.
//!
//! This invariant closes that class directly with a PROCESS-WIDE observability
//! surface: [`crate::test_tracing`] captures every ERROR-level tracing EVENT
//! and every PANIC on any thread (spawned workers included) into the global
//! span collector. The read cap hands a check the problems no check read yet,
//! and the per-transition reset drops only what a check read, so a problem
//! logged after its transition's check fails the next one.
//!
//! Ref-less (mirrors [`crate::pbt::composed::span_metrics::ComposedBudget`]):
//! the problems live in the global collector, not the reference `CapMap`.

use holon_pbt_core::composition::CapMap;
use holon_pbt_core::invariant::Invariant;
use holon_pbt_core::invariant::InvariantId;
use holon_pbt_core::invariant::InvariantResult;

use crate::test_tracing::SpanCollector;

/// What one check reads: the problems no earlier check read, pre-formatted
/// for the failure message.
#[derive(Debug, Default)]
pub struct Observed {
    pub problems: Vec<String>,
    /// Problems logged after the check of an earlier transition had read the
    /// window.
    pub carried: Vec<String>,
    /// The files the model held armed at the checks of the transition the
    /// `carried` problems were logged in.
    pub held_when_carried: std::collections::BTreeSet<String>,
}

/// Read cap: the swallowable problems (ERROR events + panics) no check has
/// read yet, given the files the model holds armed now.
#[holon_macros::capmap_adapter]
pub trait ObservedProblems {
    fn observed_problems(&self, held: &std::collections::BTreeSet<String>) -> Observed;
}

/// Provider reading the process-global [`SpanCollector`].
#[derive(Default)]
pub struct ComposedObservedErrors {
    held: std::sync::Mutex<HeldByTransition>,
}

/// The files held at the checks of the current transition and of the one
/// before it.
#[derive(Default)]
struct HeldByTransition {
    transition: u64,
    current: std::collections::BTreeSet<String>,
    previous: std::collections::BTreeSet<String>,
}

impl ComposedObservedErrors {
    pub fn new() -> Self {
        Self::default()
    }
}

impl ObservedProblems for ComposedObservedErrors {
    fn observed_problems(&self, held: &std::collections::BTreeSet<String>) -> Observed {
        let read = SpanCollector::global().problems_for_judge();
        let mut by_transition = self.held.lock().expect("held files poisoned");
        if by_transition.transition != read.transition {
            by_transition.previous = std::mem::take(&mut by_transition.current);
            by_transition.transition = read.transition;
        }
        by_transition.current.extend(held.iter().cloned());
        let text = |problems: Vec<crate::test_tracing::CapturedProblem>| {
            problems.iter().map(|p| p.to_string()).collect()
        };
        Observed {
            problems: text(read.fresh),
            carried: text(read.carried),
            held_when_carried: by_transition.previous.clone(),
        }
    }
}

/// A write the test armed the disk to refuse, on a file whose write-back the
/// model holds: the refusal IS the scenario, and prod must disclose it loudly.
fn is_an_armed_write_refusal(problem: &str, held: &std::collections::BTreeSet<String>) -> bool {
    problem.contains("injected failure between temp write and rename")
        && held.iter().any(|file| problem.contains(file.as_str()))
}

/// iroh logs this when noq refuses to close a redundant path, so no path
/// changes; a connection that then dies fails the sync operation on its own.
/// Remove once iroh stops logging the refused close at ERROR.
fn is_irohs_refused_redundant_path_close(problem: &str) -> bool {
    problem.starts_with("[ERROR] iroh::socket::remote_map::remote_state (")
        && problem.ends_with("): could not close last open path")
}

/// Fails when any ERROR-level tracing event or panic was captured during the
/// transition window — the swallowed-error guard the advice panic slipped past.
pub struct InvNoObservedErrors;

impl InvNoObservedErrors {
    pub const ID: InvariantId = InvariantId("inv-no-observed-errors");
}

#[allow(async_fn_in_trait)]
impl Invariant<CapMap, CapMap> for InvNoObservedErrors {
    fn id(&self) -> InvariantId {
        Self::ID
    }

    async fn check(&self, reference: &CapMap, sut: &CapMap) -> InvariantResult {
        let held = reference
            .get::<dyn holon_pbt_core::capabilities::RefCopies>()
            .map(|r| r.write_held().files)
            .unwrap_or_default();
        Self::judge(sut, &held)
    }
}

impl InvNoObservedErrors {
    /// The verdict on what `sut` observed, given the files the model holds
    /// armed now.
    pub fn judge(
        sut: &dyn ObservedProblems,
        held: &std::collections::BTreeSet<String>,
    ) -> InvariantResult {
        let observed = sut.observed_problems(held);
        let unallowed = |p: &String, held: &std::collections::BTreeSet<String>| {
            !is_an_armed_write_refusal(p, held) && !is_irohs_refused_redundant_path_close(p)
        };
        let held_when_carried = &observed.held_when_carried | held;
        let carried: Vec<String> = observed
            .carried
            .iter()
            .filter(|p| unallowed(p, &held_when_carried))
            .map(|p| format!("{CARRIED}: {p}"))
            .collect();
        let fresh: Vec<String> = observed
            .problems
            .iter()
            .filter(|p| unallowed(p, held))
            .cloned()
            .collect();
        match (carried.len(), fresh.len()) {
            (0, 0) => InvariantResult::Ok,
            (0, n) => InvariantResult::Fail(format!(
                "[inv-no-observed-errors] {n} swallowed problem(s) (ERROR log / panic) during this \
                 transition — a green run is hiding a real failure:\n  {}",
                fresh.join("\n  "),
            )),
            (c, n) => InvariantResult::Fail(format!(
                "[inv-no-observed-errors] {CARRIED}: {c} swallowed problem(s) (ERROR log / \
                 panic), and {n} during this transition — a green run is hiding a real failure:\n  {}",
                carried
                    .into_iter()
                    .chain(fresh)
                    .collect::<Vec<_>>()
                    .join("\n  "),
            )),
        }
    }
}

/// Marks a problem logged after the check of an earlier transition had read
/// the window.
pub const CARRIED: &str = "logged after an earlier transition's check";

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// Fixture provider — canned problems, NO process-global state, so it can't
    /// pollute other tests reading the shared collector (the trap the first cut
    /// of these tests fell into).
    struct FixtureProblems(Vec<String>);
    impl ObservedProblems for FixtureProblems {
        fn observed_problems(&self, held: &std::collections::BTreeSet<String>) -> Observed {
            Observed {
                problems: self.0.clone(),
                carried: Vec::new(),
                held_when_carried: held.clone(),
            }
        }
    }

    fn map(problems: Vec<String>) -> CapMap {
        let mut caps = CapMap::new();
        caps.insert(Arc::new(FixtureProblems(problems)) as Arc<dyn ObservedProblems>);
        caps
    }

    /// Clean surface (no problems captured) ⇒ passes.
    #[tokio::test]
    async fn ok_when_no_problems() {
        let sut = map(Vec::new());
        assert!(matches!(
            InvNoObservedErrors.check(&CapMap::new(), &sut).await,
            InvariantResult::Ok
        ));
    }

    /// Catch: a captured problem (the shape a swallowed background-worker panic
    /// like the advice `No id found` would produce) ⇒ the invariant fails loud.
    #[tokio::test]
    async fn fails_when_a_problem_was_captured() {
        let sut = map(vec![
            "[PANIC] tokio-rt-worker (crates/holon-profiles/src/lib.rs:770): No id found"
                .to_string(),
        ]);
        match InvNoObservedErrors.check(&CapMap::new(), &sut).await {
            InvariantResult::Fail(msg) => {
                assert!(
                    msg.contains("No id found"),
                    "message must surface the problem: {msg}"
                );
            }
            other => panic!("expected Fail on a captured problem, got {other:?}"),
        }
    }

    const IROH_REFUSED_CLOSE: &str = "[ERROR] iroh::socket::remote_map::remote_state \
        (/registry/iroh-1.4.1/src/socket/remote_map/remote_state.rs:723): \
        could not close last open path";

    #[tokio::test]
    async fn irohs_refused_redundant_path_close_is_not_a_problem() {
        let sut = map(vec![IROH_REFUSED_CLOSE.to_string()]);
        assert!(matches!(
            InvNoObservedErrors.check(&CapMap::new(), &sut).await,
            InvariantResult::Ok
        ));
    }

    #[tokio::test]
    async fn another_error_from_the_same_iroh_target_still_fails() {
        let other = IROH_REFUSED_CLOSE.replace("could not close last open path", "actor died");
        let sut = map(vec![other]);
        assert!(matches!(
            InvNoObservedErrors.check(&CapMap::new(), &sut).await,
            InvariantResult::Fail(_)
        ));
    }

    #[tokio::test]
    async fn the_same_message_from_another_target_still_fails() {
        let other =
            IROH_REFUSED_CLOSE.replace("iroh::socket::remote_map::remote_state", "holon_loro");
        let sut = map(vec![other]);
        assert!(matches!(
            InvNoObservedErrors.check(&CapMap::new(), &sut).await,
            InvariantResult::Fail(_)
        ));
    }
}
