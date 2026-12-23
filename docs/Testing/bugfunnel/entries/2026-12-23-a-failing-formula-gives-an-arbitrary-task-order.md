---
id: 2026-12-23-a-failing-formula-gives-an-arbitrary-task-order
date: 2026-12-23
gap: COVERAGE
secondary: ORACLE
model: none
status: FIXED
summary: >-
  An objective that evaluates to NaN or infinity gives an arbitrary ranking, a
  constraint that cannot be evaluated is listed as a violation, and
  `holon-engine step` panics when no transition is enabled.
---

## Bug

Found by a code review of `crates/holon-engine` (holon-work #1345), not by a
test. Three defects, one class: the user gets an order, a list entry or a panic
where an error with a reason is due.

1. `Engine::rank` returns `Ok` with an arbitrary order for a NaN objective.
2. `objective::evaluate` lists a constraint that names a missing token beside
   the constraints that are false.
3. `holon-engine step` exits with code 101 and a panic text when nothing is
   enabled.

## Root cause

1. `objective::evaluate` returned the value of the expression without a check,
   and the sort in `Engine::rank` read an undefined comparison as "equal"
   (`partial_cmp(..).unwrap_or(Equal)`).
2. `objective::evaluate` pushed the evaluation error into
   `constraint_violations`.
3. `src/main.rs` asserted that the ranking is not empty.

## Missing piece

- "Can the generator reach it?" No: `arb_net_and_marking` in
  `crates/holon-engine/tests/pbt.rs` drew no constraints and only finite sums.
- "Would an invariant have gone red?" No: the ranking property skipped each
  `Err` and accepted NaN scores.
- The keystone cannot reach it: the task net of `holon-petri` has a fixed
  objective and no constraints, so only a YAML net has such formulas.

## Remedy

- `evaluate` refuses a non-finite value and a constraint that it cannot
  evaluate; `rank` names the transition when a simulated firing causes it;
  `step` returns an error.
- `pbt::rank_refuses_or_sorts_by_score` draws non-finite objectives and
  failing constraints, demands `Ok` or the named error for each case, and
  fails when a kind of case never occurs.
