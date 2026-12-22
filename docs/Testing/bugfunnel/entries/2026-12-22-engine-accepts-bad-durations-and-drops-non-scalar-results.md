---
id: 2026-12-22-engine-accepts-bad-durations-and-drops-non-scalar-results
date: 2026-12-22
gap: ORACLE
secondary: COVERAGE
model: none
status: FIXED
summary: >-
  `rank_tasks` reports a duration of 0 minutes for each delegation step, a stored history with a bad duration stops the
  `holon-engine` program with a panic, and an expression result that is no scalar becomes an empty value without an error.
---

## Bug
A code review of `holon-engine` found three faults (task #1344). No user reported them.
- `rank_tasks` reports `duration_minutes: 0` for the step "Delegate to <person>" of each delegated task.
- `History::replay` panics on a stored event whose clock step has no representable time. A duration of 0.5 replays as 0
  minutes, and a negative one moves the clock back.
- A postcondition such as `[1]` or `#{a: 1}` writes `null` into the token and the history.

## Root cause
- A duration was an `f64` without a check, in `YamlTransition`, in the history `Event` and in `TaskTransition` of
  `holon-petri`. `build_task_transitions` gave the delegation step the literal `0.0`. `Engine::rank` hid it with
  `max(0.001)`.
- `replay` had its own unchecked clock arithmetic beside the checked one of `Engine::fire`.
- The last arm of `Value::try_from_dynamic` returned `Ok(Value::Null)`.

The order of the ranking was not wrong: a delegation step moves no term of the objective, so its score is 0 with each
divisor.

## Missing piece
- ORACLE, the delegation step: `petri_e2e_pbt` draws delegated tasks, but its duration invariant read only the main
  transition of a task. No invariant would have gone red.
- COVERAGE, the other two: `crates/holon-engine/tests/pbt.rs` drew durations from 1 to 100 only, and only
  postconditions with a string or a number as result. No case reached the faults.
- The keystone cannot reach them: no product code loads a YAML net or replays a history.

## Remedy
- `DurationMinutes` (`crates/holon-engine/src/value.rs`) is the one type for a duration: whole minutes from 1 up to ten
  years. A net, a history or a prototype property with another value is refused at load.
  The error for a prototype property names the prototype block and the property.
- `advance_clock` is the one clock step of `fire` and `replay`. `replay` returns its error.
- `rank` divides without a clamp. A delegation step takes `delegate_duration_minutes` of the task prototype, default 5.
  A computed value (`=...`) there is refused.
- A result that is no token value is an error with its Rhai type name.
- Properties: `load_accepts_exactly_the_whole_minutes_in_range`, `replay_refuses_the_first_event_past_the_clock_range`,
  `fire_past_the_clock_range_is_refused_and_writes_nothing`, `fire_accepts_exactly_the_finite_scalar_results`
  (`crates/holon-engine/tests/pbt.rs`), `stored_durations_are_whole_minutes_in_range` and the delegation invariant of
  `petri_e2e_pbt` (`crates/holon/tests/petri_e2e_pbt.rs`).
