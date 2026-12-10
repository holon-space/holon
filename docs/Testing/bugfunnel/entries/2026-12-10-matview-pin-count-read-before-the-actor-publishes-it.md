---
id: 2026-12-10-matview-pin-count-read-before-the-actor-publishes-it
date: 2026-12-10
gap: ENVIRONMENT
secondary: null
model: none
status: OPEN
summary: >-
  The matview lease actor test `a_pin_outlives_a_whole_lease_cycle` read a pin
  count of 0 right after `ensure_pinned_view` returned, once, in a full
  workspace nextest step under load; alone it stays green.
---

## Bug
In a lane's workspace nextest gate step (`--profile load-tolerant`, 8525
tests; load at the red not logged),
`holon-turso::main matview_lease_actor::a_pin_outlives_a_whole_lease_cycle`
failed at `crates/holon-turso/tests/matview_lease_actor.rs:126` with
`left: 0`, `right: 1`: `matview_stats().pinned` was 0 after the pin call
returned. The lane's diff does not touch holon-turso. The same test alone on
the same tree and profile passed 30 of 30 runs. Found by the landing gate's
step classifier as a cross-family match (the bare `assert_eq!` wording of
`span-probe-budget-count-off-by-one-load` at another site), not by a person.
Evidence: `docs/Testing/known-red-evidence/matview-pin-not-counted-under-load/gate-and-alone.log.zst`:3-7, :12.

## Root cause
Not measured. Likely, from reading the code: the actor answers a pin waiter
(`crates/holon-turso/src/turso.rs:4274`) before it inserts the live view
(`crates/holon-turso/src/turso.rs:4278`) and publishes the counters
(`crates/holon-turso/src/turso.rs:4285`). The caller wakes on the answer and
reads the counters; when the actor thread is preempted between the answer and
the publish, the caller sees the old count. Load makes that preemption likely.

## Missing piece
- Litmus ENVIRONMENT: the failing path runs in the test, but only the load of
  a full workspace step stretches the gap between the answer and the publish.
- Not FALSE-ALARM: the cause is not proven, and a counter that lags the answer
  may be a product defect (any caller that reads the counters after a pin).
- No test draws the scheduling between the actor's answer and its publish.

## Remedy
Open, owned by #1306 (the matview lease actor test card, extended for this
test). Registered as known red `matview-pin-not-counted-under-load` in
docs/Testing/KeystoneKnownReds.md until the fix: publish the counters before
the answer, or make the test wait for the counter instead of reading it once,
whichever the owner rules after measuring the order.
