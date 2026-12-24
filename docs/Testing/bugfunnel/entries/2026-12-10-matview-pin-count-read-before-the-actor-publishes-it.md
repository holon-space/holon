---
id: 2026-12-10-matview-pin-count-read-before-the-actor-publishes-it
date: 2026-12-10
gap: ENVIRONMENT
secondary: null
model: none
status: FIXED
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

## Root cause
The actor answered the caller before it published the counters: a grant
or a pin on a live view, every caller behind a finished or failed `CREATE`, and
every caller that a reset ended. A caller that ran between the two read the old
numbers. The property below shows it without load.

## Missing piece
- Litmus ENVIRONMENT: the failing path runs in the test, but only load
  stretches the gap between the answer and the publish.
- No test read the counters in the moment of the answer.

## Remedy
The actor publishes the counters, then answers. `the_counters_show_a_command_as_soon_as_it_is_answered`
(`crates/holon-turso/tests/matview_lease_actor.rs`)
reads the counters inside the wake-up of each answer, so it needs no load. See
2026-08-23-matview-lease-actor-stats-read-races-the-actor.
