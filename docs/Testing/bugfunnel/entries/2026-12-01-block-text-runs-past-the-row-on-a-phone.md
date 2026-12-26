---
id: 2026-12-01-block-text-runs-past-the-row-on-a-phone
date: 2026-12-01
gap: ORACLE
secondary: COVERAGE
model: none
status: FIXED
summary: >-
  On a phone-width window a block's text box was laid out as wide as its
  row, so it ran past the right edge by the width of the toggle and bullet
  beside it; the windowed test read the clipped rect and passed.
---

## Bug

Martin's Android report (holon-work #1587): long block text is cut at the
right screen edge. On the host at 360 px the text box of a plain block is
laid out from x 68 with width 300, so it ends at 368, 8 px past the window
and 20 px (the bullet chrome) past its row.

## Missing piece

ORACLE: the windowed check "text ends inside its row" read `ElementInfo`'s
x/width. That rect is the intersection of the layout box and the clip area
(`crates/holon-frontend/src/geometry.rs:38-44`), so a text box cut at the
window edge reported right=348 and passed. The first host run of the card
was green for this reason.

COVERAGE: before the card no test drew long block text at phone width.

## Remedy

FIXED. The `rendered_text` and `editable_text` root boxes get `min_w(0)` and
keep `w_full`, so a row shrinks them by the chrome beside them. The widget
owns it, so all four block row variants get it.

Locked by `long_top_level_block_text_wraps_inside_the_row`,
`long_nested_block_text_wraps_inside_the_row`,
`long_journal_block_text_wraps_inside_the_row` and
`block_text_in_a_column_keeps_its_width`
(`frontends/gpui/tests/phone_width_outline_windowed.rs`), which now read the
laid-out box (`clip.layout`). Red: the card contents at 360 px ended at
368 > 360. The rest of the clipped-rect oracle class is holon-work #1638.
