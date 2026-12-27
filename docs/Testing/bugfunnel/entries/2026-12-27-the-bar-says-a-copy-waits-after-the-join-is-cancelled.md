---
id: 2026-12-27-the-bar-says-a-copy-waits-after-the-join-is-cancelled
date: 2026-12-27
gap: ORACLE
secondary: COVERAGE
model: none
status: FIXED
summary: >-
  After "Cancel the join" the notice in the bar still said that the copy of the
  other device is here and that Holon finishes the join at the next start.
---

## Bug

A device joined another one, the copy came, and the person pressed "Cancel the
join" in Settings. The line in Settings went away. The notice in the bar stayed
until the person closed it or closed Holon, and its text was wrong. Found on a
phone before the change landed (lane #1182). The desktop runs the same code.

## Root cause

Two places hold the notice. The line in Settings follows the disk
(`look_for_ready_copy`, `frontends/gpui/src/pairing_ui.rs`). The notice in the
bar was pushed once, at the end of the join, and nothing took it back.

The same push had a second fault: it did not ask the disk. When a cancel was
faster than the news that the copy is ready, the notice came after the cancel.

## Missing piece

- "Is there a transition sequence that reaches this state?" For the first fault,
  only in the drawn steps of `a_ready_copy_is_shown_until_it_is_cancelled`: its
  fixed `Cancel` ran in a window that opened after the copy came, so that bar
  never held the notice. For the second, no: each step waited until the window
  had heard of the copy.
- "If a case had hit this state, would an invariant have gone red?" No. The test
  looked only at the line of the section, not at the other painted elements.
- Litmus for an order bug: the first fault needs no special order. The second
  does, but between one push and one read of the disk in one window; no spec
  models a notice, so `model: none`.

## Remedy

`look_for_ready_copy` takes the notice in the bar back when no copy waits, and
the end of a join tells of a copy only when one waits. The window test now looks
at every painted element after each step, cancels in the same window that joined,
and draws a cancel that is faster than the news of the copy.

An agent can cancel the join too. The window does not hear of that at once: the
line and the notice go when Settings opens the next time.
