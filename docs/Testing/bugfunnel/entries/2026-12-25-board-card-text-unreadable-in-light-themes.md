---
id: 2026-12-25-board-card-text-unreadable-in-light-themes
date: 2026-12-25
gap: ORACLE
secondary: COVERAGE
status: FIXED
summary: >-
  A board card painted a fixed dark ground under text in the theme's colour, so
  in every light theme the text could not be read. An open board also kept the
  old accent colours after a change of the theme.
---

## Bug

- In each light theme the title of a board card reached 1.0:1 to 2.5:1 against
  the ground below it; body text needs 4.5:1.
- The muted text of holonDark and both texts of solarizedDark were below 4.5:1
  as well.
- After a change of the theme, an open board kept the accent colours of the old
  theme.

## Root cause

- Ground and text came from two sources: the ground from a constant in
  `frontends/gpui/src/render/builders/board.rs`, the text from the theme.
- The 15 % tint was mixed in without a look at the text on top of it.
- A lane keeps its first cards (`lane_state`), and a card held a resolved
  colour instead of the name of its accent.

## Missing piece

The board tests judged rows, refusals and geometry. No test compared the text
of a card with the ground below it, and the card declared no painted colour,
so no layout record could show the fault. No test changed the theme while a
board was open.

## Remedy

FIXED.
- `card_colours` resolves ground, stripe and texts from the active theme when
  the card is painted.
- `readable_tint` (`frontends/gpui/src/render/builders/theme.rs`) tints the
  page background only as far as both texts stay at 4.5:1.
- Locked by `board_card_text_is_readable_in_each_theme` (every shipped theme
  with every accent, then drawn themes) and, for the change of the theme, by
  `an_open_board_follows_a_change_of_the_theme`.
- solarizedLight stays below the limit by its own colours: its text reaches
  4.13:1 on its own page background. The test names it in a closed list.
