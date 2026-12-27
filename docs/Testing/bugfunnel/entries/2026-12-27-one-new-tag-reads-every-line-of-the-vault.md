---
id: 2026-12-27-one-new-tag-reads-every-line-of-the-vault
date: 2026-12-27
gap: ORACLE
model: UNMODELLED
status: FIXED
summary: >-
  One new tag read every line of the vault, and a changed tag or text could
  compute the paths of all lines below again. A write of many lines at once
  took time that grew faster than the number of lines.
---

## Bug
Found by a measurement of the time that each view takes in a large vault, not
by a test: the view `block` took more than half of the upkeep of all views, and
its share grew with the number of lines.

## Root cause
`block` joined four lists in one view. The engine keeps the result of a join
that feeds the next one, without an index, so a change in a later list read
that whole result. `block_with_path` stood over `block`, and a change of a list
there could compute the paths of every line below, though no list is a column
of that view.

## Missing piece
ORACLE: a cost test existed for one new line only
(`crates/holon-turso/tests/block_with_path_upkeep_scaling.rs`). No test counted
the steps of a tag, a text, a move or a delete, nor varied the lines below.

Model: no spec names this. It is the cost of one step, not an order of events.

## Remedy
Narrow views with one join each (`edge_list_views` in
`crates/holon-turso/src/schema_modules.rs`), and `block_with_path` reads
`block_raw`. Tests: `block_view_upkeep_scaling.rs` (steps of every kind of
write, in two sizes and with 0 to 999 lines below), `block_view_contract_pbt.rs`
(both views equal their rows computed anew after each drawn write), and in
`warm_reboot_keeps_matviews.rs` the upgrade stopped after each statement.
