---
id: 2026-11-29-loro-settle-wait-misses-a-late-clock-feed
date: 2026-11-29
gap: ORACLE
secondary: ENVIRONMENT
model: UNMODELLED
status: FIXED
summary: >-
  A shutdown's wait for the Loro projection slept until its 20 s budget
  when the views engine fed the commit clock after the projection's last
  watermark advance, and the shutdown still returned Ok.
---

## Bug
A verifier saw `crates/holon-app/tests/runtime_type_survives_restart.rs`
run about 20 s longer now and then at low load. A measurement of every
shutdown write-back wait found 2 of 880 waits that ended on the budget, both
in the Loro read-model stage, in about 1 run in 10.

## Root cause
The Loro stage of `writeback_settles` (`crates/holon-app/src/session.rs`)
woke only on the projection's `synced` watch, which changed on a watermark
advance. `LoroProjection::is_settled` also reads the commit clock's
outstanding stamps. The views engine feeds the clock on its own thread
(`crates/holon-views/src/engine.rs`, `feed_through` in the feed handler),
so a feed after the last advance cleared the last input without a wake. At
the deadline every input was settled (`is_settled()` true, watermarks equal
the heads, no pending facts, no outstanding stamps). `budget_spent` returns
Ok when only the read model is behind, so no test saw an error.

## Missing piece
No test asserted that the settle wait ends on its event: the end reason of
the wait was not observed, and a late clock feed was never injected.

## Remedy
`LoroProjection::wait_settled` wakes on the end of every pass and on every
commit-clock feed (`CommitClock::fed`); `writeback_settles` waits on it.
`loro_projection_settle::every_settle_input_change_wakes_a_parked_wait`
feeds a stamp after the last pass and fails when one poll of the parked wait
does not return. No TLA+ spec anchors the Loro settle stage; a spec does not pay off
for one wait whose inputs are listed in one predicate.
