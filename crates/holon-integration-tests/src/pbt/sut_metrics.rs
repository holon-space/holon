//! OTel / performance-metrics component for the PBT SUT.
//!
//! @pbt kind sut-arm
//! @pbt covers all-slices (span-metrics) — non-functional SUT arm:
//! per-transition   span/RSS/wall metrics feeding `inv-sql-budget` (latency SLO
//! teeth).
//!
//! Owns the per-transition span collector and RSS sampling. Hosted by the
//! composed `span_metrics` component (`composed/span_metrics.rs`), which
//! forwards the lifecycle hooks — `on_transition_start` (reset before each
//! transition) and `sql_budget_report` (the `inv-sql-budget` body) — so no
//! other module reads the raw span/RSS state directly. (The whole-case
//! `PBT_MATVIEW_METRICS` drop report died with the `E2ESut` monolith; re-host
//! it on the span_metrics component if case-level dumps are wanted again.)
//!
//! Most state and behaviour is gated on `otel-testing`; without that feature
//! the lifecycle hooks become no-ops.

use std::cell::RefCell;
use std::time::Duration;

#[cfg(feature = "otel-testing")]
use super::reference_state::ReferenceState;
#[cfg(feature = "otel-testing")]
use crate::pbt::invariants::bodies::sql_budget::SqlBudgetReport;
#[cfg(feature = "otel-testing")]
use crate::pbt::transitions::E2ETransition;

/// Per-transition performance metrics owned by the SUT.
pub(super) struct MetricsSut {
    /// In-memory OTel span collector for non-functional invariants.
    #[cfg(feature = "otel-testing")]
    span_collector: crate::test_tracing::SpanCollector,
    /// Wall-clock start of the last transition (for wall-time budget checks).
    #[cfg(feature = "otel-testing")]
    last_transition_start: Option<std::time::Instant>,
    /// RSS (bytes) captured before the last transition started.
    #[cfg(feature = "otel-testing")]
    rss_before: usize,
    /// RSS (bytes) at the very start of the PBT run, for cumulative growth.
    #[cfg(feature = "otel-testing")]
    rss_baseline: usize,
    /// Process-wide unattributed-span count sampled when the transition
    /// started, so the report can disclose how many spans THIS window failed
    /// to charge rather than a cumulative process total.
    #[cfg(feature = "otel-testing")]
    unattributed_before: usize,
    /// Span metrics + wall/RSS frozen at invariant-check start
    /// ([`Self::freeze_at_check_start`]), so the budget measures the
    /// transition itself (apply + settle) — NOT the invariant bodies' own
    /// SQL reads, which used to leak into the window because
    /// `inv-sql-budget` dispatches after every other invariant body and
    /// made the measured counts nondeterministic.
    #[cfg(feature = "otel-testing")]
    frozen_at_check: RefCell<Option<FrozenCheckMetrics>>,
}

/// See [`MetricsSut::freeze_at_check_start`].
#[cfg(feature = "otel-testing")]
struct FrozenCheckMetrics {
    metrics: crate::test_tracing::TransitionMetrics,
    wall: Duration,
    rss_after: usize,
    /// Frozen for the same reason as `metrics`: sampled live these would
    /// attribute the invariant bodies' own reads, which dwarf the transition's.
    origin: crate::test_tracing::QueryOriginBreakdown,
    breakdown: crate::test_tracing::SqlBreakdown,
    /// Spans emitted while this window was open that no scope could be charged
    /// for — the window measured LESS work than it drove.
    unattributed: usize,
}

impl MetricsSut {
    pub(super) fn new() -> Self {
        // A case's observability window opens here for harnesses that do not go
        // through `ComposedSut::init_test` (slice tests, the `teeth` lockstep
        // harness): without a scope, `on_transition_start`'s `reset` and the
        // observed-errors read would have no window to address.
        #[cfg(feature = "otel-testing")]
        crate::test_tracing::ensure_test_scope();
        Self {
            #[cfg(feature = "otel-testing")]
            span_collector: crate::test_tracing::SpanCollector::global().clone(),
            #[cfg(feature = "otel-testing")]
            last_transition_start: None,
            #[cfg(feature = "otel-testing")]
            rss_before: 0,
            #[cfg(feature = "otel-testing")]
            rss_baseline: 0,
            #[cfg(feature = "otel-testing")]
            unattributed_before: 0,
            #[cfg(feature = "otel-testing")]
            frozen_at_check: RefCell::new(None),
        }
    }

