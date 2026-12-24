---
id: 2026-12-24-two-fast-toggles-of-the-task-state-count-as-one
date: 2026-12-24
gap: ENVIRONMENT
secondary: null
model: UNMODELLED
status: OPEN
summary: >-
  In a Loro session the second of two fast clicks on the state toggle can be
  lost: the task shows DOING where two clicks from TODO give DONE.
---

## Bug
- Two state toggles without a wait between them: in 23 of 200 tries on main, and 15 of 200 with the undo repair, the second one had no effect (unoptimized test build)
- Found by an agent with a probe

## Root cause
- From reading the code only: `read_task_keyword_prior_state` (`operation_engine.rs`) reads the present keyword from the `properties` column of the SQL row
- In a Loro session that row follows the document some milliseconds later, so the second click can compute the same next keyword as the first one

## Missing piece
- Does the failing path run in the keystone: yes, but a keystone step waits until the row has settled; `person_undo` waits for the row before each click

## Remedy
- Open. The keyword has to come from the store that accepted the write, and the wait before a click in `person_undo` goes away then
- A spec does not pay off: one reader moves to the store that accepted the write
