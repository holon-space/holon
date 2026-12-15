---
id: 2026-12-16-a-moved-block-leaves-its-subtree-in-the-old-page-file
date: 2026-12-16
gap: COVERAGE
secondary: null
model: UNMODELLED
status: PARTIAL
summary: >-
  After fast moves beside a block that becomes a page, lines stayed in the
  file of the old page or at a wrong place, until the next change or start.
---

## Bug
Found by a new property test of the write-back, not seen in the app. A block
becomes a page, and a block below it moves at the same moment. At rest the
block or its children were in the file of the old page, or a block stood at the
wrong place among its siblings.

## Root cause
The write-back keeps a record of the page, the parent and the predecessor of
each block (`crates/holon-api/src/live_data/home_by.rs`). It reads the present
store when it handles an event, so its record can be ahead of the events that
still wait. It used the record to decide if work is done: an event whose block
was already at its new place did not re-derive the subtree, the group that the
block left and the group that it joined. The other blocks of these groups have
no event of their own, so nothing corrected them later.

In the property test of `home_by`, 4080 to 4390 of 20000 drawn schedules ended
in a wrong state on the old code.

## Missing piece
Coverage: `prop_convergence` gave the operator a store that changed only
between two events. It never drew a change of the store between two reads of one
event, and no page mark in the same burst as a move.

## Remedy
The record decides only what is emitted. An event re-derives the group that the
block left, the group that it joined, and the subtree when the event states a
new parent or page mark, or when the document of the block changed.

`prop_convergence` in `crates/holon-api/src/live_data/home_by/tests.rs` draws
store changes between two reads of one event. It asserts that page, parent and
order of every block equal the store at rest.
`an_undone_move_under_lag` in holon-integration-tests assures the same with the
feed of the app.

Still open, holon-work#1938: with history on, a move that is taken back before
its event sends no event for the moved block.
- A line that is moved and moved back very fast can stay at a wrong place, or in
  the wrong page file, until the next change or start.
- When a block with children is moved away and back very fast while its parent
  becomes a page, the old page file can keep its old text, and later edits on
  that old page can be missing in the file, until the next start.

Weaker by design: a block that the store no longer lists in its group may stand
at the end of that group until its next event. The other members keep an order
that the store had, and at rest there is no exception.

A TLA+ model does not pay off: the state is the tree and its order, and the
property test draws these schedules directly. `HomeBySettle.tla` models the
counters of the same operator, not the places of the blocks.
