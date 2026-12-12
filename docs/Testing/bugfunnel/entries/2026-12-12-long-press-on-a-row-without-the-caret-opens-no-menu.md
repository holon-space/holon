---
id: 2026-12-12-long-press-on-a-row-without-the-caret-opens-no-menu
date: 2026-12-12
gap: COVERAGE
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  A long press (a right click) opens the block editor's menu only on the row
  that already holds the caret; on any other row nothing happens.
---

## Bug
Found by Martin dogfooding on his phone: "If the cursor is in block A and I
long-press B nothing happens." Reproduced by adb: a tap into the row, then a
long press, opens the menu (Cut, Copy, Paste, Select All, Copy block ID, Share
subtree…); a long press without the tap opens nothing. A right click with a
mouse on desktop does the same.

## Root cause
- Only the row with the caret paints the editor (`editable_text`). Every other
  row paints `rendered_text`
  (`frontends/gpui/src/render/builders/rendered_text.rs`), which handles the
  left mouse button only.
- The menu is opened by the gpui-component input itself, on a right mouse down
  that lands on a mounted editor. No public API opens it, so a right click on a
  `rendered_text` row reaches no menu.

## Missing piece
- Coverage: the windowed PBT `frontends/gpui/tests/touch_context_menu_windowed.rs`
  tapped the row before each long press, so its generator never drew a long
  press on a row without the caret.
- Litmus (COVERAGE vs ENVIRONMENT): the interaction is generatable in the
  windowed test (a long press on a `rendered_text` row); only the generator
  left it out.
- Litmus (COVERAGE vs ORACLE): the fix adds a drawn axis, the caret before the
  long press ∈ {on this row, on another row, on no row}; the oracle is
  unchanged.
- Model: UNMODELLED. The menu is a hand-over: the right click lands on the
  read-only row, and only the editor that renders for that row later can open
  the menu. No `Models:` line names `rendered_text.rs` or `editable_text.rs`,
  so no spec or conformance PBT saw that the click had nowhere to go. The
  first fix showed the order matters: a replay from the focus arrival ran
  before the frame that paints a cached editor, and hit the read-only row
  again.

## Remedy
- The windowed PBT draws where the caret is before the long press, with
  Martin's case (caret in one row, long press on another) as a static case.
- A right mouse down on a `rendered_text` row arms an editor menu for that row
  and focuses it (`frontends/gpui/src/lib.rs` `editor_menu`); the render of
  that row's editor replays the right click after its draw, so the editor's
  own menu opens. The first focus value other than that row drops the arm.
- The PBT checks after every step that no arm is left over, and draws a press
  followed by a tap on another row before the pressed row paints.
- Spec candidate: a small TLA+ model of arm, focus move, render and replay,
  with the properties "a replay reaches only the pressed row's painted editor"
  and "no arm outlives a focus move". Not written now: the windowed PBT drives
  the real frame order, which such a model would abstract.
