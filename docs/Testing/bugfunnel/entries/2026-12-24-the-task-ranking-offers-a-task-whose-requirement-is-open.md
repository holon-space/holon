---
id: 2026-12-24-the-task-ranking-offers-a-task-whose-requirement-is-open
date: 2026-12-24
gap: ENVIRONMENT
secondary: COVERAGE
model: none
status: FIXED
summary: >-
  `rank_tasks` offers a task whose `:REQUIRES:` target is still open, because
  the ranking read its dependencies from a property that no production code
  writes.
---

## Bug

Found by a code review of `crates/holon-petri` (holon-work #1322), not by a
test. A user writes `:REQUIRES: aaa` on a task while `aaa` is open, and
`rank_tasks` offers both tasks. ADR 0017 promises that a blocked task is not
rankable at all.

## Root cause

- `TaskInfo::from_block` read the property `depends_on`. The org parser writes
  the drawer into `Block.requires`, and nothing writes `depends_on`.
- The delegation step of a delegated task had no dependency arc, so such a task
  was offered while its previous `>` sibling was open.

## Missing piece

- "Is there a sequence that reaches this state?" No: `petri_e2e_pbt` wrote the
  property `depends_on` by hand, a state that production never has, and it drew
  no missing target and no target that is not a task.
- "Would an invariant have gone red?" For the main step yes, it demanded that a
  task with an open dependency is not ranked. For the delegation step no: the
  test demanded that each delegated task is ranked.
- The keystone does not call `rank_tasks`.

## Remedy

- The dependencies come from `Block.requires`, each different target once, and
  both steps of a delegated task get the same arcs. A target that is missing or
  is no task blocks, as in the now-query.
- `petri_e2e_pbt` writes the edges as org drawers and reads them with the
  parser. It draws open, done, missing, non-task and self targets, doubles, and
  both keys `:REQUIRES:` and `:BLOCKED-BY:`. It makes two tasks require each
  other, and it turns a target done and open again.
- `a_requirement_in_an_org_file_blocks_its_task_through_the_store` shows the
  edge from org text through the store to `HolonService::rank_tasks`.
