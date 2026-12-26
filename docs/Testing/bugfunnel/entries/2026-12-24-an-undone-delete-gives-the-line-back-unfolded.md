---
id: 2026-12-24-an-undone-delete-gives-the-line-back-unfolded
date: 2026-12-24
gap: COVERAGE
secondary: ORACLE
model: none
status: FIXED
summary: >-
  With the Loro store, the undo of a delete brings a folded line back unfolded,
  and a line of a special type back as a plain line, without a message.
---

## Bug
- A folded line is deleted and the delete is undone: the line is unfolded
- The type of the line, its "widget only" mark and its time of creation are lost too
- The store without Loro is not affected, because it copies the whole row
- Found by reading the code of the delete

## Root cause
- `delete_inverse_create_params` (`crates/holon-loro/src/loro_block_operations.rs`) named the fields to keep by hand
- `collapsed`, `widget_only` and `block_type` are taken out of the properties when a line is read, so the list of properties did not carry them

## Missing piece
- Could the keystone generate it: the fold yes, but it is rare. `ToggleCollapse` has weight 1 and folds only a line that an `ExpandToggle` unfolded before, and a delete (one part of six of the drawn edits) must hit that same line, with an undo directly after it. No step sets the type of a line or its "widget only" mark
- Would an oracle go red: for these three fields yes, `block_compare` compares them. For the time of creation no, the comparison sets it to 0

## Remedy
- The delete takes the whole line from the function that names every field of `Block`
- `holon::testing::person_undo_page` draws folded and typed lines, deletes them and compares every field, over both stores
