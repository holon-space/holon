---
id: 2026-12-24-a-redo-of-typing-is-drawn-in-part-only
date: 2026-12-24
gap: ENVIRONMENT
secondary: COVERAGE
model: UNMODELLED
status: FIXED
summary: >-
  With the Loro store, a redo of a typed word shows only its first letter in
  the focused line; the next key then writes the short text over the store.
---

## Bug
A person types "one", presses undo and then redo. The store holds the whole word
again, the focused line shows only "o" and stays like that. The next key sent the
text of the line as the new text, so the letters "ne" were lost in the store too.
Found by a windowed trial of redo in the undo lane (#2366); the code before that
lane has the fault as well (2 of 3 runs).

## Root cause
A focused line does not follow the store. An undo or redo gives it a permission
to do so (`AuthorityReseedHandle`, `crates/holon-frontend/src/reactive.rs`). The
builder (`frontends/gpui/src/render/builders/editable_text.rs`) took the
permission back at the first redraw that changed the text. A typed word is
redone one key at a time, so its text arrives in several pieces, and only the
first piece was drawn.

## Missing piece
- Environment: "Does the failing code path run in the keystone's wiring?" No.
  The headless editor takes over each stored text; the permission and the
  redraw exist in the GPUI frontend only.
- Coverage: "Is there a sequence of steps that reaches this state?" Not in the
  windowed tests: they had an undo of typed keys and no redo of a word.

## Remedy
- The permission ends when the person changes the text (key, paste, cut, letters
  of an input method), not at a redraw.
- `redo_draws_in_the_focused_row` (`frontends/gpui/tests/`) draws the real line
  while the text comes back in pieces, with keys, paste, cut, compositions,
  changes of focus and another device's letters between them.
- `loro_typing_on_two_devices` holds the replay between two of its writes and
  types a key there: no letter goes.
- A spec does not pay off here: the permission has one owner and one end, and
  the component test draws the orders of the events directly.
