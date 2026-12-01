---
id: 2026-12-01-held-shape-pair-wait-times-out-under-load
date: 2026-12-01
gap: FALSE-ALARM
secondary: ENVIRONMENT
model: UNMODELLED
status: FIXED
summary: >-
  Under machine load the keystone's held-shape-pair step panicked "the second
  write neither waited nor finished" although the second write had finished:
  the test's wait slept on engine progress only, and the task end is no
  progress event.
---

## Bug
The landing gate's keystone-tour step went red twice on the same code (load
about 44 and about 20) and green at load about 15. The panic was
`[SutShapeEdit::apply_held_shape_pair] the second write neither waited nor
finished` at transition 34/156, `EditDecisionPairHeld` on `block:kd-1` (first
`Split { at: 13 }`, second `MoveOut`). Found by the landing gate, not by a
person; no product defect is behind it.

## Root cause
A lost wake in the test's wait. `SutShapeEdit::apply_held_shape_pair`
(crates/holon-integration-tests/src/pbt/frontend_slice/components.rs) parks
the first write after its judgement, spawns the second, and loops on
`store_wake()` (engine progress) until the second task `is_finished()` or the
admission census `waiting` changes. The second write never waits on the first
(census at spawn `released: 2, waiting: 0`); it finishes. Its last progress
move (claim drop, CDC) comes before its JoinHandle completes. When the task
end lags behind that move, the loop reads `finished=false`, re-arms the wake,
and no later event wakes it, so the 10 s guard fires.

Evidence (lane logs, paths relative to the lane root):
- target/lane-1642/d1-probe.log run A (natural): the loop exits on
  `finished=true` after 4 progress moves in about 10 ms.
- target/lane-1642/d1-probe.log run B (200 ms pause injected between the
  second write's return and its task end): `LOST WAKE: exit condition true with
  no progress move: finished=true ... at 217.25575ms`, then the gate's panic
  after 10 s.
- H2 (blocked before admission) and H3 (slow only) are refuted: the second
  write is never blocked, and it ends 217 ms in while the loop sleeps.

## Missing piece
The wait had no event for one of its two exit conditions: the task end. The
machine load only stretched the gap between the last progress move and the
task end, which is why the gate red rate followed the load.

## Remedy
`polling::until_woken_or_joined` (crates/holon-integration-tests/src/polling.rs)
selects on the JoinHandle and the progress wake, so both exit conditions have
an event; the 10 s guard stays and its panic names the census (`waiting`,
`released`) and the parked runs. A PBT over wake sequences in
`polling::tests` pins that the wait ends at the first event that makes the
condition true or ends the task, never later (red on the old loop shape,
green on the helper). The keystone tour with the same 200 ms pause passes
step 34 on the fix. No spec models the keystone harness waits; a spec does not
pay off for a single test-side wait that the polling PBT pins. Class search
(contract keyword `tokio::time::timeout` under src/pbt) found no other loop
whose exit condition lacks its wake; the first-park wait of the same helper is
a 5 ms sleep poll that cannot miss its condition, and an event for it needs a
change signal on `DispatchHold`, an engine file.
