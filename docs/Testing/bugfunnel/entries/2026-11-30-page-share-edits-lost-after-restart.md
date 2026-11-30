---
id: 2026-11-30-page-share-edits-lost-after-restart
date: 2026-11-30
gap: COVERAGE
secondary: ORACLE
model: SPEC-COVERAGE
spec: docs/Testing/ModelChecking/ShareBootWriteback.tla
status: FIXED
summary: >-
  After a restart over a store that holds a whole-page share, edits under the
  share reach the store but never its org file, and no condition says so.
---

## Bug
- The #1623 boot PBT found it: `boot_suite::share_mount_boot_writeback`, both
  page-share static cases fail with "Dk0.org (shared) differs from the store's
  render" (lane-1623 job c1623.nextest.20261130T182046Z).
- The disk keeps the text from before the restart; the store renders the edit.
- Without a restart the same edit reaches the file (job
  c1623.experiment.20261130T181710Z, exit 0). A block share is not affected.
- Card #1625, from lane #1623.

## Root cause
- The boot scan does not ingest a registered mount file (Model.md invariant
  11): `ingest_file` calls `skip_registered_mount`
  (`crates/holon-filesystem/src/file_sync_controller.rs`), which keeps only an
  echo record (`mount_skipped`) and no `last_projection` entry.
- For a page share the page's own id is the registered mount
  (`LoroShareBackend::is_registered_mount`, the `ShareKind::Page { root }`
  arm), so the page's file is skipped at every boot.
- For a block share the container file "Shared tree (<id>).org" names the
  mount. It exists at scan time from the 2nd boot on, so it is skipped from
  then on (lane-1623 trace c1623.probe.20261201T000822Z).
- So after a restart the page document has no `Base` in the write-back net.
  Without a restart it keeps the `Base` of its ingest before the share.
- The Loro side is not the cause: `share_subtree` and `rehydrate_shared_trees`
  do the same per-share setup.

## Missing piece
- Coverage: the keystone cannot draw a page share and then a restart.
  - Litmus (coverage): `SharePage` needs `SutTwoInstance`, the two-instance
    alphabet has no `Reboot`, and `Reboot` is off by default. Card #1629.
  - Litmus (oracle): `inv-org-render-fixed-point` would go red on that state.
- Oracle (secondary): `boot_suite/device_key_entry_boot.rs` shares pages,
  restarts and edits, but checked only that the edit reaches SQL.
- Model: `ShareBootWriteback.tla` modelled the stream and the rehydration but
  had no per-document "in the write-back net" variable, so no state showed a
  live stream that still does not write one document.

## Remedy
- Fixed: the registered-mount skip records the skipped text as the file's
  `Base` (`last_projection`), as an ingest records its text. Boot and the live
  file watch both reach the file through `skip_registered_mount`, so a mount
  document gets its `Base` through that one path. The skip stays.
- `catch_up_ingest` no longer reads an ABSENT `Base` as a deleted file when the
  file is on disk: it raises a write-back stall condition that names the
  document and the file.
- `a_registered_mount_file_takes_edits_after_boot` (holon-orgmode) boots over a
  registered page mount and edits it; it covers the receiver too, whose page is
  a registered mount as well (`a_page_share_registers_the_page_as_a_mount_on_both_devices`).
- `device_key_entry_boot.rs` compares the org files with the store render after
  each edit.
- `ShareBootWriteback.tla`: `BootScan`, `Share`, `Edit`, `Write` and the
  property `EditsUnderMountReachDisk`; TLC finds the trace on
  `ShareBootWriteback_base_today_fails` and none on
  `ShareBootWriteback_base_fixed_holds`.
