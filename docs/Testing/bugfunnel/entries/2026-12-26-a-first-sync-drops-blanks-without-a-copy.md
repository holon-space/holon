---
id: 2026-12-26-a-first-sync-drops-blanks-without-a-copy
date: 2026-12-26
gap: ORACLE
secondary: COVERAGE
model: none
status: FIXED
summary: >-
  When Holon has no record of the last sync of a page and the file lacks blanks that the page has, the file wins and the blanks go without a copy and without a notice.
---

## Bug

Found by an agent that looked at what the version before leaves in a vault,
before the new file sync landed.

1. A source block in Holon has indented lines. Its file lost the indent.
2. Holon has no record of the last sync of this page.
3. Holon starts.

The page then has the text of the file, without the indent. No copy holds the
earlier text. With a record of the last sync the page keeps its blanks.

Rules of the new file sync that it broke (holon-work #1987): R3 (without a last sync no side wins in silence) and R10 (the side that loses is in a named copy).

## Root cause

Without a last sync a copy is kept only when the file lacks a word of the page
(`loses_a_word` in `crates/holon-file-sync/src/lines.rs`). The comparison splits both texts at
blanks, so lost blanks are no loss for it.

## Missing piece

- Could a test generate it? Yes. A start without a record was drawn.
- Would an invariant have flagged it? No. The judge of the tests compares words too, so it does not see lost blanks.

## Model

Not a bug of the order of events: one start is enough.

## Remedy

- Done: without a last sync, a text of the page whose characters do not all
  stand in the file in the same order gets a copy and a notice (`holds_whole`
  in `crates/holon-file-sync/src/lines.rs`). Blanks at the end of a line do not
  count.
- The rule is tested by
  `a_text_that_a_slot_brought_gives_way_unless_it_was_saved_later`
  (`crates/holon-file-sync/src/lines.rs`), with each indent of 0 to 2 blanks.
- The start of the app is tested by
  `a_first_start_keeps_the_spaces_that_the_file_lost_with_loro` and
  `a_first_start_keeps_the_spaces_that_the_file_lost_without_loro`
  (`crates/holon-integration-tests/tests/org_suite/indented_source_block_keeps_its_first_line.rs`).
- The three tests are red with the planted fault
  `without-a-base-blanks-and-order-go-without-a-copy`.
