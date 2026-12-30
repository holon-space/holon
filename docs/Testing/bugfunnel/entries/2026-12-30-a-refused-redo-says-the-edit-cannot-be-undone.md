---
id: 2026-12-30-a-refused-redo-says-the-edit-cannot-be-undone
date: 2026-12-30
gap: ORACLE
secondary: null
model: none
status: FIXED
summary: >-
  When a redo is refused, the notice says that the edit can no longer be
  undone. The undo worked; it is the redo that is gone.
---

## Bug
- Without Loro, a line whose text ends in a blank from a file: Backspace joins the line below into it, undo, redo
- The redo is refused and writes nothing. The notice reads "can no longer be undone", in its headline and in its text
- Found by reading the code while the refused redo was judged

## Root cause
- `undo_step_dropped_detail` (`crates/holon-api/src/operation_engine.rs`) and the headline of `LocalToastKind::UndoStepDropped` (`frontends/gpui/src/share_ui.rs`) had one fixed text for both keys

## Missing piece
- Could a test generate it: yes, `person_undo_page` draws refused redos
- Would an oracle go red: no, the tests of a refused redo read the outcome, not the words of the notice

## Remedy
- The text names what is gone, `undone` or `redone`; the headline says only that a step was dropped
- `a_refused_redo_tells_the_person_that_the_line_is_not_joined_again` presses the redo key in a window and reads the notice
