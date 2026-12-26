---
id: 2026-12-26-a-fold-blocks-the-undo-of-the-work-before-it
date: 2026-12-26
gap: COVERAGE
secondary: ORACLE
model: none
status: FIXED
summary: >-
  A person folds a line and presses undo: the line stays folded, and in a Loro
  session no later press reaches the text that was typed before the fold.
---

## Bug
- With Loro: each press of undo ends with an error, the fold step stays on top of the list, and older work cannot be undone
- Without Loro: the first press leaves the line folded and drops the step

## Root cause
- With Loro: the undo of a first fold writes "not set", and the intent boundary refused that value for a typed field
- Without Loro: the check before the undo compared the written `true` with the stored `1` and took the difference for a change by another writer
- `undo` and `redo` returned an error for a step whose replay failed, and kept the step

## Missing piece
- Does the failing path run in the keystone: no. `ToggleCollapse` draws only rows that `ExpandToggle` opened before (`collapsible_target_ids`), never an ordinary line with children
- The reference held a fold as no undo step, so an undo after a fold expected the wrong state
- The shared undo property (`holon::testing::person_undo`) had no fold step

## Remedy
- The inverse of a fold holds the value that the store held before, "not set" included, and the check reads the typed fields from the store that accepted the write
- A step whose replay or check fails leaves its list with a notice that names the step, what was undone and what was not; the next press takes the next step
- `person_undo` draws a fold by the person and by an agent, in both stores
- `a_failing_step_leaves_its_list_and_the_next_press_takes_the_next_step` draws steps that fail at a drawn part, for undo and redo
- Keystone entry `undo-after-a-fold-opens-the-line-and-then-takes-the-typed-word-back`; the reference counts a fold as an undo step
- Window test `undo_after_a_fold_opens_the_row_and_then_takes_the_letter_back`, in both stores
- Open: the keystone generator still draws no fold of an ordinary line, because the reference has no model of the lines that a fold hides
