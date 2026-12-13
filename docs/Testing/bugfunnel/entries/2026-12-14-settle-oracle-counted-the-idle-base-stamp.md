---
id: 2026-12-14-settle-oracle-counted-the-idle-base-stamp
date: 2026-12-14
gap: FALSE-ALARM
secondary: null
model: none
status: FIXED
summary: >-
  `inv-pair-settle-writes-nothing` counted the designed idle stamp of a merge
  base in the merge-base folder under .holon as a settle write, although the product writes it
  late on purpose and the settle must not wait for it.
---

## Bug
The two-instance PBT went red on `inv-pair-settle-writes-nothing`: "receiver:
4 vault write(s)" in `joining_a_received_page_away_is_refused_and_leaves_it_placed`,
and "owner: 2" as the shrunk case of `two_instance_composed_pbt`. The version
vectors did not change. Every counted write was the merge-base folder under .holon or a
base file in it. Found by the lane's final run (`target/1670/logs/pbt-final-settlewrite.log`).

## Root cause
No product defect. `FileSyncController::stamp_written_hashes`
(crates/holon-filesystem/src/file_sync_controller.rs:8964), called from the
`discovery_tick` arm (crates/holon-orgmode/src/di.rs:2326), writes the merge
base of each written file once, after a full idle tick. Each stamp is two
counted writes: `create_dir_all` and the base file
(crates/holon-filesystem/src/base_sidecar.rs `put`). The stamp is not progress,
so a settle correctly does not wait for it. The oracle counted every write on
the vault file system.

## Missing piece
The oracle had no rule for the idle stamp: it judged a write by count, not by
what it is.

## Remedy
The oracle judges each write with the pure function `judge_settle_writes`
(crates/holon-integration-tests/src/pbt/invariants/bodies/pair_settle_writes_nothing.rs).
A base write is accepted only if it is the base of an org file now on disk,
its bytes equal that file's bytes, and it is written once in the settle; a
folder write needs one accepted base write. Every other write stays red. The
PBT `the_settle_oracle_accepts_only_a_matching_base_stamp` goes red when any
of the four rules is deleted.
