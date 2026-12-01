---
id: 2026-12-01-breadcrumb-error-sticks-after-a-creation-slot-create
date: 2026-12-01
gap: COVERAGE
secondary: none
model: UNMODELLED
status: FIXED
summary: >-
  After a create through the creation slot, the breadcrumb showed "has no
  path in block_with_path" and kept it after the path row landed: the bar
  read the newborn's path once, before the engine projected the row, and
  nothing read it again.
---

## Bug

Found on the phone in the #1603 device step (holon-work #1583). The bar
showed "Breadcrumb unavailable: breadcrumb: block block:<new id> has no path
in block_with_path" (crates/holon/src/api/query_engine.rs:234) and stayed
red when the path row existed. A tap into the block did not clear it.

## Missing piece

COVERAGE: `birth_creation_affordance` seats the caret on the newborn before
its row exists (crates/holon-frontend/src/reactive.rs:3192); the SQL row
follows through the outbound projector. The bar resolves once per change of
caret or view (frontends/gpui/src/lib.rs, `last_breadcrumb_key`), so the
first read failed and the error stuck. The #1583 slot test put the caret on
the slot but never typed into it, so no test read the bar after a birth.
Red on the host: `c1603.red.20261201T162848Z` (log line 107, the path row
exists and the bar paints the error).

Model: UNMODELLED. Keystroke.tla anchors `birth_creation_affordance` and
models the caret-before-node order, but no spec has a reader of a derived
row such as `block_with_path`; the failing function (`resolve_trail`) has no
`Models:` line. A spec does not pay off: the fix is one reader that retries
on engine progress, and the windowed test pins it.

## Remedy

FIXED. A missing path of the caret's block is pending while the block's row
has not landed or the engine is not quiet; the read retries on each
`UiWatermark::changed()` (frontends/gpui/src/breadcrumb.rs, `caret_trail`).
It is an error once the row landed and the engine is quiet, or after a 10 s
hang guard. No query engine contract change.

Locked by `the_bar_follows_the_caret_onto_a_block_created_in_the_same_gesture`
(frontends/gpui/tests/breadcrumb_resolves_from_view_root_windowed.rs): a
keystroke into a slot and an Enter split, then a caret on a block with no row
must end in a painted error. Class: the breadcrumb is the only one-shot read
keyed on a caret move that maps a missing row to a painted error
(target/1583/class-hits.txt).