    /// Freeze span metrics, wall time, and RSS at the start of invariant
    /// checking. `sql_budget_report` consumes this snapshot instead of
    /// sampling live, so the SQL the other invariant bodies issue (full
    /// `block_raw` scans, fresh-tree re-renders) cannot pollute the
    /// transition's budget window. Called by `run_invariant_registry_gated`
    /// right after the shared settle.
    #[cfg(feature = "otel-testing")]
    pub(super) fn freeze_at_check_start(&self) {
        let metrics = self.span_collector.snapshot();
        let wall = self
            .last_transition_start
            .map(|t| t.elapsed())
            .unwrap_or_default();
        let rss_after = crate::test_tracing::current_rss_bytes();
        let origin = self.span_collector.queries_by_origin();
        let breakdown = self.span_collector.sql_breakdown();
        let unattributed =
            crate::test_tracing::unattributed_span_count() - self.unattributed_before;
        *self.frozen_at_check.borrow_mut() = Some(FrozenCheckMetrics {
            metrics,
            wall,
            rss_after,
            origin,
            breakdown,
            unattributed,
        });
    }

    /// The frozen window's (deduplicated reads, writes) — a PEEK, unlike
    /// [`Self::sql_budget_report`], which consumes the snapshot. The trend
    /// accumulator reads through this so both consumers score the identical
    /// window instead of sampling the collector twice.
    #[cfg(feature = "otel-testing")]
    pub(super) fn frozen_counters(&self) -> Option<(usize, usize)> {
        self.frozen_at_check
            .borrow()
            .as_ref()
            .map(|f| (f.metrics.dedup_read_count(), f.metrics.sql_write_count()))
    }

    /// Snapshot the previous transition's `query` ancestor chains into the
    /// case-level accumulator (when `PBT_MATVIEW_METRICS=1`), then reset the
    /// span collector and re-sample wall-clock/RSS for the transition that is
    /// about to run. Called from both the `proptest-state-machine` `apply`
    /// hook and the `phased` harness so both paths get per-transition
    /// metric isolation. No-op without `otel-testing`.
    #[cfg(feature = "otel-testing")]
    pub(super) fn on_transition_start(&mut self) {
        self.span_collector.reset_transition();
        self.unattributed_before = crate::test_tracing::unattributed_span_count();
        *self.frozen_at_check.borrow_mut() = None;
        self.last_transition_start = Some(std::time::Instant::now());
        let rss_now = crate::test_tracing::current_rss_bytes();
        self.rss_before = rss_now;
        if self.rss_baseline == 0 {
            self.rss_baseline = rss_now;
        }
    }

    #[cfg(not(feature = "otel-testing"))]
    pub(super) fn on_transition_start(&mut self) {}

