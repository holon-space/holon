---
id: 2026-12-26-a-row-the-editor-did-not-show-moved-the-place-of-the-caret
date: 2026-12-26
gap: COVERAGE
secondary: ORACLE
model: UNMODELLED
status: FIXED
summary: >-
  When another device changed the task keyword of an open line, the editor kept its old text but counted the caret on the new row, so Enter cut the line at a wrong letter; a letter composed at that moment was written with the old keyword.
---

## Bug
Found by the review of the first fix for holon-space/holon-work#2503, before it
landed.

- With Loro: you typed in a line, another device sets TODO, you press Enter
  behind `alpha be`. The line was cut behind `alp`.
- You compose a letter (a dead key, an input method), another device sets TODO,
  the letter is finished. The editor sent the text with the old keyword to the
  channel that reads the keyword.
- With Loro: you type a keyword in front of a line, press Enter at once and
  click the first line again. The editor showed the text from before the Enter,
  and a caret that Enter or a join had set was counted on that text. The window
  test for the first two faults found this one.
- Without Loro: the menu of pages is open, another device changes the keyword of
  the line, you press Enter on an entry. When a keyword came, letters of your
  text went with the command. When it went, the program ended with a panic.
  Main does not show the change while the line is open, so it does not have this
  fault. A list of all places that read a caret place found it.
- You type `ü [[` and take an entry of the menu of pages: one bracket stayed in
  the line. Main has this fault. The same list found it.
- In the window on main neither of the first two shows: the kept editor still read the
  keyword of its first row
  (`2026-12-26-a-kept-editor-joins-new-text-with-old-marks-and-keyword`). The
  headless editor of the keystone reads the present row and has the first fault
  on main too: content byte 3 instead of 8.

## Root cause
- `EditorViewModel::project_authority`
  (`crates/holon-frontend/src/editor_view_model.rs`) turned a row into the text
  to show, and stored at once what that text means and how long its keyword is.
- The echo rule ran after it. When it refused the row, or when the row waited
  for the end of a composition, the text on screen stayed, but its meaning and
  its keyword length were those of the other row.
- Each step that counts a place from the start of the content used the wrong
  length.
- The editor takes the present row when a paint sees the focus arrive. After
  Enter the first line was not painted without the focus, so the editor still
  remembered itself as focused, and no paint saw the focus arrive. The caret
  place was set before that paint, on the old text.
- An open menu kept the place at which its command started when it opened, and a
  change of the text gave it only the new search word.
- The start of the line was the caret in bytes less its column in letters.

## Missing piece
- COVERAGE: no test changed the keyword from outside in a line in which the
  person typed before, and then pressed Enter. The one keystone step that aims
  at the edited row (`external_write_same_block_focused`) is off by default
  (`HOLON_PBT_EXTERNAL_RACES=1`) and writes the content, not the keyword. The
  general step picks any row and seldom hits the edited one.
- ORACLE: the property on the kept editor compared the text on screen and the
  letter that was typed, not the place that a later Enter uses.

## Litmus answers
- Is there a transition sequence in the catalog that reaches this state? Not
  in practice: it needs a keyword from outside in the edited row, after a letter
  and before Enter.
- If a case had hit this state, would an invariant have gone red? In the
  keystone yes, the cut line differs from the reference. In the window property
  no.

## Model
UNMODELLED: no `Models:` line names `project_authority`, and `Keystroke.tla` has
no keyword in the text of an editor. A spec does not pay off here: one lock
holds the text, its meaning and its keyword length, and the property
`a_place_in_the_shown_text_is_counted_on_the_shown_version` draws the orders on
the real view model.

## Remedy
- Text, meaning and keyword length are one value (`SurfaceSeed`). Making it
  changes nothing in the editor; the editor takes the whole value or none of it.
- The keyword length of a typed text is read from that text, with the keywords
  of the document.
- A row that waited for the end of a composition comes in below the finished
  letter, before the letter is written (`EditorView::replay_pending_directive`).
- When the focus comes back to an editor, the focus binding clears the focus
  that the editor remembers. The next paint takes the present row, and only then
  sets the caret place (`EditorView::seed_caret`).
- The editor reads the start of the command again at each change of the text
  (`EditorViewModel::on_text_changed`).
- Tests:
  - `a_place_in_the_shown_text_is_counted_on_the_shown_version` draws rows from
    outside, letters, keywords, echoes, compositions and undo on the view model
    that the keystone's headless editor uses too.
  - `a_step_acts_at_the_letter_the_caret_stands_at_with_loro` and
    `_without_loro` do the same steps in the window: Enter, delete, paste,
    typing over a selection, a composition, undo, redo, a join, an entry of an
    open menu.
  - `an_editor_follows_each_version_of_its_row` draws a version that comes, or
    comes and goes, while a letter is composed.
