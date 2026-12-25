---
id: 2026-12-25-a-blank-at-the-end-of-a-line-keeps-the-next-outside-save-out
date: 2026-12-25
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  When a program saves a page whose text line ends with a blank, Holon takes
  the next save in only in part: the title and the text stay old, and each save
  makes a conflict copy, although nobody edited the page in Holon.
---

## Bug
Seen in the running app. Card: #2450.

A program writes one page file again and again. It cuts a text after a number of
characters, so a line can end with a blank. From the next save on, the title and
the text in Holon stay old. The drawer goes in, and a conflict copy appears for
each save.

## Root cause
- With Loro the live text keeps the blank. The row in the store and the file
  that Holon writes back do not have it.
- The common text of the three-way comparison comes from the row. So the live
  text differed from it, and Holon took the blank for an edit by a person.
- The next save changed the same text, so both sides had an edit: a conflict.
- Without Loro the same happened when a save came during Holon's own write.

## Missing piece
- Litmus COVERAGE: no test saved a file with a blank at the end of a text.
- Model: none. The order of the events is right; the values were compared in two
  forms.

## Remedy
FIXED for a text, not for a code block. `compared_text` makes the form in which
the store reads a text back. Each comparison of the file, the common text, the
row and the live text of one block uses this form. It is a rule for comparing
only. When the live text differs from the common text only by such a blank, the
merger puts the blank into the file's text, because a person can have typed it.
The file's text goes in whole when the merger cannot, because the save changed
the same word. In a text with marks the file's text goes in too, and the blanks
that the person typed at its end are put behind it again.

Tests:
- `org_suite::a_series_of_outside_saves_arrives`: fixed and drawn series of saves
  with and without Loro.
- `org_suite::a_typed_blank_stays_under_an_outside_save`: the live text and the
  caret of a block that a person types in.
- `org_suite::a_typed_blank_stays_when_its_block_is_saved`: the save changes the
  text in which a person types.
- `org_suite::a_code_block_takes_each_outside_save`: a code block. Its case with
  Loro is ignored, see the known limits.
- `a_blank_at_a_texts_end_is_no_change` in holon-orgmode: a stop during the
  write-back, a deleted line, a line without an ID, a mark that org cannot write.

## Known limits
- Two real edits of one block (the title in Holon, the last word outside) beside
  a blank go to the merger with their raw texts and can still be a conflict.
- A stop after the store took a save and before Holon noted that it came from the
  file: the next different save is a conflict. It needs no blank.
- With Loro, a code block whose first line ends with a blank still takes in only
  the first save: the store cuts it as a text. Red in 10 of 12 cases on `main`
  and in 8 of 12 here. Card: #2368.
- A blank that a person typed can go when the save changes the word before it.
  No copy is made then.
- In a text with marks, a blank typed at the end of the first line or in the
  middle still makes a conflict copy that holds the save, as before.
- After a save whose last text line ends with a blank, Holon can write the file
  once more only to drop that blank, with no other change. Card: #2493.
- A save at the moment in which Holon writes the typed word makes a copy, or
  doubles the word inside a line. Card: #2492.
