---
id: 2026-12-30-the-first-letter-in-a-line-waits-for-the-database
date: 2026-12-30
gap: ENVIRONMENT
secondary: ORACLE
model: none
status: FIXED
summary: >-
  While the database is busy, the first letter typed after a change of line is
  drawn only when the database is free again, and the window stands still.
---

## Bug
- Type in one line, go to another line, type a letter while a long import or a slow query holds the database
- The window draws nothing until the hold ends. Letters after the first in the same line are drawn at once
- It happens on each page, also on one without a query of its own, because the sidebars hold queries
- Found while the reports of slow typing were measured, holon-work#2765

## Root cause
- The key goes through `ensure_focus_path` (`crates/holon-frontend/src/focus_path.rs`), which keeps its path for one line. A new line builds the path again and interprets each panel (`ReactiveEngine::snapshot_reactive`)
- `shared_live_query_build` (`crates/holon-frontend/src/render_interpreter.rs`) checked each `live_query` with `watch_query`, which waits on the thread of the window for the database and for a free worker

## Missing piece
- Could a test generate it: the keystone draws a first letter in a line, but it has no window, so the focus path of the window never runs there
- Would an oracle go red: no, no test held the database while a key was pressed, and no check looked at waits of the thread of the window

## Remedy
- The window runs no check. The watcher of the query runs it in its own task and shows its error; a view without a first delivery says "Loading…"
- `forbid_waits_on_this_thread` (`crates/holon-api/src/bridge_thread.rs`): a wait on the thread of the window stops each debug build and each test. `KNOWN_WAITS` names the places that still wait
- `letter_waits_for_database` holds the database and the workers and presses a key in a real window
- The panels are still interpreted for the first letter in a line; that is the second part of holon-work#2765
