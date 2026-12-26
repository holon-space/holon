---
id: 2026-12-26-an-answering-device-names-edits-its-delta-lacks
date: 2026-12-26
gap: ENVIRONMENT
secondary: null
model: CONFORMANCE
spec: docs/Testing/ModelChecking/PairedSync.tla
status: FIXED
summary: >-
  A device that answers a sync round could name edits in its hello that its
  delta lacks; the peer then trimmed below them and could never take them.
---

## Bug
Found by reading the history trim of #1709, then forced in a test. No user
report. A device types offline and answers a round. Between its delta and its
hello it imports a newer edit of the peer. The peer counts the device as
holding that edit, trims there, and the next round panics in Loro
(`pending_changes.rs`), because the device's own edit builds on the trimmed
version.

## Root cause
`sync_doc_handle_connection` in `crates/holon-loro/src/iroh_sync_adapter.rs`
exported its delta first and made its hello after it. An edit or an import
between the two is in the hello only. `PeerVersions::record` relies on the
opposite: each entry is history that the receiver holds after the round.

## Missing piece
- COVERAGE litmus: `trim_keeps_history_peers_need_pbt` draws edits, rounds and
  trims, but its exchange takes hello and delta in one step.
- ORACLE litmus: its text oracle would have gone red.
- Model: `Serve` of `PairedSync.tla` takes document and version in one step and
  never says more than it sends. The code did.

## Remedy
The hello is made before the delta. `offline_edit_trim_pbt` runs the real
round over loopback with a hold between the two steps, in fixed and in drawn
cases; with the old order it is red. The keystone has one device and cannot
reach this.
