---
id: 2026-12-25-phone-outline-wastes-half-of-each-row-on-padding
date: 2026-12-25
gap: PERCEPTION
secondary: null
model: none
status: FIXED
summary: >-
  On a phone a one-line block took 42 px of height for a 20 px line of text, so
  few blocks of a page fitted on the screen.
---

## Bug
User report from a phone: too few blocks fit on one screen. Measured in the
real app at 360 px: two one-line blocks start 42 px apart, two page rows of the
sidebar 34 px.

## Root cause
The compact style for a phone (`LayoutStyle::for_width`) changed only
horizontal sizes. The height stayed the one of the desktop:
- 8 px of padding above and below the text, in `rendered_text.rs` and in the
  size step of the editor's `Input`: 36 px for a 20 px line.
- The drop zone below each row: 4 px.
- The default gap of a tree: 2 px (`collection_layout.rs`), added below each row
  by `reactive_shell.rs`.

The bullet and the task circle had fixed top margins (12 and 10 px) that hold
only for a padding of 8 px, so a smaller padding alone moves them off the text
line.

## Missing piece
Litmus: could a headless assertion express it? Only with a number that somebody
decided. No test named a row height, so nothing could go red.

## Remedy
- On a phone a block has 4 px of padding above and below its text, as text and
  in the editor, and a tree has no default gap. A one-line block takes 32 px, a
  page row 32 px. The desktop keeps 42 and 34.
- `first_line: true` on `icon` and `state_toggle` computes the top margin from
  the padding and the line height. The old `mt` is refused with a message.
- `phone_width_outline_windowed.rs` holds the heights, the alignment, the resize
  over the breakpoint and the taps in the real app at drawn widths.
