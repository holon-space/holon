---
id: 2026-12-07-undo-of-a-same-parent-reorder-does-nothing
date: 2026-12-07
gap: COVERAGE
secondary: null
model: none
status: PARTIAL
summary: >-
  Undo after move_up, move_down or a drop under the same parent does nothing
  and reports nothing: the move never enters the undo journal.
---

## Bug
Found by the #1674 row-tree PBT, which asserts the undo outcome of every op.
On a plain page, `move_up` of the last of three siblings and `move_down` of
the first change the order, and the following `undo()` returns `Empty`: the
order stays. Card #1686.

## Root cause
`move_block_prefetched` (crates/holon-core/src/traits.rs:3144-3157) reports
one delta, `parent_id` old to new. Under the same parent old equals new, so
`changes_are_vacuous` (crates/holon/src/api/operation_engine.rs:1417-1419) is
true and the journal push (:4765-4767) skips the op. Every user reorder goes
through this chokepoint. Engine PBT red at the base:
crates/holon/tests/undo_move_block_e2e.rs `same_parent_reorders_are_one_undo_step`,
`left: Empty, right: Applied`.

## Missing piece
Reach. A gate-budget keystone run (16 cases, `HOLON_PBT_TELEMETRY=1`) drew
MoveUp 0, MoveDown 0 and UndoLastMutation 0 times, so no
[reorder, UndoLastMutation] pair was ever applied (H1). No known-red row
masked it (H2 has no evidence). On the keystroke editor leg the MoveUp chord
could not reach the undo either: Alt+Up dispatches nothing on a tree row,
because the focus path ends at the `tree_item` wrapper, which carries no
operations (#1743). DragDropBlock never drew a drop under the source's own
parent.

## Remedy
- Fixed in #1686: the move also reports its order as an `after_block_id`
  delta classed `HistoryOnly`, so a same-parent reorder is one undo step.
  `UndoLastMutation` got weight 100 right after a structural op, and a
  hand-authored case locks [same-parent drag, UndoLastMutation].
- Fixed in #1743: Alt+Up and Alt+Down dispatch the row's op through the
  `tree_item` chrome, so the chord leg reaches the undo.
- Open in #1744: let a drag drop a tree or outline row between any two
  siblings (the gate-budget count of same-parent drag reorders was 0).
- Open in #805: make MoveUp, MoveDown and DragDropBlock reachable in the
  `full_headless` keystone.
