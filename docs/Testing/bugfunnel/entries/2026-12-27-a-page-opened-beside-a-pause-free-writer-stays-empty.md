---
id: 2026-12-27-a-page-opened-beside-a-pause-free-writer-stays-empty
date: 2026-12-27
gap: COVERAGE
secondary: ORACLE
model: UNMODELLED
status: OPEN
summary: >-
  A page that is opened while something writes its lines without a pause stays
  empty until the writes stop.
---

## Bug
Found by the model of the page drawing for holon-work#2621, then shown by a
test. Not seen by a person. An agent or an import writes in this way.

## Root cause
Each change of the page or of a direct child is a trigger, and
`run_reactive_watcher` (`crates/holon/src/api/ui_watcher.rs`) ends the running
drawing at each trigger (`switch_map`). When the next change comes before the
drawing is finished, no drawing is ever finished. Red test:
`redraw_only_on_dependency_pbt::a_page_draws_beside_a_writer_of_its_lines`
(`crates/holon/tests/`): no drawing in 2 s beside more than 200 writes, and one
14 ms after the last write. With the same writer on another page the drawing
comes in 45 to 132 ms (test profile, Linux).

## Missing piece
COVERAGE: no generator writes while a page draws; each step waits until the
page is at rest. ORACLE: no check asks for a drawing while writes go on.

Model: no spec named the trigger of a page drawing.
`docs/Testing/ModelChecking/BellWake.tla` has this design as `abort`, and it
violates `WakeEndsInDrawing`.

## Remedy
Open, part of holon-work#2621: a drawing always ends, and the changes that come
during it give at most one more drawing.
