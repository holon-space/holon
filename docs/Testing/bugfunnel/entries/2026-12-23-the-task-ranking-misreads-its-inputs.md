---
id: 2026-12-23-the-task-ranking-misreads-its-inputs
date: 2026-12-23
gap: COVERAGE
secondary: ORACLE
model: none
status: FIXED
summary: >-
  Done tasks lower the score of an open task, a computed default duration
  counts as 60 minutes, a `NOW` task occupies no mental slot, and a formula
  reads a huge number of days where a task has no deadline.
---

## Bug

Found by a code review of `crates/holon-petri` (holon-work #1346), not by a
test. One class: the ranking replaces or misreads an input without a message.

1. With 1500 done tasks before the only open task, `rank_tasks` says that
   completing it is worth -0.499.
2. `default_duration_minutes: =30 * 3` gives 60 minutes.
3. A task in the state `NOW` is not counted in `mental_slots.occupied`.
4. `1 / days_to_deadline` succeeds for a task without a deadline.

## Root cause

1. `position` was the index in all blocks of the query, `max_position` the
   number of open tasks.
2. The default duration was read only when it was a literal, else 60.
3. The count compared the keyword with the text `DOING`.
4. A missing deadline was `f64::MAX` days away.

## Missing piece

- "Can the generator reach it?" In part: `petri_e2e_pbt` drew no computed
  duration, no `NOW` and few done tasks.
- "Would an invariant have gone red?" No: the test compared scores only with
  each other, its count of slots and its fallback of 60 minutes copied the
  product, and it demanded no value for `position`.
- The keystone does not call `rank_tasks`.

## Remedy

- `position` is the index among the open tasks of the parent, each duration is
  the value computed for the task, the slots use `TaskState::is_doing`, and
  `days_to_deadline` exists only beside a deadline (`has_deadline`).
- `petri_e2e_pbt` computes the worth and the minutes of each task in plain
  arithmetic and demands the same ranking behind any number of done tasks.
