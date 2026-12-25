---
id: 2026-12-24-a-task-that-can-never-start-says-nothing
date: 2026-12-24
gap: ORACLE
secondary: null
model: none
status: FIXED
summary: >-
  A task whose `:REQUIRES:` target does not exist, is not a task, or leads back
  to the task itself is never offered, and nothing on the screen says why.
---

## Bug

Found by reading real pages, not by a test. A task waits for a target that
nobody can finish. It is missing from the list of next tasks, and its row looks
like the row of each other open task.

## Root cause

- The requirement edge without a target is kept in the store, but no code
  raised a condition for it.
- A condition had no place on the row of its block.

## Missing piece

- "Is there a sequence that reaches this state?" Yes: missing targets, targets
  without a state and circles are drawn by the tests of the ranking.
- "Would an invariant have gone red?" No. They demand that such a task is not
  offered. None demands that the user is told.

## Remedy

- `waiting_notices` raises one condition for each of the three reasons and
  takes it back when the reason ends.
- The widget for the notice on a row, in the block profile, shows the words of
  the condition under the text of the row.
- `the_notices_follow_the_org_text` (holon-app) compares the conditions with
  each commit of the store, `each_row_has_the_words_of_the_bus`
  (holon-frontend) the words of each row with the conditions, and
  `a_notice_comes_and_goes_on_an_open_page` (holon-gpui) the painted window.
