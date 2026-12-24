---
id: 2026-12-24-the-task-ranking-fails-with-about-60-open-tasks
date: 2026-12-24
gap: COVERAGE
model: none
status: FIXED
summary: >-
  `rank_tasks` gives an error and no list in a vault with about 60 or more
  open tasks, because the objective was one Rhai formula with a summand for
  each open task and the Rhai engine limits the depth of a formula.
---

## Bug

Seen with 100 open tasks (holon-work #2258), not found by a test. The error is "Expression exceeds maximum complexity".

## Root cause

- The ranking joined one summand for each open task into one formula text. The
  bounded engine takes formulas up to a fixed depth, so the number of open tasks
  was limited too.
- `Engine::rank` evaluated this whole formula before and after each step, so the
  work grew with the square of the number of tasks.
- One task whose weight formula failed took the ranking from all tasks.

## Missing piece

- "Is there a sequence that reaches this state?" No: `petri_e2e_pbt` did not
  draw a vault with that many open tasks.
- "Would an invariant have gone red?" Yes, each check calls `rank_tasks` and
  expects a list.

## Remedy

- The objective is a list of terms, one for each open task, and each names the
  token that it reads. The gain of a step is the sum of the terms whose tokens
  the step changes.
- A task whose formula fails is in `RankResult::refused`, with the error.
- `petri_e2e_pbt` ranks vaults with up to 10,000 open tasks, checks the order
  against a direct calculation and counts the terms that a step calculates.
