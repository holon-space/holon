---
id: 2026-12-22-an-expired-deletion-the-app-still-lists-stops-every-list-sync
date: 2026-12-22
gap: ENVIRONMENT
secondary: null
model: none
status: FIXED
summary: >-
  When Holon cannot tell the app about a deleted shopping item for more than 7
  days and the app still lists it, every later list sync fails, and the changes
  of all later items of the round are lost.
---

## Bug
Found by a code audit of the list reconciler (issues #1331 and #1332). Not seen
in a user's list.

## Root cause
- `RemoteListReconciler::reconcile` (`crates/holon-connections/src/reconcile.rs`)
  answered an expired tombstone that the peer still lists with one
  `LocalIntent::Insert` under the id of the tombstoned row.
- That intent is the operation `create`. `recognize_create`
  (`crates/holon/src/core/sql_operation_provider.rs`) refuses a create on an id
  that the table holds when the request has no `content`: "that id is ALREADY
  HELD". A shopping item has no `content` column, so the refusal was certain.
- The dispatcher runs the follow-ups of an operation in order and stops at the
  first failure, so the later items of the round were not written. The next
  round met the same tombstone and failed at the same place.

## Missing piece
- Can the generator reach it? Yes: `placement()` in
  `remote_list_reconcile_pbt.rs` draws an expired tombstone with the row on both
  sides.
- Would an invariant have gone red? Not in that environment: the test mirror
  (`apply_local_intents`, and a copy of it in the test file) wrote an `Insert`
  over a row that exists. The store refuses it.
- The keystone cannot reach it: its remote-list round runs on a fixed clock
  (`FixedRoundClock` in `remote_list_sut.rs`), so no tombstone expires there.

## Remedy
- The reconciler removes the expired row (`ReapTombstone`) directly before the
  `Insert`. A stop between the two leaves no row, and the next round adds it.
- `apply_local_intents` refuses an `Insert` on an id the mirror holds. The copy
  in the test file is gone.

Tests:
- `remote_list_reconcile_pbt.rs`
  `a_round_converges_against_an_unchanged_snapshot`, `the_fixed_deletions_settle`
  and `an_expired_deletion_the_peer_still_lists_comes_back`, red before the
  change through the stricter mirror.
- `shopping_authoring_door_e2e.rs`
  `an_expired_deletion_the_peer_still_lists_comes_back_and_the_next_round_is_quiet`,
  red before the change with "ALREADY HELD" from the real store.
