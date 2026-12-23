---
id: 2026-12-23-advice-watch-waits-for-ever-after-a-restart
date: 2026-12-23
gap: COVERAGE
secondary: ENVIRONMENT
model: UNMODELLED
status: FIXED
summary: >-
  After a restart with an unchanged advice rule, a new watch on the view of the
  rule can wait without an end, so the advice does not follow later edits.
---

## Bug
- Found by reading the code, then shown by a test on the real engine (holon-work #2149)
- The view of the rule is in the database file, but a new watch on it gets no answer

## Root cause
- A CREATE of a watch view waits until the database knows each name that the view reads
- The database learns a name from the CREATE of this session or from `mark_available`
- `reconcile_named_view` (`crates/holon-turso/src/matview_manager.rs`) skips the CREATE of an unchanged view and told nobody the name

## Missing piece
- Can the keystone reach the state? Only with a restart on the same database file and no watch view on the rule view left in it. No keystone step does this
- Would an invariant go red? Not behind the settle of the keystone, which computes the advice again after each step
- Model: `AdviceRuleWatch.tla` has a CREATE that waits for the rule view, but no restart. A spec does not pay off: the fault is a missing call, not an order of events

## Remedy
- `reconcile_named_view` marks an unchanged view as available, for each caller
- `advice_reconciler::tests::after_a_restart_an_unchanged_rule_view_can_be_watched` opens the same database file two times. Red without the call, green with it
- Fixed case, not drawn: the state has one form, a view that stands and a new session
