---
id: 2026-12-21-a-data-edit-redraws-the-whole-gpui-window
date: 2026-12-21
gap: COVERAGE
secondary: null
model: none
status: OPEN
summary: >-
  One field edit of one block redraws the GPUI root view 13 times and every shell view with it, because the relay
  notifies the root view on each data change; no test counted renders.
---

## Bug
A perf investigation of slow GPUI interaction found that a data edit redraws the whole window. Card #2069.

## Root cause
The relay calls notify on the root view for every data change (`frontends/gpui/src/lib.rs:1072-1074`). Every shell view
renders once per root render. In debug builds this notify is also the only frame trigger after the render watermark
moves, so the window settle depends on it.

## Missing piece
No test counted renders per view. Timing tests cannot see this on small fixtures.

## Remedy
- Experiment #2072, case 1: a render counter over `frontend.render` spans is red on this fault (root=13 on one edit).
- The fix needs another frame trigger first; the design is in #2071.
