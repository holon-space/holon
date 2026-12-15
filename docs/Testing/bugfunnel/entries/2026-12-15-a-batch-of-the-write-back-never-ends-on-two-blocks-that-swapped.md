---
id: 2026-12-15-a-batch-of-the-write-back-never-ends-on-two-blocks-that-swapped
date: 2026-12-15
gap: COVERAGE
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  When two blocks swapped their parent relation while the write-back read one
  batch, the write-back never ended, wrote no file again and used more and more
  memory.
---

## Bug
Found by reading the code, not seen in the app. Block `a` is below `b`. The
write-back reads the row of `a`. Then `a` moves out and `b` moves below `a`.
Then the write-back reads the row of `b`. In this batch the two rows name each
other as parent, and neither is a page.

## Root cause
`locate_batch` in `crates/holon-orgmode/src/home_authority.rs` walked up the
parents of the batch with no check for a cycle. The loop has no `await`, so it
also held its runtime thread, and its list of visited blocks grew without
limit. `subtree_of` in the same file had the same fault with sibling lists of
two moments. The walk of a single block (`nearest_page_ancestor`) has the check
and answers `ParentCycle`.

The app can reach it when both blocks are in one batch: the first snapshot, or
the subtree of a block that moved or that became a page. Each row is an own
read of the store, and nothing stops a write between two of them. The two moves
must both fall between two reads of one batch, so it is rare.

## Missing piece
Coverage: no test of the production authority gave it rows that name each other
as parent in one batch. Only the walk of a single block had such a test.
Oracle: a test that reached the state would have hung, so it would have been
seen.

## Remedy
Both walks end at a block that they have already seen and log it as an error.
`locate_batch` gives each such block the answer of the single walk. That answer
asks for a render of all tracked files, and the events of the two moves then
give both blocks their place.

`a_batch_homes_blocks_as_the_single_walk_does` and
`a_subtree_walk_ends_on_lists_that_form_a_cycle` in
`crates/holon-orgmode/tests/routing_applicability.rs` draw rows and sibling
lists of two moments. Both failed on the old code with no answer in the time
limit. A TLA+ model does not pay off: the state is two rows, and the property
test draws all shapes of it.