    /// Port of the inline `inv-sql-budget` block: snapshot span metrics for
    /// the last transition, emit all telemetry side-effects (summary line,
    /// N+1 list, flamegraph, detail, memory diagnosis), and return the budget
    /// pass/fail decision. Error violations are returned only when
    /// `HOLON_PERF_BUDGET` enforcement is on; otherwise they're logged as
    /// `BUDGET OFF`. Breaches of a PINNED ceiling
    /// (`transition_budgets::Violation::PinnedError`) are returned
    /// unconditionally and flip the report to enforced.
    /// `last_transition` is owned by `E2ESut` (it's not a metric) and passed
    /// in.
    #[cfg(feature = "otel-testing")]
    pub(super) fn sql_budget_report(
        &self,
        last_transition: &E2ETransition,
        ref_state: &ReferenceState,
    ) -> SqlBudgetReport {
        use super::transition_budgets;

        // Consume the snapshot frozen at check-start: the budget must measure
        // the transition (apply + settle), not the SQL the other invariant
        // bodies issued while running before this one.
        let FrozenCheckMetrics {
            metrics,
            wall: wall_time,
            rss_after,
            origin,
            breakdown,
            unattributed,
        } = self
            .frozen_at_check
            .borrow_mut()
            .take()
            .expect("freeze_at_check_start must run before sql_budget_report");
        let key = transition_budgets::transition_key(last_transition);

        let memory = transition_budgets::MemoryMetrics {
            rss_before: self.rss_before,
            rss_after,
            rss_baseline: self.rss_baseline,
        };

        let expected = transition_budgets::expected_sql(last_transition, ref_state);
        let render_summary: String = if metrics.render_count > 0 {
            let components: Vec<_> = metrics
                .render_by_component
                .iter()
                .map(|(c, n)| format!("{c}={n}"))
                .collect();
            format!(
                " renders={} [{}]",
                metrics.render_count,
                components.join(",")
            )
        } else {
            String::new()
        };
        let cdc_summary: String = if metrics.cdc_ingest_count > 0 || metrics.cdc_emission_count > 0
        {
            format!(
                " cdc_in={} cdc_out={}",
                metrics.cdc_ingest_count, metrics.cdc_emission_count
            )
        } else {
            String::new()
        };
        let perf_summary = format!(
            " apply={}ms check={}ms settle={}ms pre_inv16={}ms live_mirrors={}ms \
             assert_quiet={}ms inv10_drain={}ms mark_proc={}ms×{}",
            metrics.apply_transition_total.as_millis(),
            metrics.check_invariants_total.as_millis(),
            metrics.settle_total.as_millis(),
            metrics.pre_inv16_settle_total.as_millis(),
            metrics.live_mirrors_total.as_millis(),
            metrics.assert_quiescent_total.as_millis(),
            metrics.inv10_watch_drain.as_millis(),
            metrics.mark_processed_total.as_millis(),
            metrics.mark_processed_count,
        );
        // `state=` carries the cardinalities every budget formula is a function
        // of, so a breach can be re-derived from the log alone instead of
        // re-instrumenting the run.
        //
        // NOT free and not output-inert: this recomputes
        // `main_rendered_block_ids()` on EVERY transition, armed or not, and
        // every budget line gains the tag. Accepted — without these
        // cardinalities a breach cannot be told from a bigger draw, which is
        // the confusion that left this gate unarmed and unexamined.
        let state_summary = {
            use holon_pbt_core::capabilities::RefSqlCardinality;
            format!(
                " state=b{}/d{}/w{}/r{}",
                ref_state.block_count(),
                ref_state.document_count(),
                ref_state.active_watch_count(),
                ref_state.main_rendered_block_ids().len(),
            )
        };
        // Spans no scope could be charged for mean this window measured LESS
        // work than it drove (a thread emitting them was never bound to a test
        // scope while several were open). Disclosed inline rather than left to
        // silently shrink a budget.
        //
        // The counter behind this delta is process-cumulative, so under
        // parallelism a concurrent test's unattributed spans land in this
        // number too: read it as "somebody lost spans while this window was
        // open", never as attribution. It can only over-report — an
        // unattributed span is by definition in nobody's window, so a non-zero
        // reading can never mean this budget was measured against too much.
        let unattributed_summary = if unattributed == 0 {
            String::new()
        } else {
            format!(" UNATTRIBUTED-SPANS={unattributed}")
        };
        let stamp_summary = match metrics.hash_stamp_write_count {
            0 => String::new(),
            n => format!(" idle_hash_stamps={n}"),
        };
        let stamp_summary = match metrics.integration_status_write_count {
            0 => stamp_summary,
            n => format!("{stamp_summary} integration_status_writes={n}"),
        };
        let periodic_summary = match metrics.periodic_span_count {
            0 => String::new(),
            n => format!(" periodic_spans_excluded={n}"),
        };
        let probe_summary = match metrics.harness_probe_span_count {
            0 => String::new(),
            n => format!(" harness_probe_spans_excluded={n}"),
        };
        eprintln!(
            "[inv-sql-budget] {key}: reads={} (dedup {})/{} writes={}/{}{stamp_summary} ddl={}/{} tol={} \
             max_q={}ms wall={}ms spans={} rss={delta:+.1}MB \
             (cum={cum:+.1}MB){state_summary}{render_summary}{cdc_summary}{perf_summary}\
             {periodic_summary}{probe_summary}{unattributed_summary}",
            metrics.sql_read_count,
            metrics.dedup_read_count(),
            expected.reads,
            metrics.sql_write_count(),
            expected.writes,
            metrics.sql_ddl_count,
            expected.ddl,
            expected.tolerance,
            metrics.max_query_duration.as_millis(),
            wall_time.as_millis(),
            metrics.total_span_count,
            delta = memory.rss_delta_mb(),
            cum = memory.cumulative_growth_mb(),
        );

        // A refused timing environment or an unwritable ledger fails the run
        // like a pinned breach: there is no verdict to fall back to.
        let (violations, timing_error) = match transition_budgets::check_budget(
            last_transition,
            ref_state,
            &metrics,
            wall_time,
            Some(&memory),
        ) {
            Ok(violations) => (violations, None),
            Err(e) => (Vec::new(), Some(format!("[inv-sql-budget] {key}: {e}"))),
        };
        let enforce = std::env::var("HOLON_PERF_BUDGET")
            .map(|v| v != "0")
            .unwrap_or(false);

        // A memory diagnosis is a report, so it fires in `measure` too — the
        // mode decides what FAILS, never what is observed.
        let has_memory_violation = violations.iter().any(|v| match v {
            transition_budgets::Violation::Error(msg) => msg.contains("rss_"),
            transition_budgets::Violation::Measured { metric, .. } => {
                matches!(
                    metric,
                    transition_budgets::Metric::RssDeltaBytes
                        | transition_budgets::Metric::RssCumulativeBytes
                )
            }
            _ => false,
        });
        if has_memory_violation {
            transition_budgets::diagnose_memory(&key);
        }

        // A pinned breach fails the run on its own, so the report must declare
        // itself enforced even when `HOLON_PERF_BUDGET` is off — otherwise
        // `InvSqlBudget` would downgrade it to `Skipped`.
        let mut pinned_breach = timing_error.is_some();
        let mut errors: Vec<String> = timing_error.into_iter().collect();
        for v in &violations {
            match v {
                transition_budgets::Violation::Warning(msg) => {
                    eprintln!("[inv-sql-budget WARN] {msg}");
                }
                transition_budgets::Violation::Error(msg) => {
                    if enforce {
                        errors.push(msg.clone());
                    } else {
                        eprintln!("[inv-sql-budget BUDGET OFF] {msg}");
                    }
                }
                transition_budgets::Violation::PinnedError(msg) => {
                    eprintln!("[inv-sql-budget PINNED] {msg}");
                    pinned_breach = true;
                    errors.push(msg.clone());
                }
                transition_budgets::Violation::Measured { message, .. } => {
                    eprintln!("[inv-sql-budget MEASURED] {message}");
                }
            }
        }
        let enforce = enforce || pinned_breach;

        if !metrics.duplicate_sql.is_empty() {
            eprintln!(
                "[inv-sql-budget N+1] {key}: {} distinct SQL texts fired multiple times:",
                metrics.duplicate_sql.len()
            );
            for dup in &metrics.duplicate_sql {
                // Same statement + same bindings re-executed is redundant work;
                // same statement over distinct bindings is fan-out (one render
                // per sidebar, per-row lookups, …) — only an N+1 if the count
                // is out of line.
                let bindings = if dup.distinct_bindings <= 1 {
                    "identical bindings — redundant".to_string()
                } else {
                    format!("{} distinct bindings — fan-out", dup.distinct_bindings)
                };
                // The fan is only legitimate if each binding ran once; anything
                // above that is the same consumer re-asking.
                let verdict = if dup.max_repeat_per_binding <= 1 {
                    "LEGITIMATE".to_string()
                } else {
                    format!("REDUNDANT x{}/binding", dup.max_repeat_per_binding)
                };
                // Origin turns "this text ran 146 times" into "WHO ran it 146
                // times". A single origin fits inline; several stay SPLIT —
                // collapsing them is exactly what forced the last attribution
                // round to guess by co-occurrence.
                match dup.by_origin.as_slice() {
                    [(chain, _)] => eprintln!(
                        "  {}x ({bindings}) [{verdict}]: {} origin={chain}",
                        dup.count, dup.sql
                    ),
                    origins => {
                        eprintln!(
                            "  {}x ({bindings}) [{verdict}]: {} origins={}",
                            dup.count,
                            dup.sql,
                            origins.len()
                        );
                        for (chain, subcount) in origins {
                            eprintln!("      {subcount:>4}x origin={chain}");
                        }
                    }
                }
            }
        }

        crate::test_tracing::maybe_write_flamegraph(&self.span_collector, &key);
        if std::env::var("HOLON_PERF_DETAIL").is_ok() {
            eprintln!("[inv-sql-budget DETAIL] {key}:\n{breakdown}");
            // Which subsystem entered the SQL path: the only thing that turns
            // "this text ran 146 times" into an actionable caller.
            eprintln!("[inv-sql-budget ORIGIN] {key}:\n{origin}");
        }

        SqlBudgetReport {
            enforce,
            errors,
            observed_statements: metrics.sql_read_count
                + metrics.sql_write_count()
                + metrics.sql_ddl_count,
        }
    }
}

