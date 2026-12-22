---
id: 2026-12-22-a-manual-fire-accepts-the-id-of-a-future-automatic-firing
date: 2026-12-22
gap: ORACLE
secondary: null
model: none
status: FIXED
summary: >-
  The workflow executor accepted a manual fire under a minted occurrence id. An automatic firing that later got the same
  number overwrote the entry of the manual one without an error.
---

## Bug
Found by reading the code for the memory card of the executor (holon-space/holon-work#1862), not by a test. No production
caller passes a minted id, so no user saw it.

## Root cause
`Executor::fire` took any `OccurrenceId`. It checked for a duplicate only against the ids of the past, and the start of an
automatic firing inserted its new number without a check.

## Missing piece
`caller_inputs.rs` and `caller_inputs_wide.rs` drew minted and work ids for `fire`, but no property said that such a fire is
refused, or that two firings never share an id.

## Remedy
`fire` takes a `CallerId`, so a minted or work id cannot be passed: the illegal call does not compile. The two property
tests now fire the text of such an id as a caller id.
