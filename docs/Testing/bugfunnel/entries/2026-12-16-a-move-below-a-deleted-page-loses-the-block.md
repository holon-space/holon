---
id: 2026-12-16-a-move-below-a-deleted-page-loses-the-block
date: 2026-12-16
gap: COVERAGE
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  A move that names its new parent by the raw tree id of a deleted node, or of
  a node below a deleted page, answers Ok and the moved block is gone. A create
  by the same parent leaves a dead node in the tree.
---

## Bug
`update_parent_id` and `update_block_position` take a parent id as a stable id
or as a raw tree id. With the raw id of a node that is deleted, or that is
below a deleted page, a write had one of three outcomes:

1. Silent loss: the move of a live block answered Ok and put the block below
   the dead node. The block was then deleted for each reader. `create_blocks`
   with such an id as its `after` also answered Ok, for a block that no reader
   shows.
2. The move answered an internal error, but the block was already below the dead
   node and gone.
3. A create answered an internal error and left the new node below the dead
   one.

Found by reading the callers of the liveness rule,
then shown by a test of each write. No user report names it.

## Root cause
The route of a parent (crates/holon-loro/src/loro_backend.rs
`resolve_write_target_for_parent_sync`) found no tree with the node alive and
sent the write to the global tree, on the assumption that the write itself
refuses a missing parent. The write asked only if the node has fields
(`get_meta`), and Loro answers yes for a deleted node. Loro itself does not
refuse a create or a move below a deleted node.

## Missing piece
Coverage: the tests named a deleted parent only by its stable id. The index of
stable ids holds live nodes only, so that route refuses.

Model: the specs have no raw tree ids; a spec does not pay off for an argument
check.

## Remedy
The route refuses a raw id that no tree holds alive with "Block not found",
before the write makes a node. `create_blocks` checks its `after` in the same
way. The resolve of a parent in the write uses the one liveness rule. The test
`a_write_by_raw_id_below_a_deleted_page_changes_nothing` in
crates/holon-loro/tests/write_below_deleted_page.rs runs each write for the
page, its child and its grandchild, deleted by this device and by a peer.