#[cfg(all(test, feature = "otel-testing"))]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use holon_pbt_core::capabilities::RefCopies;
    use holon_pbt_core::capabilities::WriteHeld;
    use holon_pbt_core::composition::CapMap;
    use holon_pbt_core::invariant::Invariant;
    use holon_pbt_core::invariant::InvariantResult;
    use proptest::prelude::*;

    use super::MetricsSut;
    use crate::pbt::composed::observed_errors::ComposedObservedErrors;
    use crate::pbt::composed::observed_errors::InvNoObservedErrors;
    use crate::pbt::composed::observed_errors::ObservedProblems;

    /// When a transition's background work logs its ERROR: relative to that
    /// transition's check and to the reset that starts the next transition.
    #[derive(Clone, Copy, Debug)]
    enum LogsAt {
        BeforeCheck,
        BetweenCheckAndNextReset,
        AfterNextReset,
        /// The transition is a reboot whose shutdown or boot logs the ERROR,
        /// after the transition began and before its span window opens.
        DuringReboot,
    }

    /// One transition: when its late log lands, whether that log is the
    /// refusal of a write the model holds armed during this transition only,
    /// and whether a check runs in it.
    #[derive(Clone, Copy, Debug)]
    struct Draw {
        at: LogsAt,
        armed: bool,
        checked: bool,
    }

    /// Every class at least once, then any number more, in any order; any
    /// transition may run no check, as a chain that steps several times
    /// before it checks does.
    fn schedules() -> impl Strategy<Value = Vec<Draw>> {
        let class = prop_oneof![
            Just(LogsAt::BeforeCheck),
            Just(LogsAt::BetweenCheckAndNextReset),
            Just(LogsAt::AfterNextReset),
            Just(LogsAt::DuringReboot),
        ];
        let every_class = Just(vec![
            LogsAt::BeforeCheck,
            LogsAt::BetweenCheckAndNextReset,
            LogsAt::AfterNextReset,
            LogsAt::DuringReboot,
        ]);
        (every_class, prop::collection::vec(class, 0..4))
            .prop_flat_map(|(mut all, extra)| {
                all.extend(extra);
                let n = all.len();
                (
                    Just(all).prop_shuffle(),
                    prop::collection::vec(any::<bool>(), n),
                    prop::collection::vec(any::<bool>(), n),
                )
            })
            .prop_map(|(at, armed, checked)| {
                at.into_iter()
                    .zip(armed)
                    .zip(checked)
                    .map(|((at, armed), checked)| Draw { at, armed, checked })
                    .collect()
            })
    }

    struct HeldRef(BTreeSet<String>);

    impl RefCopies for HeldRef {
        fn model_copies(&self) -> Vec<holon_pbt_core::capabilities::ModelCopy> {
            Vec::new()
        }

        fn write_held(&self) -> WriteHeld {
            WriteHeld {
                files: self.0.clone(),
                blocks: BTreeSet::new(),
            }
        }

        fn crash_restore_copies(&self) -> std::collections::BTreeMap<String, Vec<Vec<String>>> {
            Default::default()
        }
    }

    /// A task on a scope's worker that logs `message` once released.
    struct LateLog {
        release: tokio::sync::oneshot::Sender<()>,
        logged: tokio::task::JoinHandle<()>,
    }

    impl LateLog {
        fn spawn(rt: &tokio::runtime::Runtime, message: String) -> Self {
            let (release, released) = tokio::sync::oneshot::channel();
            let logged = rt.spawn(async move {
                released.await.expect("the test releases every late log");
                tracing::error!("{message}");
            });
            Self { release, logged }
        }

        fn log_now(self, rt: &tokio::runtime::Runtime) {
            self.release.send(()).expect("the late log task is waiting");
            rt.block_on(self.logged).expect("the late log task ends");
        }
    }

    /// The check's failure text, empty when it passes.
    fn check(rt: &tokio::runtime::Runtime, held: Option<String>, sut: &CapMap) -> String {
        let mut reference = CapMap::new();
        reference.insert(Arc::new(HeldRef(held.into_iter().collect())) as Arc<dyn RefCopies>);
        match rt.block_on(InvNoObservedErrors.check(&reference, sut)) {
            InvariantResult::Ok => String::new(),
            InvariantResult::Fail(text) => text,
            other => panic!("inv-no-observed-errors answered {other:?}"),
        }
    }

    /// Opens the problem window of a transition, before any reboot of it, as
    /// the composed harness does.
    fn begin_transition() {
        crate::test_tracing::SpanCollector::global().open_problem_window();
    }

    /// The transition draw `i`'s log lands in, and the transition whose check
    /// first reads it (`schedule.len()` is the closing checked transition).
    fn logged_and_judged(schedule: &[Draw], i: usize) -> (usize, usize) {
        let logged = i + usize::from(matches!(schedule[i].at, LogsAt::AfterNextReset));
        let after = match schedule[i].at {
            LogsAt::BetweenCheckAndNextReset => i + 1,
            _ => logged,
        };
        let judged = (after..schedule.len())
            .find(|&t| schedule[t].checked)
            .unwrap_or(schedule.len());
        (logged, judged)
    }

    /// An unchecked transition whose predecessor's armed refusal lands in it,
    /// and a reboot whose boot logs before its span window opens.
    fn window_fixed_cases() -> Vec<Vec<Draw>> {
        let draw = |at, armed, checked| Draw { at, armed, checked };
        vec![
            vec![
                draw(LogsAt::AfterNextReset, true, true),
                draw(LogsAt::BeforeCheck, false, false),
            ],
            vec![draw(LogsAt::DuringReboot, false, true)],
        ]
    }

    /// The window property for one schedule.
    fn every_error_fails_one_check(schedule: &[Draw]) -> Result<(), TestCaseError> {
        let scope = crate::test_tracing::begin_test_scope();
        tracing::error!("an error from before the case started");
        crate::test_tracing::SpanCollector::global().reset();
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        builder.worker_threads(1).enable_all();
        crate::test_tracing::attach_scope_to_runtime(&mut builder, scope);
        let rt = builder.build().expect("build the runtime");
        let mut metrics = MetricsSut::new();
        let mut sut = CapMap::new();
        sut.insert(Arc::new(ComposedObservedErrors::new()) as Arc<dyn ObservedProblems>);

        let logged: Vec<(String, Option<String>)> = schedule
            .iter()
            .enumerate()
            .map(|(i, draw)| {
                let file = format!("held-{i}.org");
                if draw.armed {
                    let refusal =
                        format!("injected failure between temp write and rename of {file}");
                    (refusal, Some(file))
                } else {
                    (format!("transition {i}'s late error"), None)
                }
            })
            .collect();
        let mut failures = String::new();
        let mut after_next_reset: Option<LateLog> = None;
        for (draw, (message, held)) in schedule.iter().zip(&logged) {
            begin_transition();
            let log = LateLog::spawn(&rt, message.clone());
            let log = match draw.at {
                LogsAt::DuringReboot => {
                    log.log_now(&rt);
                    None
                }
                _ => Some(log),
            };
            metrics.on_transition_start();
            if let Some(log) = after_next_reset.take() {
                log.log_now(&rt);
            }
            let log = match (draw.at, log) {
                (LogsAt::BeforeCheck, Some(log)) => {
                    log.log_now(&rt);
                    None
                }
                (_, log) => log,
            };
            if draw.checked {
                failures += &check(&rt, held.clone(), &sut);
                failures.push('\n');
            }
            match (draw.at, log) {
                (LogsAt::BetweenCheckAndNextReset, Some(log)) => log.log_now(&rt),
                (LogsAt::AfterNextReset, Some(log)) => after_next_reset = Some(log),
                (LogsAt::BeforeCheck | LogsAt::DuringReboot, None) => {}
                (at, log) => unreachable!("{at:?} with a pending log: {}", log.is_some()),
            }
        }
        begin_transition();
        metrics.on_transition_start();
        if let Some(log) = after_next_reset.take() {
            log.log_now(&rt);
        }
        failures += &check(&rt, None, &sut);

        let carried_mark = crate::pbt::composed::observed_errors::CARRIED;
        for (i, (draw, (message, _))) in schedule.iter().zip(&logged).enumerate() {
            let (logged_in, judged) = logged_and_judged(schedule, i);
            // The refusal is allowed by the files held at a check of the
            // transition it was logged in.
            let allowed = draw.armed && logged_in == i && draw.checked;
            let lines: Vec<&str> = failures
                .lines()
                .filter(|line| line.contains(message.as_str()))
                .collect();
            prop_assert_eq!(
                lines.len(),
                usize::from(!allowed),
                "{:?} of transition {} failed {} checks: {}",
                draw,
                i,
                lines.len(),
                failures
            );
            let carried = lines
                .iter()
                .filter(|line| line.contains(carried_mark))
                .count();
            prop_assert_eq!(
                carried,
                usize::from(!allowed && logged_in < judged),
                "{:?} of transition {} logged in {}, judged in {}: carried {} times: {}",
                draw,
                i,
                logged_in,
                judged,
                carried,
                failures
            );
        }
        prop_assert!(
            !failures.contains("before the case started"),
            "a case judged an error from before it started: {failures}"
        );
        Ok(())
    }

    /// An ERROR a transition's background work logs fails exactly one check,
    /// whether it lands during the transition's reboot, before its check,
    /// between the check and the next transition's start, or after that start,
    /// and whether or not a check runs in that transition; it is marked carried
    /// exactly when logged in an earlier transition than the check that reads
    /// it; the refusal of a write the model held armed fails none when logged
    /// in a checked transition that held it; and a case's start drops what its
    /// scope held before. The fixed cases run before the random ones.
    #[test]
    fn every_error_a_transition_logs_fails_one_check() {
        for schedule in window_fixed_cases() {
            every_error_fails_one_check(&schedule)
                .unwrap_or_else(|e| panic!("fixed case {schedule:?}: {e}"));
        }
        let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig {
            cases: 32,
            failure_persistence: None,
            ..ProptestConfig::default()
        });
        runner
            .run(&schedules(), |schedule| {
                every_error_fails_one_check(&schedule)
            })
            .unwrap_or_else(|e| panic!("{e}"));
    }

    /// The slice of [`every_late_error_fails_the_case`]: a transition spawns
    /// SUT work that logs one ERROR when the test releases it.
    struct LateErrorSlice;

    #[derive(Clone, Debug)]
    struct SpawnLateError {
        message: String,
        reboots: bool,
    }

    /// Stands in for a model the test does not draw from: the test drives
    /// [`crate::pbt::composed::harness::ComposedSut`] call by call.
    struct NoModel;

    impl proptest_state_machine::ReferenceStateMachine for NoModel {
        type State = crate::pbt::reference_state::ReferenceState;
        type Transition = SpawnLateError;

        fn init_state() -> BoxedStrategy<Self::State> {
            unreachable!("the test seeds the reference itself")
        }

        fn transitions(_: &Self::State) -> BoxedStrategy<SpawnLateError> {
            unreachable!("the test draws the transitions itself")
        }

        fn apply(state: Self::State, _: &SpawnLateError) -> Self::State {
            state
        }
    }

    /// A spawned late log: its release (`true` logs, `false` ends the task
    /// without a log), and the signal that it logged.
    type Pending = (
        tokio::sync::oneshot::Sender<bool>,
        std::sync::mpsc::Receiver<()>,
    );

    thread_local! {
        /// The late logs `apply_transition` spawned on this driver thread.
        static SPAWNED: std::cell::RefCell<Vec<Pending>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    fn release_and_wait(pending: Pending) {
        let (release, logged) = pending;
        release.send(true).expect("the late log task is waiting");
        logged.recv().expect("the late log task logs");
    }

    fn release_silent(pending: Pending) {
        pending.0.send(false).expect("the late log task is waiting");
    }

    impl crate::pbt::composed::harness::ComposedSlice for LateErrorSlice {
        type Transition = SpawnLateError;
        type Machine = NoModel;
        type Handle = ();

        fn owed_probe(_: &()) -> crate::pbt::invariants::fixed_point::OwedProbe {
            crate::pbt::invariants::fixed_point::no_tracked_stages()
        }

        /// Renders nothing, so it holds no memo.
        fn invalidate_render_caches(_: &()) {}

        const REQUIRED_INVARIANTS: &'static [&'static str] = &["inv-no-observed-errors"];
        const SETTLE: std::time::Duration = std::time::Duration::ZERO;
        const MULTI_THREAD: bool = true;

        fn engagement_floor() -> Vec<&'static str> {
            Vec::new()
        }

        async fn build(
            _: &crate::pbt::op_write_cap::IdResolver,
            _: &crate::pbt::reference_state::ReferenceState,
        ) -> (CapMap, (), BTreeSet<holon_api::EntityUri>) {
            let mut caps = CapMap::new();
            caps.insert(Arc::new(ComposedObservedErrors::new()) as Arc<dyn ObservedProblems>);
            // The harness reads the SUT's block ids around every apply.
            caps.insert(Arc::new(crate::pbt::composed::fixtures::FixtureBackend {
                blocks: Vec::new(),
            })
                as Arc<dyn holon_pbt_core::capabilities::SutBackend>);
            (caps, (), BTreeSet::new())
        }

        async fn settle_after_apply((): &(), _: &CapMap) {}

        fn is_reboot(transition: &SpawnLateError) -> bool {
            transition.reboots
        }

        async fn reboot(
            (): (),
            _: CapMap,
            resolver: &crate::pbt::op_write_cap::IdResolver,
            ref_state: &crate::pbt::reference_state::ReferenceState,
            transition: &SpawnLateError,
        ) -> Option<(CapMap, ())> {
            let message = transition.message.clone();
            tokio::spawn(async move { tracing::error!("{message}") })
                .await
                .expect("the boot's log task ends");
            let (caps, (), _) = Self::build(resolver, ref_state).await;
            Some((caps, ()))
        }

        async fn note_tick_start(_: &SpawnLateError, _: &CapMap) {
            MetricsSut::new().on_transition_start();
        }

        async fn apply_transition(
            transition: &SpawnLateError,
            _: &crate::pbt::reference_state::ReferenceState,
            _: &mut CapMap,
        ) {
            MetricsSut::new().on_transition_start();
            let (release, released) = tokio::sync::oneshot::channel::<bool>();
            let (logged, on_logged) = std::sync::mpsc::channel();
            let message = transition.message.clone();
            tokio::spawn(async move {
                if released.await.expect("the test releases every late log") {
                    tracing::error!("{message}");
                    logged.send(()).expect("the test waits for the log");
                }
            });
            SPAWNED.with(|spawned| spawned.borrow_mut().push((release, on_logged)));
        }
    }

    type LateSut = crate::pbt::composed::harness::ComposedSut<LateErrorSlice>;

    /// Drives `transitions` transitions in the composed harness order (apply
    /// with its reset and settle, check, the next apply) and teardown; the
    /// transition `late.0` logs its ERROR at `late.1`. Returns the panic text
    /// of the case, empty when it passed.
    fn drive(transitions: usize, late: Option<(usize, LogsAt)>) -> String {
        use proptest_state_machine::StateMachineTest;
        let ref_state = crate::pbt::composed::subsystem_seed::seed_ref(Vec::new());
        let run = std::panic::AssertUnwindSafe(|| {
            let mut sut = LateSut::init_test(&ref_state);
            let mut after_next_reset: Option<Pending> = None;
            for i in 0..transitions {
                let at = late.filter(|(t, _)| *t == i).map(|(_, at)| at);
                let reboots = matches!(at, Some(LogsAt::DuringReboot));
                sut = LateSut::apply(
                    sut,
                    &ref_state,
                    SpawnLateError {
                        message: format!("transition {i}'s late error"),
                        reboots,
                    },
                );
                if let Some(pending) = after_next_reset.take() {
                    release_and_wait(pending);
                }
                if reboots {
                    LateSut::check_invariants(&sut, &ref_state);
                    continue;
                }
                let spawned = SPAWNED
                    .with(|spawned| spawned.borrow_mut().pop())
                    .expect("the transition spawned its late log");
                let spawned = match at {
                    Some(LogsAt::BeforeCheck) => {
                        release_and_wait(spawned);
                        None
                    }
                    Some(_) => Some(spawned),
                    None => {
                        release_silent(spawned);
                        None
                    }
                };
                LateSut::check_invariants(&sut, &ref_state);
                match (at, spawned) {
                    (Some(LogsAt::BetweenCheckAndNextReset), Some(pending)) => {
                        release_and_wait(pending)
                    }
                    (Some(LogsAt::AfterNextReset), Some(pending)) => {
                        after_next_reset = Some(pending)
                    }
                    _ => {}
                }
            }
            if let Some(pending) = after_next_reset.take() {
                release_and_wait(pending);
            }
            LateSut::teardown(sut, ref_state.clone());
        });
        match std::panic::catch_unwind(run) {
            Ok(()) => String::new(),
            Err(payload) => payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                .expect("a case fails with a text"),
        }
    }

    /// The verdict's header and the line that names `message`, in the raw
    /// or the `{:?}`-escaped panic text.
    fn verdict_lines<'a>(failure: &'a str, message: &str) -> (&'a str, &'a str) {
        let at = failure
            .find(message)
            .expect("the failure names the message");
        let before = &failure[..at];
        let line_start = before
            .rfind('\n')
            .max(before.rfind("\\n"))
            .expect("the message has its own line");
        let header_start = before[..line_start]
            .rfind("[inv-no-observed-errors]")
            .expect("the verdict has its header");
        (&before[header_start..line_start], &before[line_start..])
    }

    fn logs_at() -> impl Strategy<Value = LogsAt> {
        prop_oneof![
            Just(LogsAt::BeforeCheck),
            Just(LogsAt::BetweenCheckAndNextReset),
            Just(LogsAt::AfterNextReset),
            Just(LogsAt::DuringReboot),
        ]
    }

    /// A late error on a transition that is not the last: the next
    /// transition's reset is the one that could drop it.
    const LATE_ERROR_FIXED_CASES: &[(usize, Option<(usize, LogsAt)>)] = &[
        (3, Some((0, LogsAt::BetweenCheckAndNextReset))),
        (3, Some((1, LogsAt::BetweenCheckAndNextReset))),
        // A reboot after a checked transition, as the hand-authored case
        // headline-deleted-while-off-stays-deleted-after-reboot runs it.
        (2, Some((1, LogsAt::DuringReboot))),
    ];

    fn a_late_error_fails_the_case(
        transitions: usize,
        late: Option<(usize, LogsAt)>,
    ) -> Result<(), TestCaseError> {
        let failure = drive(transitions, late);
        match late {
            None => prop_assert_eq!(failure, String::new()),
            Some((t, at)) => {
                let message = format!("transition {t}'s late error");
                prop_assert!(
                    failure.contains(&message),
                    "{:?} at transition {} of {}: the case did not fail on it: {:?}",
                    at,
                    t,
                    transitions,
                    failure
                );
                // Logged after a check read the window and before the
                // next transition began; the last transition has none.
                let carried = match at {
                    LogsAt::BeforeCheck | LogsAt::DuringReboot => false,
                    LogsAt::BetweenCheckAndNextReset => true,
                    LogsAt::AfterNextReset => t + 1 == transitions,
                };
                let (header, line) = verdict_lines(&failure, &message);
                let carried_mark = crate::pbt::composed::observed_errors::CARRIED;
                prop_assert_eq!(
                    header.contains(carried_mark),
                    carried,
                    "{:?} header: {:?}",
                    at,
                    failure
                );
                prop_assert_eq!(
                    line.contains(carried_mark),
                    carried,
                    "{:?} line: {:?}",
                    at,
                    failure
                );
            }
        }
        Ok(())
    }

    /// In the composed harness order, an ERROR that a transition's SUT
    /// work logs fails the case and names it, whether it lands before the
    /// check, between the check and the next transition's reset, after
    /// that reset, or after the case's last check; a case whose work
    /// logs nothing passes. The fixed cases run before the random ones.
    #[test]
    fn every_late_error_fails_the_case() {
        for &(transitions, late) in LATE_ERROR_FIXED_CASES {
            a_late_error_fails_the_case(transitions, late)
                .unwrap_or_else(|e| panic!("fixed case ({transitions}, {late:?}): {e}"));
        }
        let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig {
            cases: 24,
            failure_persistence: None,
            ..ProptestConfig::default()
        });
        runner
            .run(
                &(1usize..5).prop_flat_map(|n| {
                    (Just(n), proptest::option::weighted(0.8, (0..n, logs_at())))
                }),
                |(transitions, late)| a_late_error_fails_the_case(transitions, late),
            )
            .unwrap_or_else(|e| panic!("{e}"));
    }
}
