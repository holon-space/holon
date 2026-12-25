---
id: 2026-12-24-a-typed-key-takes-the-other-devices-letters-away
date: 2026-12-24
gap: COVERAGE
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  A key typed in a block takes away what another device wrote there since the
  editor last showed the stored text: letters, marks and the task state.
---

## Bug
Two devices type in one block. After a sync the editor of the first device still
shows its own text. The next key there removes the letters of the second device
from the store, with no notice. The same key sets a task that the second device
finished back to `TODO`, and removes the marks that the second device set. Found
by reading the write path of a typed key, then reproduced by a test. Card: #2231.

Undo has the same fault from the other side: after a sync the undo of a key was
dropped as stale, or it wrote the whole old text and marks.

## Root cause
A key was written as the whole text of the editor (`set_field` of `source_text`
for a task, of `content` for a normal and a source block). The store compared
that text with its present text, so letters that the editor had not seen yet
looked like letters that the person deleted. For a task the keyword of the line
was written with each key in the same way.

Red before the fix: `loro_suite::loro_typing_on_two_devices`, the cases of a
task and of a normal block whose editor keeps its own text (2, 5 and 10 rounds),
and the scenes for state and marks.

## Missing piece
- Litmus COVERAGE: no test let two devices type in the same block with an editor
  that had not taken over the sync. Not generatable, so the primary gap.
- Litmus ORACLE: once the case is drawn, "each typed letter is stored one time"
  goes red.
- Model: `Keystroke.tla` describes the store without Loro. There the loss is
  known: `ExternalWriteKept` is violated with `Write = "whole"` and holds with
  `Write = "delta"` (KeystrokeReport.md, finding 1). No `Models:` line names the
  Loro write of a typed text.

## Remedy
- The editor sends the text from before the key. The store writes only the
  difference, moved to its place in the present text
  (`crates/holon-loro/src/typed_splice.rs`). Marks and the task state are written
  only where the person changed them, and undo runs through the same path.
- `loro_typing_on_two_devices` draws keys, marks, states, syncs, undo and redo of
  two devices.
- Open: the store without Loro still takes the whole text (finding 1 above).
- Open: with equal letters or words, an undo followed by a key can take away a
  letter that the person did not type, and a redo does not bring it back. The
  known-red row `undo-leaves-equal-letters-of-two-writers` holds the cases.
- Spec candidate: the module for text deltas through the CRDT that
  KeystrokeReport.md lists as open; its write action is `splice_block_text`.
