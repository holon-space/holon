---
id: 2026-12-24-two-fast-toggles-of-the-task-state-count-as-one
date: 2026-12-24
gap: ENVIRONMENT
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  In a Loro session the second of two fast clicks on the state toggle can be
  lost: the task shows DOING where two clicks from TODO give DONE.
---

## Bug
- Two state toggles without a wait between them: in 23 of 200 tries on main, and 15 of 200 with the undo repair, the second one had no effect (unoptimized test build)
- Found by an agent with a probe

## Root cause
- `read_task_keyword_prior_state` (`operation_engine.rs`) read the present keyword from the `properties` column of the SQL row
- In a Loro session that row follows the document some milliseconds later, so the second click could compute the same next keyword as the first one

## Missing piece
- Does the failing path run in the keystone: yes, but a keystone step waits until the row has settled

## Remedy
- The keyword comes from the store that accepted the write (#2366): the probe loses 0 of 200
- `person_undo` clicks without a wait before each click
- A spec does not pay off: one reader moved to the store that accepted the write
