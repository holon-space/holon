---
id: 2026-12-01-creation-slot-paints-the-tree-chrome-dot-instead-of-a-bullet
date: 2026-12-01
gap: PERCEPTION
secondary: null
model: none
status: FIXED
summary: >-
  The trailing "write here" row (the creation slot) painted the tree's small
  grey chrome dot instead of a block bullet, and a slot that held the caret
  painted the block bullet AND the grey dot.
---

## Bug

Martin's Android report (holon-work #1591, part of #1603): below the last
block, the empty trailing row showed a smaller grey dot at another x than
the block bullets. An empty block with the caret showed a full teal bullet
and the grey dot.

## Root cause

- A creation slot row skips the tree rules in every state (the slot is
  neither a canonical row nor advice).
- Every outline tree turns the chrome bullet off only through a rule
  (`show_bullet: false`), so the slot's `tree_item` kept the default
  `show_bullet = true` and drew `bullet_dot` (7 px, muted, at the gutter).
- The unfocused slot template drew no bullet of its own. The caret-holding
  slot rendered the block template, which draws the block bullet, so the
  row showed two markers.

## Missing piece

- No test judged the look of the slot row. The windowed journals rung
  painted the empty day's slot but read only the bullet of a real row.
- No assertion compared the slot's marker with a block bullet (glyph, size,
  x) or checked that the slot draws no chrome dot.

## Remedy

FIXED.
- The slot row always carries `show_bullet: false`
  (`creation_slot_chrome`, both the streaming and the static tree path).
- The slot template draws the block bullet glyph (`icon("circle")`, size 12,
  primary, mt 12) with opacity `CREATION_SLOT_BULLET_WEIGHT` (0.35, one
  named constant). A caret-holding slot keeps the block template, so it
  shows one full bullet.
- The GPUI icon builder tracks a row's bullet as `block_bullet::<row>`
  with its opacity, so a windowed test can compare the boxes.

Locked by:
- `creation_slot_bullet_is_the_block_bullet_and_no_chrome_bullet`
  (`crates/holon-frontend/src/reactive_view.rs`): every path, parent and
  caret state, plus a newborn.
- REQ6 of `journals_logseq_look_heading_floor_and_empty_bullet`
  (`frontends/gpui/tests/gpui_journals_logseq_look.rs`): the real app, an
  unfocused slot, a caret-holding slot and a clicked slot; no chrome dot,
  the slot bullet box equals a block bullet box, faded only while it waits.
- P4 of `phone_width_outline_text_start`
  (`frontends/gpui/tests/phone_width_outline_windowed.rs`): the same box
  and fade at every window width from 300 to 1600 px.
