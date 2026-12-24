---
id: 2026-12-24-a-waiting-task-with-links-stops-the-task-ranking
date: 2026-12-24
gap: COVERAGE
secondary: ORACLE
model: none
status: FIXED
summary: >-
  The work of `rank_tasks` grows with a power of the number of pages when a task
  with an open requirement links to several pages, because the search tried all
  orders of the pages before it looked at the requirement.
---

## Bug

Read in the code during another repair (holon-work #2183), not found by a test
and not measured. With 50 linked pages in the vault, one waiting task with 5
links costs about 254 million tries.

## Root cause

`build_task_transitions` put the arcs for the links, which take any page, before
the arcs for the requirements. The search over the arcs goes back to each other
page when a later arc has no token.

## Missing piece

- "Is there a sequence that reaches this state?" No: the drawn vaults had few
  links, so the search ended fast.
- "Would an invariant have gone red?" No: no check counted the work of the
  search.

## Remedy

- The arcs with an exact condition come first, and the search finds their tokens
  by the value of the attribute.
- `a_task_that_waits_tries_no_token_for_its_links` counts the tried tokens for 0
  to 8 links and 10 to 1,000 pages.
