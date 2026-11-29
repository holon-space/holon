---
id: 2026-11-29-geometry-changed-misses-a-frame-before-its-first-poll
date: 2026-11-29
gap: ORACLE
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  `GeometryProvider::changed` of the GPUI and TUI providers missed a frame
  committed between the call and the future's first poll, so a wait loop
  that checked its predicate in between slept to its timeout cap.
---

## Bug
Found by code audit while moving the windowed test waits onto event waits
(the frame-wake migration of the integration-test waits). The GPUI
`BoundsRegistry` and the TUI `TuiGeometry` returned
`Box::pin(async move { notify.notified().await })`: the `Notified` came into
being at the first poll, so a `notify_waiters` between the caller's
predicate check and its await was lost. Every caller hid it behind a short
`tokio::time::timeout` (the doc said "Callers must wrap in a timeout"), so a
lost frame showed only as a wait to the cap, never as a red test.

## Root cause
`frontends/gpui/src/geometry.rs` and `frontends/tui/src/geometry.rs`,
`impl GeometryProvider ... fn changed`: `Notify::notify_waiters` wakes only
the `Notified` futures that exist at the call; the async block made its
`Notified` lazily. Red run with the old bodies restored:
`target/1473/geometry-red.log` (minimal failing input `[wait, change]` in
both providers).

## Missing piece
No property of the wake source itself: the waits' tests asserted only that
the awaited state was reached, and the timeout caps turned a missed wake
into a slower pass.

## Litmus answers
- Coverage: the windowed PBTs generate frames during a driver wait; the
  interaction is generatable.
- Oracle: no invariant reads whether a wait woke on the frame or on its cap,
  so a case that hit it stayed green.
- Model: an order bug between a check and a wake; no `Models:` line names a
  geometry provider. A spec does not pay off: the contract is one rule of
  `tokio::sync::Notify` (make the future before the check), pinned by the
  property below.

## Remedy
`changed()` makes the future at the call (tokio's owned Notified); the trait
doc states the caller order (call `changed()`, check, await) and every
caller follows it. Missed-wake properties
`changed_wakes_on_every_install_after_the_call` (TUI) and
`changed_wakes_on_every_rotation_after_the_call` (GPUI) are red on the old
bodies and green on the fix (`target/1473/geometry-green.log`).
