---
id: 2026-12-27-entries-only-in-the-database-reach-no-other-device-and-no-notice-says-so
date: 2026-12-27
gap: COVERAGE
model: UNMODELLED
status: FIXED
summary: >-
  Persons and entries of own types that an older version had written only into
  the database looked like all others, but no other device got them, and an edit
  of them was refused. No notice said so.
---

## Bug

Found by a code audit. The document is the authority for these entries, and the
database shows it. Older versions wrote typed entries only into the database. A
start left such an entry in its table and told nobody.

## Root cause

`fill_typed_rows` in `crates/holon-loro/src/loro_sync_controller.rs` went over
the entries of the document. It looked at no table of a type without an entry
there, and it did not name a row that the document has never known.

## Missing piece

- "Is there a transition sequence that reaches this state?" No. No test put a
  row into a table past the document.
- "If a case had hit this state, would an invariant have gone red?" No. The
  tests compared the rows of the database, and such a row is there.
- `model: UNMODELLED`: no spec anchors the function. A spec does not pay off:
  the step compares two sets, and no order of events is part of it.

## Remedy

Each start reads the table of every type whose entries the document holds. One
notice lists the entries that only the database has, until each is made again.
No such row is deleted. Types that an integration writes or declares are not
part of it. The test `each_start_shows_the_typed_rows_of_the_document` draws
such rows, also of a type without any entry in the document.
