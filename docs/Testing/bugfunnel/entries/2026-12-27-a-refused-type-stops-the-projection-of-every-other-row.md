---
id: 2026-12-27-a-refused-type-stops-the-projection-of-every-other-row
date: 2026-12-27
gap: COVERAGE
model: none
status: FIXED
summary: >-
  While the stored table of one type was refused, one entry of that type from
  another device stopped every later change of any page from being shown.
---

## Bug

Found by a code audit. Holon does not serve a type whose stored table does not
match its declaration. When a paired device then added an entry of that type,
the pages and blocks that changed after it were not shown either, until the
next start.

## Root cause

- `project_entities` in `crates/holon-loro/src/loro_sync_controller.rs` runs
  before the blocks of a pass. It asked only if the type is declared, and a
  refused type is declared.
- The write then failed, because the table does not exist under its name. The
  pass failed, the entry stayed pending, and each later pass failed the same
  way.

## Missing piece

- "Is there a transition sequence that reaches this state?" No. No test let an
  entry arrive while its type was refused.
- "If a case had hit this state, would an invariant have gone red?" Yes. The
  settle check of the tests fails.

## Remedy

`TypedEntitySink::has_table` answers no for a refused type. The entry stays in
the document, and the remedy shows it. The drawn test
`stale_type_table_boots::the_remedy_loses_and_hides_no_entry` adds such entries
and then waits until the projection settles.
