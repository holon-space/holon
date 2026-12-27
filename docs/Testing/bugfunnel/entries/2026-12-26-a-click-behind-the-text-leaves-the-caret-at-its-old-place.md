---
id: 2026-12-26-a-click-behind-the-text-leaves-the-caret-at-its-old-place
date: 2026-12-26
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  A click behind the text of a line that was open before left the caret where it stood when you left the line, so the next letters went into the middle of the text.
---

## Bug
You open the line `alpha beta`, put the caret at its start and click into
another line. Then you click behind the text of the first line and type. The
letters stand at the start, not behind `beta`. An agent found it with a trial of
clicks in the window for holon-space/holon-work#2503.

## Root cause
`plain_caret_click` and `styled_run_render` in
`frontends/gpui/src/render/builders/rendered_text.rs` gave the editor a caret
place only for a click on a letter. For a click behind the letters they set the
focus alone and trusted the default of a new editor, the end of the text. An
editor that was open before is kept with its old caret, and the default does not
apply to it.

## Missing piece
The window property clicked only on the first letter of a line. Its steps then
moved the caret with keys, so a wrong place after the click stayed unseen.

## Litmus answers
- Is there a transition sequence in the catalog that reaches this state? No: no
  step clicks behind the text of a line that was open before.
- If a case had hit this state, would an invariant have gone red? Yes: the
  stored text differs from the reference.

## Remedy
- Each click on a line names a caret place: `nearest_offset` gives the letter
  nearest to the click, behind a line its end, also in the space above or below
  the letters.
- Open, holon-space/holon-work#2581: after a first click behind a line that ends
  in a link or a bold word, the next letter goes inside the link or the bold word.
- The property draws a click behind the last letter as well, and the steps at
  the end of the text then use the caret as the click left it
  (`caret_after_click` in
  `frontends/gpui/tests/editor_present_row_windowed.rs`).
