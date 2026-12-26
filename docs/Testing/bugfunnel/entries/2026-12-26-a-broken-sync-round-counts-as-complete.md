---
id: 2026-12-26-a-broken-sync-round-counts-as-complete
date: 2026-12-26
gap: ORACLE
secondary: null
model: CONFORMANCE
spec: docs/Testing/ModelChecking/PairedSync.tla
status: FIXED
summary: >-
  A device that dialed a sync round took the round as complete when the other
  device dropped it before it had imported the edits.
---

## Bug
Seen once in the cut rounds of `offline_edit_trim_pbt` (#1709), then forced.
No user report. The answering device leaves the round before its import, for
example because it refuses the data. The dialer still gets `Ok`, so it marks
its edits as synced. They stay away from the peer until the next edit or start
makes a new round. The code before #1709 does the same.

## Root cause
`sync_on_connection_initiator` in `crates/holon-loro/src/iroh_sync_adapter.rs`
takes the end of the peer's stream as "the peer has everything". The QUIC
library also ends a stream that is only dropped (`Drop for SendStream` of noq
calls `finish`), so an error or an aborted task looked like a complete round.

## Missing piece
- ORACLE litmus: the tests drop rounds, but none asked what the other side
  took the round for.
- Model: `RoundOk` of `PairedSync.tla` needs `Serve`, which imports. The code
  did not.

## Remedy
`RoundSend` resets the stream of a round that did not come to its `finish`.
`offline_edit_trim_pbt` drops a round at each step on each side, in fixed and
in drawn cases, and the other side must get an error. The keystone has one
device and cannot reach this.
