//! A SQL statement counts in the window that issued it and in no other, and
//! only when the window's own work issued it — whenever its span ends. The SQL
//! actor drops its handle on the caller's span after it answered, so the span
//! can end after the caller opened or counted a window.

use futures::FutureExt;
use holon_api::periodic::mark_periodic;
use holon_integration_tests::test_tracing::SpanCollector;
use holon_integration_tests::test_tracing::begin_test_scope;
use holon_integration_tests::test_tracing::harness_probe;
use proptest::prelude::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Read,
    Write,
    Ddl,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cause {
    Own,
    ClockTick,
    HarnessProbe,
}

const KINDS: [Kind; 3] = [Kind::Read, Kind::Write, Kind::Ddl];
const CAUSES: [Cause; 3] = [Cause::Own, Cause::ClockTick, Cause::HarnessProbe];
const LONGEST_HOLD: usize = 8;

#[derive(Debug, Clone, Copy)]
struct Statement {
    kind: Kind,
    cause: Cause,
    binding: usize,
    /// How many later steps pass before the last handle of its span drops.
    held_for: usize,
}

/// The steps are the `before` statements, the opening of the window, the
/// `inside` statements and the count.
#[derive(Debug, Clone)]
struct Plan {
    before: Vec<Statement>,
    inside: Vec<Statement>,
}

fn statement() -> impl Strategy<Value = Statement> {
    (
        proptest::sample::select(&KINDS[..]),
        proptest::sample::select(&CAUSES[..]),
        0..2usize,
        0..=LONGEST_HOLD,
    )
        .prop_map(|(kind, cause, binding, held_for)| Statement {
            kind,
            cause,
            binding,
            held_for,
        })
}

fn plan() -> impl Strategy<Value = Plan> {
    (
        proptest::collection::vec(statement(), 0..5),
        proptest::collection::vec(statement(), 0..8),
    )
        .prop_map(|(before, inside)| Plan { before, inside })
}

/// Runs `statement` under its cause and returns a handle on its ended work.
fn issue(statement: Statement) -> tracing::Span {
    let run = || {
        let params_fp = statement.binding;
        let span = match statement.kind {
            Kind::Read => tracing::info_span!("query", sql = "SELECT one", params_fp),
            Kind::Write => tracing::info_span!("execute", sql = "UPDATE one", params_fp),
            Kind::Ddl => tracing::info_span!("execute_ddl", sql = "CREATE one"),
        };
        span.in_scope(|| {});
        span
    };
    match statement.cause {
        Cause::Own => run(),
        Cause::ClockTick => {
            let pass = tracing::info_span!(parent: None, "clock_scheduler.tick");
            mark_periodic(&pass, "clock-scheduler");
            pass.in_scope(run)
        }
        Cause::HarnessProbe => harness_probe("test::probe", async { run() })
            .now_or_never()
            .expect("the probe never waits"),
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Counts {
    reads: usize,
    writes: usize,
    ddl: usize,
    probe_spans: usize,
    worst_read_repeat: Option<usize>,
    reads_of_every_cause: usize,
    origins_of_every_cause: usize,
}

fn counted(collector: &SpanCollector) -> Counts {
    let metrics = collector.snapshot();
    Counts {
        reads: metrics.sql_read_count,
        writes: metrics.sql_write_count(),
        ddl: metrics.sql_ddl_count,
        probe_spans: metrics.harness_probe_span_count,
        worst_read_repeat: metrics.worst_read_repeat().map(|(_, n)| n),
        reads_of_every_cause: collector.sql_breakdown().reads.iter().map(|r| r.1).sum(),
        origins_of_every_cause: collector.queries_by_origin().total_queries,
    }
}

fn expected(inside: &[Statement]) -> Counts {
    let count = |keep: &dyn Fn(&Statement) -> bool| inside.iter().filter(|s| keep(s)).count();
    let own = |kind| count(&|s| s.cause == Cause::Own && s.kind == kind);
    let own_reads_of =
        |binding| count(&|s| s.cause == Cause::Own && s.kind == Kind::Read && s.binding == binding);
    let every_read = count(&|s| s.kind == Kind::Read);
    Counts {
        reads: own(Kind::Read),
        writes: own(Kind::Write),
        ddl: own(Kind::Ddl),
        // The probe's own span and the statement under it.
        probe_spans: 2 * count(&|s| s.cause == Cause::HarnessProbe),
        worst_read_repeat: Some(own_reads_of(0).max(own_reads_of(1))).filter(|n| *n > 1),
        reads_of_every_cause: every_read,
        origins_of_every_cause: every_read,
    }
}

fn check(plan: &Plan) {
    let collector = SpanCollector::global();
    begin_test_scope();
    collector.reset();

    let mut held: Vec<(usize, tracing::Span)> = Vec::new();
    let mut step = 0;
    let mut pass_step = |held: &mut Vec<(usize, tracing::Span)>| {
        held.retain(|(until, _)| *until > step);
        step += 1;
        step
    };
    let mut run = |statements: &[Statement], held: &mut Vec<(usize, tracing::Span)>| {
        for statement in statements {
            let now = pass_step(held);
            let span = issue(*statement);
            if statement.held_for > 0 {
                held.push((now + statement.held_for, span));
            }
        }
        pass_step(held);
    };

    run(&plan.before, &mut held);
    collector.reset();
    run(&plan.inside, &mut held);

    let expected = expected(&plan.inside);
    assert_eq!(counted(collector), expected, "at the count: {plan:?}");
    drop(held);
    assert_eq!(
        counted(collector),
        expected,
        "after the last handle dropped: {plan:?}"
    );
}

fn own_read(held_for: usize) -> Statement {
    Statement {
        kind: Kind::Read,
        cause: Cause::Own,
        binding: 0,
        held_for,
    }
}

/// The clock scheduler reads its grains at its start, and the actor lets go of
/// that read only after the window opened.
fn start_read_ends_inside_the_window() -> Plan {
    let tick = Statement {
        cause: Cause::ClockTick,
        ..own_read(0)
    };
    Plan {
        before: vec![own_read(2)],
        inside: vec![own_read(0), tick, tick, tick],
    }
}

/// The actor lets go of the window's own read only after the count.
fn own_read_ends_after_the_count() -> Plan {
    let poll = Statement {
        cause: Cause::HarnessProbe,
        binding: 1,
        ..own_read(0)
    };
    Plan {
        before: vec![],
        inside: vec![poll, poll, own_read(LONGEST_HOLD)],
    }
}

/// Each kind under each cause, before and inside the window, let go at once
/// and late.
fn one_plan_per_member() -> Vec<Plan> {
    let mut plans = Vec::new();
    for kind in KINDS {
        for cause in CAUSES {
            for held_for in [0, 2, LONGEST_HOLD] {
                let statement = Statement {
                    kind,
                    cause,
                    binding: 0,
                    held_for,
                };
                plans.push(Plan {
                    before: vec![statement],
                    inside: vec![own_read(0)],
                });
                plans.push(Plan {
                    before: vec![],
                    inside: vec![statement, own_read(0)],
                });
            }
        }
    }
    plans
}

#[test]
fn a_read_issued_before_the_window_is_not_counted_when_it_ends_inside() {
    check(&start_read_ends_inside_the_window());
}

#[test]
fn a_read_issued_inside_the_window_is_counted_while_it_is_open() {
    check(&own_read_ends_after_the_count());
}

#[test]
fn a_statement_counts_only_in_the_window_that_issued_it() {
    for plan in one_plan_per_member() {
        check(&plan);
    }
    proptest!(|(plan in plan())| check(&plan));
}
