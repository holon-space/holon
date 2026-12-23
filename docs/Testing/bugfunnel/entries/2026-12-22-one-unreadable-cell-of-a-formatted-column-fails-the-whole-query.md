---
id: 2026-12-22-one-unreadable-cell-of-a-formatted-column-fails-the-whole-query
date: 2026-12-22
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  One shopping amount with a line break ("2kg⏎fresh") made every query that
  read its row fail, so the whole shopping list was hidden.
---

## Bug
Found by reading the code (card #911), not seen in the app. A column with
`format: tsl_count` holds the text `2kg⏎fresh` in one row. A query over the
table returns `QueryError("column 'c': ...")` and no row at all.

## Root cause
- `crates/holon-lens/formats/tsl_count.yaml` took any other text with
  `otherwise: { copy: ".*" }`. In a regex `.` does not match a line break, so
  the format did not read every text.
- `typed_cell` in `crates/holon-turso/src/turso.rs` turns one cell that its
  format cannot read into an error of the whole query.
- `check_formats_on_text_columns` in
  `crates/holon-profiles/src/type_registry.rs` asked only for a TEXT column. It
  did not ask if the format reads every text.

## Missing piece
- Can a test generate the state? No. The text generators of
  `crates/holon-lens/tests/props.rs` drew only texts that the format was
  written for, and no engine test stored a line break in a formatted column.
- Would an oracle go red? Yes. The parse law of the format and the `expect` on
  the query fail at the first such text.

## Remedy
- `Format::unreadable_text` computes from the language of the format a shortest
  text that it refuses. The type registry refuses a field whose format has one,
  and the message shows that text.
- `tsl_count` reads every text (`(?s).*`).
- Tests: `a_format_reads_every_text_or_names_one_it_refuses` and
  `a_drawn_union_names_a_shortest_refused_text` (holon-lens),
  `a_format_that_cannot_read_every_text_is_refused_at_registration`
  (holon-profiles), and a row with a line break in
  `a_query_row_of_a_formatted_column_is_a_quantity` (holon-turso).
- The keystone does not draw a line break in an amount: the fault is in the
  language of one format, which the holon-lens property covers.
- Not checked: two devices with different versions. An older Holon still cannot
  read an amount with a line break that a newer one wrote.
