---
id: 2026-12-22-advice-order-change-does-not-reach-the-weaver
date: 2026-12-22
gap: COVERAGE
secondary: ENVIRONMENT
model: UNMODELLED
status: FIXED
summary: >-
  A change that only alters the order of the lessons, a shared tag or a newer
  edit time, does not reach the shown advice until another change comes.
---

## Bug
- Found by an agent that measured the advice watch on the real engine (holon-work #1186)
- A tag that moves a lesson above another one leaves the old order on the screen. With the limit `k` the user sees the wrong lesson

## Root cause
- The weaver reads the advice in the order of `shared_tag_count` and `updated_at`
- `advice_watch_sql` (`crates/holon-frontend/src/advice_weaver.rs`) did not select these two columns, and a watch reports a row only when a selected column changes

## Missing piece
- Can the keystone reach the state? Yes, but its settle calls `refresh_advice_sidecar` after each step, which hides a weaver that did not wake
- Would an invariant go red? Not behind that settle
- Model: no spec names the weaver. A spec does not pay off: the fault is a missing column, not an order of events

## Remedy
- The watch selects both columns
- `advice_weaver::tests::session`: the test store sends a batch only for a change in a selected column, and draws the changes `Score` (a new score) and `Touch` (`updated_at` only). Both are red before the repair and green after it, each one also as a fixed case
- Cost: an edit of a matching lesson that changes only `updated_at` now causes one compute
