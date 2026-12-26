---
id: 2026-12-26-a-kept-editor-joins-new-text-with-old-marks-and-keyword
date: 2026-12-26
gap: ENVIRONMENT
secondary: COVERAGE
model: CONFORMANCE
spec: docs/Testing/ModelChecking/Keystroke.tla
status: PARTIAL
summary: >-
  An editor that was opened once shows, at the next click, the new text of a row with the marks and the task keyword of the row it was made with, and the next key can store a link that nobody made.
---

## Bug
Found by a trace of the editor for holon-space/holon-work#2503: at a later
click a kept editor showed the new text with the marks of its first row, and a
key inside such a false link stored a link to a page that nobody made.

- The task keyword had the same cause, measured by the window property: an old
  TODO showed where another device had set DONE.
- While the editor was open, a change from outside did not show until the
  person left the row; without Loro the next key wrote over it.

## Root cause
- The editor is made once and kept per row
  (`frontends/gpui/src/render/builders/editable_text.rs`, `get_or_create`). It
  subscribed to the row cell of the node it was made with.
- A block in the outline is drawn through a tree and `live_block`, which give
  each node a copy of the row that nobody writes again. After each change of
  the row a new node with a new copy is painted; the kept editor still read the
  first copy.
- At each paint the builder handed the text of the new node to
  `converge_input`, which projected it with the marks and the keyword of the
  old copy (`project_authority` in `frontends/gpui/src/views/editor_view.rs`).
- Evidence: `frontends/gpui/tests/editor_present_row_windowed.rs`, red on the
  base in both modes, with an old mark, an old keyword or a missing text from
  outside.

## Missing piece
- ENVIRONMENT: the keystone's headless editor (`HeadlessEditorMirror`) seeds a
  new editor from the present row at each focus. The kept GPUI editor and the
  frozen node copies do not exist in its wiring.
- COVERAGE: no window test changed the marks or the keyword from outside
  while an editor for the row was kept.

## Litmus answers
- Does the failing code path even run in the keystone's wiring? No: the
  keystone has no kept `EditorView` and no frozen node copy.
- Is there a transition sequence in the window tests that reaches this state?
  No: none changed marks or keyword from outside after a first open.

## Model
CONFORMANCE: `Keystroke.tla` gives the focused editor every change of its row
(`EditorEcho = "delivered"`, action `DeliverEcho`). The code did not: an editor
that was opened before listened to a row copy that nobody writes again. The
design without that delivery is already a red replay of the spec
(`Keystroke_r_noecho.cfg` breaks `ExternalWriteKept`), written for
`2026-07-21-editor-stale-buffer-clobber-new-manifestation`.

- Does the spec allow the step that the code made? No.
- Why the conformance PBT did not see it: `keystroke_conformance.rs` drives the
  view model and hands it each row change itself. Which row the GPUI editor
  listens to is outside of it.
- What is red on the code before the fix instead: the window property, in the
  cases with a change while the editor is open.

## Remedy
- The editor follows the row cell of the node painted now (`bind_row`, one
  subscription), and takes text, marks, keyword and write number from one
  value of it (`surface_of`).
- The window property `editor_present_row_windowed` draws the marks, the
  keyword and the text from outside, before a click, while the editor is open
  and between two keys, in both modes.
- The property `an_editor_follows_each_version_of_its_row` drives the editor
  alone, through its row cell: in the window each repaint binds the row again
  and hides an editor that sleeps through a change of the marks.
- Without Loro this also ends the lost text of
  `2026-07-21-editor-stale-buffer-clobber-new-manifestation` for a change that
  comes while the editor is open and at rest. A change between a key and its
  write can still be lost (holon-space/holon-work#2121).
- OPEN, holon-space/holon-work#2385: with Loro, a line in which you typed shows
  a change from another device only after you leave it. Each row that reaches the
  editor carries write number 0, so the echo rule takes it for older than the
  typed letter. If you change the keyword of such a line, or
  type at or in a mark, the old formatting can come back, and a link that the
  other device added can be lost. Main did the same before this change; the
  property counts these cases.
- OPEN, holon-space/holon-work#2512: in such a line the store looks for the
  place of a typed or deleted letter by single letters. When the other device
  wrote words before the line, mostly together with words behind it, the letter
  can land in a wrong word, and a deletion can take a letter of the other
  device. Not changed here; the property writes text only behind the line.
- The first form of the fix moved the caret to a wrong letter when a mark or a
  keyword came in before it. The caret now follows its letter
  (`caret_after_converge`).
