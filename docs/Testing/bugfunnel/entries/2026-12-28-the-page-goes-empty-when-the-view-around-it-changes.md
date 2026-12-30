---
id: 2026-12-28-the-page-goes-empty-when-the-view-around-it-changes
date: 2026-12-28
gap: ORACLE
secondary: ENVIRONMENT
model: UNMODELLED
status: PARTIAL
summary: >-
  When a sidebar opens or closes, the window gets another width or a page
  inside the page folds, the lines of the page go off the screen for some
  pictures and the page often comes back at another place.
---

## Bug
- Found by Martin on the real phone and measured by an agent on the emulator (holon-work #2596)
  - Contract of the card, measured on the emulator: 19 of 20 sidebar movements at 250 lines empty the page
  - Contract of the card, real phone: a Journal day folds, 10 of 10 empty, the place jumps in 5 of 10; sidebar 10 of 10
  - Keyboard opens: 0 of 84 pictures empty (emulator, 250 lines); keyboard closing was not measured
- Shown again in a new window test before the repair (`page_stays_when_the_view_changes_windowed`)
  - Sidebar closes, phone, 250 lines: picture 1 of 47 shows no line of the page; first line row-233, after it row-7
  - Sidebar opens, desktop, 40 lines, cursor: picture 1 of 37 shows no line; place row-26 -> row-0
  - Width 1200 -> 400 with `if_space`: picture 1 of 40 lacks 14 of 14 lines
  - Page inside the page unfolds: picture 3 of 46 shows no line; place kid-66 -> row-4
  - Journal day folds: picture 4 of 41 shows no line; place day-39-entry -> day-02-entry
- A page scrolled with the mouse wheel loses its place at a new width: 17 of 20 runs red, 1200 -> 800 px, 260 lines

## Root cause
- One counter (`bump_viewport_generation`, crates/holon-frontend/src/reactive.rs) stands for the sidebar, the window size and the fold of a page inside a page
  - Every panel that watches it made its view again and let go of its rows, so the list started empty
- Late content (`expand_toggle`) was made with the size of its first making and its reads were noted nowhere
- The scroll place: `ReactiveShell::apply_diff`, arm `Replace` (frontends/gpui/src/views/reactive_shell.rs), calls `list_state.splice(0..old_len, new_len)` when the row count changes; gpui then puts the top at row 0
  - Log: every one of 36 Replace diffs from 298 to 299 rows set the top to row 0

## Missing piece
- No test judged each painted picture; the tests looked only at the settled view, where the page is back
- The keystone (`general_e2e_composed_pbt.rs`) is headless: it has no gpui list, no splice and no painted pictures, so it cannot see the empty picture (read, not run)
- No spec: the view state lives in one process and has no hand-over between owners; the order "new view while the rows are on their way" is a drawn step of the window test instead

## Remedy
- Window test `page_stays_when_the_view_changes_windowed`: a look after each task of the window; every picture must hold the lines shown before and after the step, and the first line stays for steps that keep the place
  - Drawn steps: sidebar, width, keyboard, page inside the page, line fold, typed letter, outside change, mouse wheel
- The sidebar wakes only the view that holds it; a panel that is made again keeps its rows when its query is the same
- Late content keeps its own reads and is made again when one of them changes
- The scroll place: the list keeps the person's place over each change of its rows (holon-work #2212, on main before this change)
- Open:
  - Desktop width (800 px or more) to phone width (500 px or less): the old columns leave the main panel 0 px for some pictures; the drawn test leaves this step out. Measured with the page test, 10 tries each: 1200 to 360 px and 1200 to 500 px are red 10 of 10 before the repair and after it; 800 to 500 px is red 10 of 10 before and green 10 of 10 after
  - A list that no making holds (a named source) keeps the width of its creation; read from main's code, not measured on main
  - The number of rows main makes again at a size change (100 of 100) is read from the code, not measured
