---
id: 2026-12-27-a-page-opens-without-its-empty-line-or-shows-it-in-the-middle
date: 2026-12-27
gap: ENVIRONMENT
secondary: ORACLE
model: UNMODELLED
status: FIXED
summary: >-
  A page sometimes opens without its empty line, so nobody can write on an
  empty page, and on some pages the empty line stands below a line in the
  middle, so new text lands there.
---

## Bug
Found by a window test of a landing gate that was red now and then, and by a
probe that opened pages with drawn ids.

- A page without lines opens with no empty line. There is nothing to tap on. A
  second click on the same page does not help.
- On a page whose first block by id is a line with lines below it, the empty
  line stands below that line instead of at the end of the page. A new line
  lands there too.

## Root cause
`virtual_child_slot_from_arg`
(`crates/holon-frontend/src/shadow_builders/prelude.rs`) took the page from the
first row that the view knew.

- A page gets its structure and its rows in two steps. A view that is built
  between them knows no row, so it had no page and left the empty line out.
  Rows alone do not build a view again, so the line never came. Measured: 9 of
  320 and 3 of 248 openings under load; 96 of 96 with the rows 20 ms late.
- Rows arrive in the order of their ids. When the first one is a line with
  lines below it, that line was taken for the page.

## Missing piece
- Litmus COVERAGE: the interaction can be generated; each opened page does it.
- Litmus ENVIRONMENT: the tests of the empty line gave the view its rows before
  they built it, and always the row of the page first. The app does neither.
- Litmus ORACLE: the window tests looked for the line only on pages where it was
  painted (`phone_width_outline_windowed` said that it "comes and goes"), and
  no test asked where it stands in the live view.
- Model: no spec anchors the view of a block. A spec does not pay off: with the
  repair the view asks no row, so the order of the two steps has no effect.

## Remedy
- The empty line belongs to the block that the view renders. The rows say if it
  shows: with the row of the page, and for a query where its top blocks allow
  it. A query over an entity type without an empty line shows none.
- `reactive_view::tests::creation_slot_place` draws pages and query results with
  shuffled ids, rows that come after the view, and the row of the page as the
  last one. It checks the place and the level of the line after each step.
- `empty_line_ends_the_page_windowed` opens drawn pages and zoomed lines in a
  phone and a desktop window, writes into the empty line and checks where the
  text lands.
- `phone_width_outline_windowed` asks for the line at every width.
