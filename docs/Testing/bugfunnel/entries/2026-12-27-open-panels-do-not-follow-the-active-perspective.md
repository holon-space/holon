---
id: 2026-12-27-open-panels-do-not-follow-the-active-perspective
date: 2026-12-27
gap: COVERAGE
secondary: null
model: UNMODELLED
status: OPEN
summary: >-
  After a change of the active perspective or of one of its panels, a panel
  that is open keeps its old view, and the root layout keeps its old drawer.
---

## Bug
Found by reading what a page drawing reads, for holon-work#2621. Not seen by a
person.

## Root cause
A panel takes its view from the active perspective
(`active_perspective_profile_override`,
`crates/holon/src/api/block_domain.rs`), and the root layout takes its columns
from the blocks of that perspective (`load_perspective_blocks`). `watch_ui`
(`crates/holon/src/api/ui_watcher.rs`) listens only to the drawn block and its
direct children, so these blocks start no new drawing. Red tests:
`redraw_only_on_dependency_pbt::a_panel_follows_the_active_perspective` and
`redraw_only_on_dependency_pbt::the_root_follows_a_panel_of_the_active_perspective`
(`crates/holon/tests/`).

## Missing piece
COVERAGE: no keystone transition changes the active perspective or a panel of
it. ORACLE: "an open page shows what a page opened now shows" was no check
either; the new test has it.

Model: no spec named the trigger of a page drawing.

## Remedy
Open, part of holon-work#2621: a drawing notes what it has read, the blocks of
the perspective too, and a change of these wakes it.
`docs/Testing/ModelChecking/BellWake.tla` models the hand-over.
