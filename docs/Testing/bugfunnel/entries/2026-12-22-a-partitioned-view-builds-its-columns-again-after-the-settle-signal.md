---
id: 2026-12-22-a-partitioned-view-builds-its-columns-again-after-the-settle-signal
date: 2026-12-22
gap: COVERAGE
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  A resize that lands while a partitioned view starts to rebuild makes it build
  the same columns a second time, after `UiWatermark::owed()` is already empty.
---

## Bug
`a_partitioned_view_settles_on_each_resize`
(crates/holon-frontend/tests/driver_settle_schedule.rs) was red one time in a
final test set and green in three runs alone: "the columns were replaced after
owed() emptied". The columns were correct both times. A user pays one more build
of the columns; a test that waits for the settled view can see them replaced.

## Root cause
`create_partitioned_driver` (crates/holon-frontend/src/reactive_view.rs) rebuilt
for each emission of the space signal and did not ask if the space was owed:
1. The driver takes an emission.
2. A write puts a new space and marks the signal again.
3. The rebuild reads the new space, shows it, and `owed()` is empty.
4. The driver takes the emission of step 2 and builds the same columns again.

## Missing piece
COVERAGE: no test could put a write between step 1 and step 3, so the failure
depended on the scheduler. The oracle was there: the settle property names the
late replacement.

UNMODELLED: no `Models:` line names the driver. A spec does not pay off: the
hand-over is one flag in one function, and the forced property below covers it.

## Remedy
Fixed. The driver rebuilds only for a write of the space that the columns do
not show yet, with the same guard as the other drivers.

`a_partitioned_view_builds_its_columns_once_per_owed_space` (tests in
reactive_view.rs) polls the driver itself and holds it between the emission and
the read. It is red without the guard on "write in the hold" and green with it.
The case that the generator found is a static example of the settle property.
