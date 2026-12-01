---
id: 2026-11-30-action-bar-does-not-scroll-on-touch
date: 2026-11-30
gap: COVERAGE
secondary: ORACLE
model: none
status: FIXED
summary: >-
  On a phone the mobile action bar did not move under a horizontal finger
  drag, so the buttons past the right edge (go_forward, go_home) could not be
  reached.
---

## Bug

Martin's Android dogfooding (2026-11-30, holon-work #1619, part of #1603): a
sideways drag on the bottom action bar did nothing, and the last buttons
stayed off screen.

## Root cause

- The bar's scroll container (`frontends/gpui/src/render/builders/bottom_dock.rs`,
  `bottom-dock-scroll`) was a block element with one row child. A block
  stretches its child to its own width, so the content was never wider than
  the container: gpui's scroll max on x was 0 (the gpui fork, crates/gpui/src/elements/div.rs lines 2468-2475).
- Input was not the cause: a mouse-wheel event on the bar did not move it
  either, while the same touch path scrolled the outline by exactly the drag
  length (probe target/1619/1619-probe.log).

## Missing piece

- COVERAGE: no test scrolled the bar on any input, and the windowed harness
  had no finger-drag driver, only `scroll_at` (mouse wheel).
- ORACLE (secondary): `tapping_a_global_op_button_dispatches_it` tapped
  `go_home` at x=439 in a 393 px window. The headless hit test does not clip,
  and its only check (no parameter popup) also passes when nothing
  dispatches: a mutant with an empty click handler passed it.

## Remedy

FIXED.
- `bottom-dock-scroll` is a flex row, and the tier row has `flex_shrink_0`
  (the board's scroll pattern, `board.rs:501-507`).
- `pbt_harness/touch.rs` sends the gpui-mobile touch sequence (`touch_drag`,
  `touch_tap`), and both refuse a point outside the window.
- `touch_scroll_windowed.rs` pins it: a drag moves the bar exactly when
  buttons hide on the side the finger uncovers; dragging left reaches every
  button and a tap on the last one dispatches; a vertical drag scrolls the
  outline by its length.
- `tapping_a_global_op_button_dispatches_it` drags the bar to `go_home`, taps
  inside the window and asserts that the focus is cleared.
- Keystone: not reproducible there; the keystone is headless and has no
  layout. The windowed unit `touch_scroll_windowed` is the pin.
