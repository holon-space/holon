---
id: 2026-12-22-advice-change-lost-while-the-weaver-starts
date: 2026-12-22
gap: ENVIRONMENT
secondary: COVERAGE
model: UNMODELLED
status: FIXED
summary: >-
  A lesson that the user dismisses while the advice weaver starts, or while it
  changes to a new rule, stays on the screen until the next change.
---

## Bug
- Found by reading the code (holon-work #1186)
- A dismissal, a new lesson or a new rule that came between the first compute and the first batch of a watch did not reach the shown advice

## Root cause
- `run_session_weaver` (`crates/holon-frontend/src/advice_weaver.rs`) computed the advice first and opened its two watches after it
- The weaver discards the first batch of each watch, because it is the snapshot at the open of the watch
- A change between the compute and that snapshot was in the discarded batch, and no later batch repeats it
- An ended watch had a second fault in the same loop: the weaver read the end as a change and computed without a pause

## Missing piece
- Can the keystone reach the state? Yes, but its settle calls `refresh_advice_sidecar` after each step, which computes the advice again and hides a weaver that missed a change
- Would an invariant go red? Not behind that settle
- No test drove the weaver itself
- Model: no spec names the weaver. A spec does not pay off: it is one task with one order and no second actor, and the property test below draws a change before each engine call

## Remedy
- The weaver opens both watches, then computes, then waits
- An ended data watch waits for the next rule change; an ended rule watch ends the weaver. Each logs one warning
- `advice_weaver::tests::session`: a property test that draws the changes, their place before any engine call, and one failure. The dismissal before the data snapshot is a fixed case, red before the repair
- Not covered: the order inside the real engine; the test uses a double for it
