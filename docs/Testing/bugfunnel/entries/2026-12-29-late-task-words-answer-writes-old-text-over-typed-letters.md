---
id: 2026-12-29-late-task-words-answer-writes-old-text-over-typed-letters
date: 2026-12-29
gap: ENVIRONMENT
secondary: null
model: SPEC-COVERAGE
spec: docs/Testing/ModelChecking/Keystroke.tla
status: FIXED
summary: >-
  Letters typed right after a line opens are replaced by the old text of the
  line, or come out in a wrong order, when the answer about the page's task
  words arrives after them.
---

## Bug
- Reported by the user from ordinary typing: Enter, then typing on without a pause, gave mixed-up text in the new line.
- The next letters go into the old text, so their order is wrong.

## Root cause
- A new editor asks for the task words of its page. The answer arrives some time later.
- The vocabulary task in `EditorView::new` (`frontends/gpui/src/views/editor_view.rs`) then wrote the row's text into the editor with `converge_to`, without a look at the row's write number.
- At that moment the row can still hold the text before the typed letters.
- The row subscription in `EditorView::bind_row` had the right rule already: a row older than the typed letters changes nothing.

## Missing piece
- Environment: is the interaction generatable? Yes, Enter and letters are in the tests. Does the failing timing exist there? No.
- The editor registers the check "task vocabulary of <row>" with the UI watermark, and each settle of a test waits for it. So in the tests the answer always came before the first key.
- Model: `Keystroke.tla` anchors `EditorView`, but had no step for this answer, so it could not reach the state.

## Remedy
- `EditorView::follow_row` holds the one rule. The row subscription and the vocabulary task both call it.
- `hold_vocabulary_answers` (`frontends/gpui/src/bridge_hold.rs`) lets a test hold the answer.
- `typed_letters_stay_when_the_answer_about_the_task_words_comes_late` (`frontends/gpui/tests/editor_task_keyword_promotion.rs`): keys, a composed letter, the stored row and the answer in a drawn order. Red before the repair.
- `frontends/gpui/tests/editor_present_row_windowed_late_answer.rs`: Enter or a click, then keys, with the answer between them, with and without Loro, also after the next start.
- `Keystroke.tla` has the step `AnswerWords`: `Keystroke_answer` holds, `Keystroke_r_answer` is the design before the repair.
- Open: a key pressed before the new editor has the focus.
- Open: a task line typed into before the answer shows its keyword only when the row with the typed letters arrives.
