---
id: 2026-12-12-outside-edit-of-a-shared-page-file-is-overwritten
date: 2026-12-12
gap: COVERAGE
secondary: ORACLE
model: SPEC-COVERAGE
spec: docs/Testing/ModelChecking/ShareBootWriteback.tla
status: FIXED
summary: >-
  An edit of a shared page's org file made outside Holon was skipped with only
  a log warning, and the next Holon write of the file deleted it; the write
  also lost a save made between its compare and its rename.
---

## Bug
- A user edits the org file of a shared page in an editor. The file-sync
  controller skips the ingest of a registered mount file and logs a warning.
  The edit never reaches the shared document or a peer, and the next Holon
  write renders the shared document over it. No condition shows.
- The same loss on the boot path: an edit made while Holon was closed became
  the in-memory Base at boot and was never read in.
- F1: the mount-file write compared the file with Holon's last write, then
  renamed a temp file over it. A save between the compare and the rename was
  written over.
- Found by code reading in the concept round of card #1634 (the skip, the boot
  path); F1 was found by the TLA+ spike of that round.

## Root cause
- The skip was the design: Model.md invariant 11 called the file of a shared
  subtree a sink that is never read in, and `ingest_file` called
  `skip_registered_mount` (`crates/holon-filesystem/src/file_sync_controller.rs`).
- The write path used `replace_via_temp` (`crates/holon-filesystem/src/fs_port.rs`),
  two steps with a window between them.

## Missing piece
- Coverage: the keystone cannot draw an outside edit of a shared page file.
  - Litmus (coverage): `SharePage` runs only in the two-instance alphabet,
    which has no outside file edit; no case reaches the state.
  - Litmus (oracle): no invariant would go red, because the skip was the
    documented behaviour: no oracle required that an outside edit of a mount
    file reaches the store.
- Model: `ShareBootWriteback.tla` anchors `ingest_file` and modelled the skip
  as the intended design of Model.md invariant 11. It had no user edit of the
  file and no write window, so TLC could not reach a state where a write goes
  over an unread edit (SPEC-COVERAGE: missing actions).

## Remedy
- Fixed in card #1634 (ruling SINK1634 = c, ADR 0037): the file of a writable
  shared page keeps a persisted Base in `<vault>/.holon/bases/`, its outside
  edits are ingested as Base vs disk through the normal operation path, the
  write is a swap (`swap_via_temp`) with a swap back when the user saved in
  between, and a hold happens only at boot without a Base or for a foreign id.
- New spec `docs/Testing/ModelChecking/ShareFileBase.tla` with the actions
  `UserEdit`, `Compare`/`Rename`, `SwapWrite` and `SwapBack`, and the user-level
  properties `NoUserEditLost`, `NoOwnWriteIngested`, `NoIngestWithoutBase` and
  `HoldOnlyAtBoot`. `run.py` replays the designs before the fix:
  `ShareFileBase_compare_fails` violates `NoUserEditLost` (F1), and
  `ShareFileBase_hold_fails` violates `HoldOnlyAtBoot` (a runtime save held).
- Pinned by the crate-local harness
  `crates/holon-orgmode/tests/a_registered_mount_file_takes_edits_after_boot.rs`,
  which draws outside edits at run time and at boot. The keystone pin is a
  Done line of card #1634.
- Model.md invariant 11 now states the built rules.
