---
id: 2026-12-27-a-join-drops-the-rows-that-only-the-table-has
date: 2026-12-27
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  A join that gave an own type other fields dropped the table of the type, and
  with it the rows that only this device's database had. No notice said so.
---

## Bug

A device had a type of its own. Some rows of it were only in the table of the
database, because an older version of Holon did not write typed rows into the
document. The device joined another one that declares the type with other fields.
After the next start these rows were in no table and in no archive.

## Root cause

`drop_replaced_type_tables` in `crates/holon-app/src/type_admission.rs` dropped
the table, because the archive of the join has the rows. The archive holds the
document only. A row that was never in the document is not in it.

## Missing piece

- "Is there a transition sequence that reaches this state?" No. Each join test
  wrote its rows through the document, so the table and the document agreed.
- "If a case had hit this state, would an invariant have gone red?" Yes. The
  join tests compare the rows that the device held with the rows and the notice
  after the join.
- Litmus for an order bug: no order is needed, so `model: none`.

## Remedy

A table with rows is renamed, not dropped, also when the archive has each id: a
value of the table can differ from the one in the document. One
notice names the type, the number of rows and the table. The new table takes the
rows of the joined store, and a second join does not touch the kept table. The
test `a_join_loses_no_row_that_only_the_table_has` draws the types and their
rows, joins two times, and reads all tables after three starts each time.
