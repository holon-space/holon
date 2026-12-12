---
id: 2026-12-12-wrapped-text-panics-on-a-run-of-spaces-and-ellipsis-overflows-its-box
date: 2026-12-12
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  The Linux framebuffer text layout panics when a wrap falls inside a run of
  spaces, and an ellipsis is drawn past the right edge of its box.
---

## Bug
Found by the new text layout property of blit-linuxfb
(`laid_out_text_stays_inside_the_wrap_width` in
`frontends/blit/linuxfb/tests/backend_pbt.rs`), run on the unchanged
`FontdueText` before any fix:
- `"     "` (five spaces), word wrap, width 10: panic
  `byte range starts at 5 but ends at 2` in `FontdueText::layout_lines`.
  Any text whose wrap point lies in a run of two or more spaces crashes the
  Kindle app.
- `"AmAaaa…"`, no wrap, ellipsis, width 1: the `...` is drawn 4..9 px, past the
  box. The ellipsis is never shortened, so a box narrower than `...` overflows.
- With `max_lines` and ellipsis, the last kept line gets `...` appended
  without making room for it, so a full line overflows by the ellipsis.

## Root cause
- `frontends/blit/linuxfb/src/font.rs` (base `d3306bd2794c`, line 285): after
  a cut the wrap skips the spaces that follow it, which can move `line_start`
  past the character being looked at; line 291 then slices
  `raw[line_start..idx + 1]` with its start after its end.
- Line 312: the truncation target `(max_w - ellipsis_w).max(0.0)` keeps the
  whole `...` even when it alone is wider than the box.
- Line 342: the `max_lines` cut sets `last.ellipsis = true` on a line that was
  laid out to fill the whole width.

## Missing piece
No test laid text out with `FontdueText`: the backend properties drew boxes
and fills only, so no generator drew wrapped text, runs of spaces, narrow
boxes or `max_lines`.

## Remedy
- When the spaces skipped after a cut reach past the current character, the
  width of the next line starts at 0 instead of slicing backwards.
- One `FontdueText::ellipsized` fits text and ellipsis into the width, dropping
  dots when even `...` does not fit; both ellipsis paths use it.
- The property draws empty strings, spaces only, one long word, words,
  printable Latin-1 lines, every wrap, overflow and alignment, and `max_lines`;
  it is green after the fix.
