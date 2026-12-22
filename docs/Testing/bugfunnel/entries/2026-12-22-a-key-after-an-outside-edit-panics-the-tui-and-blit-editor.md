---
id: 2026-12-22-a-key-after-an-outside-edit-panics-the-tui-and-blit-editor
date: 2026-12-22
gap: ENVIRONMENT
secondary: COVERAGE
model: UNMODELLED
status: FIXED
summary: >-
  When a peer or a file edit changes the text of the block that the user edits in the terminal app or in the blit app,
  the next key press can panic and end the app.
---

## Bug
Found by a code audit of the terminal app. Card #1189. The blit app has the same fault.

Two shapes, both with an open editor:
- The text gets shorter: text "abc", cursor 3, outside edit to "", key "x".
- A wide character covers the cursor: text "ab", cursor 1, outside edit to "é", key Backspace.

## Root cause
The cursor is a byte offset into the text at the time of the last key. Both `frontends/tui/src/app_main.rs` and
`frontends/blit/src/app_main.rs` corrected it only in the background task that reads the remote deltas:
- The key handler read the new text and used the old cursor. A key that came before the task sliced past the end of the
  text, also for plain ASCII.
- The task corrected the cursor to the length of the text, not to a character boundary. A key after the task could still
  slice inside a character.

## Missing piece
- Does the failing code run in the wiring of the keystone? No. The keystone edits through `HeadlessEditorMirror`, which
  corrects its own cursor. The key handlers of the two apps are not in it.
- Is there a transition sequence that reaches the state? No. The window tests of the two apps draw no outside edit while
  an editor is open.

## Remedy
- `EditState::synced_text` in each app returns the text and moves the cursor to the character boundary at or before it.
  The key handler, the background task and the frame all start there.
- `pbt_edit_keys` in holon-frontend, which both apps run, replaces the text under an open editor, with and without the
  task, and compares each key and each drawn frame with a model over characters. It is red on both shapes before the
  fix.
- No spec candidate: the correction at each use makes the order of the key and the task irrelevant.
