---
id: 2026-12-26-a-large-store-cannot-pair-a-new-device
date: 2026-12-26
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  A store whose sync update is longer than 10 MiB cannot pair a new device, and
  a smaller one on a slow link fails after 30 seconds, again on each try.
---

## Bug
Found by a code audit of the sync framing, not by a test. The owner of a large
store offers a pair, the new device joins, and the join ends with "refusing to
send oversize frame". Each later try ends in the same way. On a slow link a
store below that size ends with a timeout, because the whole dial had 30 s.

## Root cause
- `crates/holon-loro/src/iroh_sync_adapter.rs` sent one update as one frame,
  and both sides refused a frame over 10 MiB.
- One limit of 30 s stood around connect and exchange together, in the pairing
  dial (`crates/holon-loro/src/device_pairing_op.rs`) and in the share dials
  (`crates/holon-loro/src/loro_share_backend.rs`). It counted the size of the
  copy, not the silence of the peer.
- The person got no condition for either end, only a log line for a share.

## Missing piece
No generator drew a store near the frame limit, and no test held a link slow:
each sync test moved a few blocks over loopback. A longer run of the same
generators cannot reach it. The oracle "both documents equal" exists and goes
red as soon as such a store is drawn. Litmus for an order bug: no order of the
same events makes it go away, so `model: none`.

## Remedy
- An update travels in parts, each part and each answer has its own limit, and
  the total has a limit with a typed error (`docs/Architecture/Sync.md`, "One
  exchange, its parts and its limits").
- `exchange_pbt.rs` draws update lengths around the part size and above the old
  limit, with a slow, a standing and a cut link.
- `production_pairing_replicates_a_store_longer_than_ten_mebibytes_over_iroh`
  runs such a store through the real pairing.
- A sync that stops raises the condition `SyncStopped` with its reason.
