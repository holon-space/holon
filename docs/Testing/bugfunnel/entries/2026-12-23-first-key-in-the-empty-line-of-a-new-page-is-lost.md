---
id: 2026-12-23-first-key-in-the-empty-line-of-a-new-page-is-lost
date: 2026-12-23
gap: ENVIRONMENT
secondary: null
model: SPEC-COVERAGE
spec: docs/Testing/ModelChecking/Keystroke.tla
status: OPEN
summary: >-
  The first key typed into the empty line of a new page is sometimes consumed
  by no handler, so it is lost.
---

## Bug
`holon-gpui::main breadcrumb_resolves_from_view_root_windowed::the_bar_follows_the_caret_onto_a_block_created_in_the_same_gesture`
fails at `frontends/gpui/tests/breadcrumb_resolves_from_view_root_windowed.rs:1009`
with `GPUI keystroke not consumed: keystroke="x" modifiers=[]`. Main shows an
empty block, the caret is on its creation slot, and the first key does nothing.
Found by the windowed step of a landing gate, not by a person. Card: #2169.

- Runs on a busy Mac: 3 of 28 red (gate845 build), 3 of 14 (lane-1598 build),
  10 of 32 (gate1189 build).
- 20 alternating pairs, gate845 against gate1189: 2 against 4 red, p = 0.66. No
  build is shown to be worse.

Evidence: `docs/Testing/known-red-evidence/windowed-empty-page-slot-first-key-not-consumed/red-excerpt.log.zst`:24, :30, :35
and `pairs.txt` in the same folder.

## Root cause
Not measured. What the code shows: the test checks that the engine caret is on
the slot, then sends one key. `SimUserDriver::send_raw_keystroke`
(`frontends/gpui/tests/pbt_harness/sim_windowed_replay.rs:873`) fails because
GPUI reports the key as not handled.

Hypothesis: the engine caret is on the slot before the window has an editor
there that takes keys. In the logged reds `[GPUI] pre-warm timeout` comes before
the panic; the log does not show the output of the green runs, so this is no
proven link. #1215 measured a slot that never paints after a quick-open jump
and may have the same cause.

## Missing piece
- Litmus COVERAGE: the interaction can be generated; the test makes it in each
  run.
- Litmus ENVIRONMENT: only the timing of a real window under load reaches the
  failing order. The headless keystone has no window that can be late.
- Not FALSE-ALARM: the cause is not known, and a user can type as early as the
  test does.
- Model: `Keystroke.tla` enables `Type` only while `mounted` is true, so a key
  that comes before the editor is there is not a step of the spec.

## Remedy
Open, owned by #2169. Registered as known red
`windowed-empty-page-slot-first-key-not-consumed` in
docs/Testing/KeystoneKnownReds.md until the fix.

- Find what is not ready when the key comes, and force that order with a hold.
- Let the key wait for the line or go into it; never drop it.
- Add the step "a key comes while no editor is mounted" to `Keystroke.tla`; the
  design before the fix must violate a property there.
