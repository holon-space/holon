---
id: 2026-08-23-matview-lease-actor-stats-read-races-the-actor
date: 2026-08-23
gap: ENVIRONMENT
secondary: ORACLE
status: FIXED
summary: >-
  Under heavy machine load the matview_lease_actor tests read matview_stats()
  before the lease actor has recorded the grant, so a correct lease count is
  asserted as wrong.
---

## Bug

Two `holon-turso::matview_lease_actor` members failed during the
`repin-ecdbdae` lane (turso fork re-pin to `ecdbdae12b93`), each in a different
full-suite run, while the whole machine was thrashing behind a wedged sccache
server (suite wall time 9-18s instead of the usual ~5s):

* `only_the_last_release_reaps` — `crates/holon-turso/tests/matview_lease_actor.rs:106`,
  `assertion (stats.leased_views, stats.active_leases) == (1, 2)` failed with
  `left: (1, 1)`.
* `a_pin_outlives_a_whole_lease_cycle` — same suite, next run.

Found by agent exploration (a gate run in a re-pin lane), not by a product
test, so it is an escape by this ledger's definition. It is NOT attributable to
the re-pin — see Root cause.

## Root cause

The actor answered the caller before it published the counters: a grant
or a pin on a live view, every caller behind a finished or failed `CREATE`, and
every caller that a reset ended. A caller that ran between the two read the old
numbers. The product was wrong, not the
assertion: the answer says that the lease is counted.

A second place lost a count for longer: a release whose view could not be
dropped, because another held view reads it, did not publish at all, so the
released lease stayed in the counters until the next lease command.

The failure showed on neither turso pin once the machine was quiet (30 of 30
rounds green on each), so the re-pin was not the cause.

## Missing piece

The tests read the counters some time after the answer, so only CPU starvation
put the reader into the gap: ENVIRONMENT. Secondary ORACLE: no test compared
the counters with a model after each answer.

## Remedy

The actor publishes the counters, then answers, and publishes after every
release. `the_counters_show_a_command_as_soon_as_it_is_answered`
(`crates/holon-turso/tests/matview_lease_actor.rs`) draws
rounds of leases, pins, releases, resets and late base tables from several
callers, and compares the counters inside the wake-up of each answer with a
model.
