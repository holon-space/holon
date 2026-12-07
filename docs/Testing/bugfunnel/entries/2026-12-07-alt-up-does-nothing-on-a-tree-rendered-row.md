---
id: 2026-12-07-alt-up-does-nothing-on-a-tree-rendered-row
date: 2026-12-07
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  On a page drawn as a tree, Alt+Up and Alt+Down did nothing and said
  nothing: the chord lookup read only the op-less `tree_item` wrapper, never
  the row it wraps.
---

## Bug
Found by the #1686 lane: its hand-authored keystone case failed with
`chord KeyChord({Alt, Up}) did not dispatch op "move_up" on block:c2`.
Every chord line in the diagnosis read `tree_item ops=[] → tree → …`,
`match=false`. Card #1743.

## Root cause
The focus path ends at the first node that carries the row's entity. On a
tree page that is the `tree_item` wrapper, which binds no operations. The
chord lookup read only that node's ops, then bubbled up to ancestors, so the
row's own `move_up`/`move_down` (one level down) were never seen. The same
first-match rule sat in all four focus-path walkers and in
`find_click_intent_oneshot`.

## Missing piece
Coverage. No test drove a chord through chrome: the focus_path unit tests
built bare rows, and a gate-budget keystone run drew MoveUp 0 times, so its
loud chord assert (op_write_cap.rs `send_block_chord`) never fired.

## Remedy
- One helper in focus_path.rs (`own_binding`) looks up a chord or click in
  the focused entity's own subtree, shallowest node first, then bubbles up.
  Two different ops on one trigger at one depth panic with a named error.
- crates/holon-frontend/tests/focus_chord_origin.rs: a PBT draws rows under
  production chrome (`tree_item`, streaming tree, `live_block`, template
  wrappers) and checks every routing entry point.
- Keystone case `alt-up-and-alt-down-move-a-tree-rendered-row`.
