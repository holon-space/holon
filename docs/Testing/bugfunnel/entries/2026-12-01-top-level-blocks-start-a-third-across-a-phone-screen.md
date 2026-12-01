---
id: 2026-12-01-top-level-blocks-start-a-third-across-a-phone-screen
date: 2026-12-01
gap: PERCEPTION
secondary: null
model: none
status: FIXED
summary: >-
  On a phone-width window a top-level block's text started about a third of
  the way across the screen: the outline used the desktop panel padding and
  indent at every width.
---

## Bug

Martin's Android report (holon-work #1586): on a 1080 px wide phone the
bullet of a top-level block sat at x≈260 and its text at x≈410 physical px,
so a third of the width carried no text.

The host windowed probe measured 116 px of 360 (32%) in the journals feed
and in the main panel alike: panel padding 40 + indent 20 + chevron gutter
20 + gap, bullet box, row gaps and text padding 36. The device's larger
offset is not yet explained (a later device step settles it).

## Missing piece

Every layout px came from `LayoutStyle::default()` at every width. No test
judged the text start against the window width: the windowed outline tests
run at desktop widths, and the tree-row fixture is hand-built without the
panel and `expand_toggle` padding.

## Remedy

FIXED. `LayoutStyle::for_width` gives panel padding 12 and indent 12 below
the app's one phone breakpoint (`PHONE_WIDTH_BREAKPOINT_PX`, holon-api); the
chevron gutter stays 20. The render context picks the style from the engine
viewport width, so a resize or a rotation re-selects it. Text start at
360 px: 80 px (Martin's budget).

Locked by `phone_width_outline_text_start`
(`frontends/gpui/tests/phone_width_outline_windowed.rs`): the real app over
`outline_width()` from 300 to 1600 px, journals feed and main panel; text
start <= 80 px below 600, strictly growing with depth, desktop offsets
unchanged.
