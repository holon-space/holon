---
id: 2026-12-26-the-idle-test-measures-the-file-port-of-the-old-sync
date: 2026-12-26
gap: ORACLE
secondary: ENVIRONMENT
model: none
status: FIXED
summary: >-
  The test "nothing happens at rest" counts calls at a file interface that the new file sync does not use, so it stays green whatever the new sync does at rest.
---

## Bug

Found by an agent that read the test before the new file sync landed. No work of
the product at rest is known: the fault is that nobody would have seen it.

Rules of the new file sync that it broke (holon-work #1987): none; it is the evidence for "no work at rest" that was missing.

## Root cause

- `row_10_nothing` (`crates/holon-integration-tests/tests/span_capture_suite/ordinary_uses.rs`) puts its meter around the interface `FileSystem`.
  The new sync works through `FilePort`, which takes no `FileSystem`.
- The interface to the store has no meter either.
- The test waits for seconds of real time. The slow listing of the folder comes
  only after minutes.

## Missing piece

- Could a test generate it? Yes. The test starts the app and lets it rest.
- Would an invariant have flagged it? No. The count was zero, because the meter was at the wrong place. The test did not ask that the meter had seen a call before the rest.

## Model

Not a bug of the order of events.

## Remedy

- Done: a meter at `FilePort` and at `StorePort`, and a clock that jumps to the
  next slow listing. The meter must have seen a listing and a view before the
  rest counts.
- Done: the tests in
  `crates/holon-integration-tests/tests/span_capture_suite/ordinary_uses/at_rest.rs`
  name each permitted call, with the store and with Loro:
  `rest_after_the_starts`, `rest_after_the_starts_on_an_old_vault`,
  `rest_with_recipes`, `rest_after_an_edit_in_holon`,
  `rest_after_an_edit_outside`, `rest_after_a_switch`,
  `rest_with_a_refused_file` and `rest_with_a_file_that_nobody_can_read`.
- `row_10_nothing` counts at the same two ports.
- Done: the length and the time of the last write of the database files, and of
  the Loro files where Loro is on, must not change over two periods of rest.
- Four planted faults are red in these tests: a file that is read again each
  5 seconds, a loop that wakes up again and again, and a record that is saved
  without a change, once with its base text and once without it. Both saved
  records show as a written database.
