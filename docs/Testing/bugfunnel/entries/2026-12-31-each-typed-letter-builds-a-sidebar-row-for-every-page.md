---
id: 2026-12-31-each-typed-letter-builds-a-sidebar-row-for-every-page
date: 2026-12-31
gap: ENVIRONMENT
secondary: ORACLE
model: none
status: FIXED
summary: >-
  Each typed letter and each caret blink drew the left sidebar again, and each
  drawing built a row for every page, so letters appeared seconds late in a
  large vault.
---

## Bug

Martin typed in ordinary use and the letters appeared seconds late. With the
sidebar closed the delay was gone. Card #2692.

## Root cause

- A letter makes the window's root view dirty. The root draws the drawers, and
  the left sidebar's `ReactiveShell` was not a cached view, so gpui drew it
  again with each drawing of the root.
- In that drawing `eager_collection_div` (`frontends/gpui/src/render/builders/column.rs`)
  built every row of the page tree, also the rows out of sight.
- Counted in a headless window on made-up vaults (test profile): one letter
  built 230, 2,030 and 20,030 sidebar rows at 20, 200 and 2,000 pages, one
  caret blink 23, 203 and 2,003.

## Missing piece

- Keys sent by MCP force a refresh of the whole window after each input
  (`frontends/gpui/src/lib.rs`), so a cached view would not have helped there,
  and the latency tests type there. Their vaults are small, so the cost of a row
  for each page stayed below their limits.
- No test counted the work of one drawing. A time limit cannot see it in a
  small vault; a count can.

## Remedy

- The drawer's panel is a cached view (`drawer::render_panel`,
  `live_block::render_cached`); its elements stay in the `BoundsRegistry` when gpui
  shows its last drawing again.
- In a drawer's block a stacked content-height collection builds only the rows
  that meet the content mask (`StackedRows` in `column.rs`); row heights are
  kept between drawings. Query results in a page, accordions and the Settings
  modal still build every row: gpui gives keys only to a drawn editor, so a
  letter typed into a row out of sight would be lost.
- `frontends/gpui/tests/sidebar_draws_what_changed_windowed.rs`: real keys
  without a forced refresh; a letter and a blink build 0 sidebar rows, each
  drawing of the sidebar builds at most the rows in sight plus two, and the rows
  in sight are those of a full drawing after each step (add, rename, move,
  delete, fold, scroll, open, window size).
- `frontends/gpui/tests/typed_row_out_of_sight_windowed.rs`: a letter reaches
  the row with the caret after the wheel, Down or Enter took it out of sight.
- Not shown: the first letter after a mouse click still draws the whole window
  once (gpui refreshes when the input changes from mouse to keyboard).
