---
id: 2026-12-16-a-page-deleted-during-a-full-projection-keeps-its-child-rows
date: 2026-12-16
gap: COVERAGE
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  A page deleted while a full projection pass writes its rows goes, but the
  rows of its children stay in the database until the next full pass.
---

## Bug
The rows of the children of a deleted page stay in `block_raw`. Found while a
new incremental reader was checked against the view engine: 17 of 25 runs were
green, and each red run had a commit during a full pass.

## Root cause
A full pass read the rows of a doc, wrote them to the database, and only then
built the index `TreeID -> stable id` in a second read
(crates/holon-loro/src/loro_sync_controller.rs `project_pass`). A page delete
that commits between the two reads is in the index and not in the rows. The
next pass gets the delete of the page only, looks for the page's children in
the index, and finds none. Nothing retracts their rows.

## Missing piece
Coverage: no test committed a delete between the two reads. Oracle: the sink
rows against the blocks of the docs would have gone red.

Model: no spec names the projection. A spec does not pay off here: the repair
takes the window away, because rows and index come from one read.

## Remedy
`read_full` builds the index under the read guard of the rows. The PBT
`the_sink_holds_exactly_the_rows_of_both_docs`
(crates/holon-integration-tests/tests/loro_suite/loro_projection_rows_follow_both_docs.rs)
commits a page delete from the sink's apply hook, which runs between the two
places. It is red when the index is built after the rows are written.
