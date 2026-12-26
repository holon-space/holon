---
id: 2026-12-24-an-undone-backspace-gives-the-line-back-without-its-fields
date: 2026-12-24
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  Backspace joins a task with the line above. The undo brings the line back as
  plain text: task state, tags, dates, properties and links are gone, without a
  message.
---

## Bug
- Backspace at the start of a task, then undo: the line is there again, with its text only
- The line above loses the links and the formatting that it had before the join
- Found by reading the code of the join

## Root cause
- The inverse of `join_block` (`crates/holon-core/src/traits.rs`) held the id, the text, the parent and the place of the removed line, and `restore_split` made a new line from these
- It wrote the text of the line above without its marks

## Missing piece
- Could the keystone generate it: in principle yes, but it is rare. `JoinBlock` joins the focused line only. A new line has no fields (`CreateBlockUnderFocus` draws one to eight letters), and a field comes from `ToggleState` (weight 1), `SetEdgeField` (weight 4, any line) or typing, which must hit the line that is joined next
- The undo itself is not the rare part: `UndoLastMutation` has weight 100 directly after a step that has an undo
- Would an oracle go red: yes, the reference puts its whole block state back, and `inv-blocks-match-ref` compares properties, tags and marks
- No example test of the join had a line with fields

## Remedy
- The inverse holds the whole line, taken apart in one function that names every field of `Block`, so a new field does not compile until it is handled
- `holon::testing::person_undo_page` draws lines with fields, takes each step back and compares every field, over the SQL store and over the Loro store
- Fixed keystone case: `undo-of-a-join-gives-the-task-its-state-link-and-property-back`
