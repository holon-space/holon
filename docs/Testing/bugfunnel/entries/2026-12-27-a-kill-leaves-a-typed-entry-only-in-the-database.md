---
id: 2026-12-27-a-kill-leaves-a-typed-entry-only-in-the-database
date: 2026-12-27
gap: COVERAGE
model: UNMODELLED
status: FIXED
summary: >-
  When Holon was killed just after the database showed a new person, the
  document did not have the person, so no paired device and no rebuilt database
  could get it.
---

## Bug

Found by a code audit. The document is the authority, and the database shows
it. After a kill in a short time window the database had an entry that the
document did not have.

## Root cause

`project_entities` in `crates/holon-loro/src/loro_sync_controller.rs` wrote the
typed rows into the database first. The document was saved later in the same
pass, in `apply_ops`, before the blocks were written.

## Missing piece

- "Is there a transition sequence that reaches this state?" No. No test killed
  a session at a typed write.
- "If a case had hit this state, would an invariant have gone red?" Yes. The
  tests that lose the database compare its rows with the written ones.
- `model: UNMODELLED`: no spec anchors the function. A spec does not pay off:
  it is one order of two steps in one function, and the test kills between them.

## Remedy

The pass saves the document before the database gets a typed row. The test
`killed_starts::a_start_after_a_kill_shows_every_typed_row_once` kills a session
at that write, removes the database and starts again. It also kills the start
step at each of its places.
