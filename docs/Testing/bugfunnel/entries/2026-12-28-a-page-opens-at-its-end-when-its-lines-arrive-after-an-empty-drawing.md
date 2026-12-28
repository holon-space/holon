---
id: 2026-12-28-a-page-opens-at-its-end-when-its-lines-arrive-after-an-empty-drawing
date: 2026-12-28
gap: ENVIRONMENT
secondary: ORACLE
model: UNMODELLED
status: FIXED
summary: >-
  A list or page in the desktop app opens at its end when its lines arrive
  after its first empty drawing, and a list that the person scrolled loses
  its top line when lines change above it.
---

## Bug
- Found by an agent in a window test of the lane of #2202 (holon-work #2212), outside the gate tests.
- A list drawn empty, then 60 lines arrive: the first drawn line is line 24, not line 0.
- The same on main 06a83701, 20 of 20 runs each, for: one `Replace` of 60 lines, 60 `InsertAt`, 60 `Push`, lines put in after `scroll_to_top`, and lines put in above and at the top line of a moved list.

## Root cause
- An empty drawn list sets the top to "line 0, offset 0" as a fixed place (gpui `list.rs`, `ListState::splice`).
- `ReactiveShell::apply_diff` spliced the list state at each change (frontends/gpui/src/views/reactive_shell.rs, the arms `Replace`, `InsertAt`, `Push`, `RemoveAt`, `Move`, `Pop`, `Clear`).
  - `splice` counts lines put in at or before the top as lines above it, so the top went to line N, the end.
  - A `Replace` with another count put the top inside the replaced range, so a scrolled list went to line 0.
  - A `Replace` with the same count in another order kept the index, so another line came to the top.
- Nothing told the list state that "line 0, offset 0" means "at the start".
- The place was read anew from the list state at each change. When a change or the layout moved the top away from the line the person left there, the next change kept the new top line, not the person's line.
  - Example: a list with a sort key (each change is a `Replace`), scrolled by the wheel; a notice goes and comes back, and the marked line moves 520 px up.

## Missing piece
- Environment: the test window draws after each single change (gpui `app.rs`, test mode only); the app draws once per screen frame, so many lines arrive between two drawings. The window tests also gave each list all its lines at its birth.
- Oracle: no check said which part of a page is in view. `inv-frontend-bounds-rendered` asks only for an unbroken part, and a page open at its end passes.
- Model: no `Models:` line names `reactive_shell.rs`. A spec does not pay off: the order is one change batch against one drawing of one shell, and the window property test forces that order with a list hold.

## Remedy
- `render` alone brings the list state up to date from the line identities (`bring_list_state_up_to_date`, `plan_lines`): the start stays the start, else the top line keeps its place; the typed line stays in view.
- The list remembers the person's place (`KeptPlace`, `kept_place` in reactive_shell.rs): the top line and its offset. It is kept over changes and ends at each scroll: a wheel or touch step, a jump, a scroll to the top, the move that keeps the typed line in view.
- Feature `pbt`: a hold for one whole list (frontends/gpui/src/bridge_hold.rs) applies a batch of changes with no drawing between them.
- Property test with fixed cases: frontends/gpui/tests/list_keeps_its_place_windowed_pbt.rs; each planted fault turns a fixed case or another window test red.
- Window test for a long page that opens at its first line: frontends/gpui/tests/long_page_opens_at_its_start_windowed.rs.
- Open on card #2640: the Journals feed, a long sidebar list, the drawn check in the big window test, release times.
