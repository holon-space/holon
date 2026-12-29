---
id: 2026-12-27-a-page-opened-beside-a-pause-free-writer-stays-empty
date: 2026-12-27
gap: COVERAGE
secondary: ORACLE
model: UNMODELLED
status: FIXED
summary: >-
  A page that is opened while something writes its lines without a pause stays
  empty until the writes stop.
---

## Bug
Found while a model of the page drawing was written for holon-work#2621, then
shown by a test (holon-work#2627). Not seen by a person. An agent or an import writes in
this way.

## Root cause
Each change of the page or of a direct child is a trigger, and
`run_reactive_watcher` (`crates/holon/src/api/ui_watcher.rs`) ended the drawing
under way at each trigger. When the next change came before the drawing was
finished, no drawing was ever finished. Red test:
`page_opened_beside_a_writer_pbt::a_page_draws_beside_a_writer_of_its_lines`
(`crates/holon/tests/`). The same writer on another page does not delay the
drawing.

## Missing piece
COVERAGE: no generator wrote while a page drew; each step waited until the page
was at rest. ORACLE: no check asked for a drawing while writes go on.

Model: no spec on main names the trigger of a page drawing, so none could ask
whether a drawing ends under steady triggers.

## Remedy
`draw_in_turn` lets a drawing finish. Triggers that arrive meanwhile are kept,
and one more drawing answers all of them. The property
`turns::each_drawing_finishes_and_one_more_answers_all_kept_triggers` (same
file) draws orders of triggers with a hold inside the drawing and compares each
start, each generation and each variant with this rule.

A kept trigger stays owed to the settle until a drawing that has read it is
shown. The property of the module `handover` (same file) has kept triggers and
finds a settle that comes before that drawing.

No spec candidate: one loop owns the drawings, and `turns` runs that loop
itself under drawn orders, so a spec would only copy it.
