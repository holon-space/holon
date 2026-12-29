---
id: 2026-12-29-a-pause-in-a-title-puts-a-blank-into-the-file-name
date: 2026-12-29
gap: COVERAGE
secondary: ORACLE
model: UNMODELLED
status: FIXED
summary: >-
  With Loro on, a pause behind a blank in a page title gave the page file a name
  with a blank before the dot, and its folder too. The next letters moved both
  again.
---

## Bug
Found before the landing of the new file sync (#1987), by a comparison with the
old one outside the test suite. Type the title "My notes " and stop for a
moment, then type "of May".

- The page file was "My notes .org" and its folder "My notes /". Then both moved
  to "My notes of May".
- A blank typed behind a title that already had its file moved the file at the
  next start.
- The same with a tab, a no-break blank, and blanks in front. No text was lost.
- With Loro off, and with the old file sync, the names had no such blanks.

## Root cause
The store without Loro cuts blanks at the ends of a text, and the old file sync
made the names from there. Loro keeps the blanks. The new file sync reads Loro,
and `page_file` in `crates/holon-file-sync-ports/src/adapters/org.rs` used the
title as it is.

## Missing piece
COVERAGE: the property over file names drew titles, but none with a blank at an
end.
ORACLE: it asked that a path shows the name of its page. A name with a blank at
the end passes that.
Model: no spec speaks of the letters of a file name.

## Remedy
`page_file` makes the name from the title without blanks at its ends, and
`collision_key` compares names in the same way, so that a file or folder that a
person named with a blank keeps its name. A title of blanks only stays as it is.
`a_path_shows_the_name_of_its_page` draws blanks at both ends, and "My notes " is
a fixed case.
