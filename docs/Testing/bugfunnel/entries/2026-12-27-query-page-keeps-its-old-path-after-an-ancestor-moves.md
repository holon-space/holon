---
id: 2026-12-27-query-page-keeps-its-old-path-after-an-ancestor-moves
date: 2026-12-27
gap: COVERAGE
secondary: null
model: UNMODELLED
status: OPEN
summary: >-
  An open page whose query uses the path of the page keeps the rows of the old
  path after a block above the page moves. A page opened later is right.
---

## Bug
Found by reading what a page drawing reads, for holon-work#2621. Not seen by a
person.

## Root cause
`render_entity` (`crates/holon/src/api/block_domain.rs`) looks up the path of
the page and puts it into the query. `watch_ui`
(`crates/holon/src/api/ui_watcher.rs`) listens only to the page and its direct
children, so a move further up starts no new drawing and the query keeps the
old path. Red test:
`redraw_only_on_dependency_pbt::a_query_on_the_path_follows_a_moved_ancestor`
(`crates/holon/tests/`).

## Missing piece
COVERAGE: no keystone generator writes a query with `$context_path_prefix`.
ORACLE: "an open page shows what a page opened now shows" was no check either;
the new test has it.

Model: no spec named the trigger of a page drawing.

## Remedy
Open, part of holon-work#2621: a drawing notes what it has read, the path too,
and a change of that wakes the page. `docs/Testing/ModelChecking/BellWake.tla`
models the hand-over.
