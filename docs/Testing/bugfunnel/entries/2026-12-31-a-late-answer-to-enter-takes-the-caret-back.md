---
id: 2026-12-31-a-late-answer-to-enter-takes-the-caret-back
date: 2026-12-31
gap: COVERAGE
secondary: null
model: SPEC-COVERAGE
spec: docs/Testing/ModelChecking/CaretAnswer.tla
status: FIXED
summary: >-
  When the answer to Enter comes after the person has clicked another line, the
  caret jumps back to the new line and the next letters go there.
---

## Bug
A person presses Enter and clicks another line before the answer arrives. The
answer moves the caret to the new line, and the next word is typed into it.
Found by a window test that was red now and then because an editor stayed open.
Card: #2772.

## Root cause
- `apply_structural_focus` in `crates/holon-frontend/src/reactive.rs` moved the
  caret with each answer to a split or a join. It did not ask whether the person
  had moved since the send.
- All ways to send an operation go through it, so each of them had the fault.

## Missing piece
- Litmus COVERAGE: no test had a move by the person between the commit of an
  operation and its answer. Not generatable, so the primary gap.
- Model: SPEC-COVERAGE. `Keystroke.tla` names `apply_structural_focus`, but it
  has no move by the person, so it could not reach the state. `CaretAnswer.tla`
  has the move, answers in any order, and lines that go away.

## Remedy
- An answer moves the caret only if the person has not moved since the send and
  no operation sent later was answered before it. If the line of the caret is
  gone from the store, the answer applies all the same.
- `crates/holon-integration-tests/src/pbt/frontend_slice/late_answer.rs` draws
  moves, deletes and late answers, and types into the line with the caret.
- `a_late_answer_to_enter_leaves_the_caret_where_the_person_went` in
  `frontends/gpui/tests/window_joins_session_windowed_pbt.rs` does it in a
  window.
- The spec finds it: `NoJump` holds in `CaretAnswer_repair.cfg` and is violated
  in `CaretAnswer_always.cfg`, the design before the fix.
- Not modelled: navigations and an empty row that is no stored line. The drawn
  test has both.
