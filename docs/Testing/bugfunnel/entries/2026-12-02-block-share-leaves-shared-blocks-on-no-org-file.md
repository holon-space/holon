---
id: 2026-12-02-block-share-leaves-shared-blocks-on-no-org-file
date: 2026-12-02
gap: COVERAGE
model: SPEC-COVERAGE
spec: docs/Testing/ModelChecking/ShareBootWriteback.tla
status: FIXED
summary: >-
  After share_subtree of a block on the desktop, the page's org file keeps
  only its title and the shared blocks reach no org file at all; the store
  still holds them.
---

## Bug
Found by the Android iroh spike (holon-space/holon-work #1664, finding D2),
not by a test. The desktop peer shared the block `spike1664-root` (two
children) of page `spike1664`. Afterwards the page's org file held only
`#+TITLE`/`#+ID`, the vault held no other file with the shared blocks, and
SQL still showed all three rows (spike result:
https://github.com/holon-space/holon-work/issues/1664#issuecomment-7329615627).
Card #1667.

## Root cause
Two parts, measured on main 8a20e151.

- By design, a BLOCK share moves the shared subtree out of the page's file
  into a file of its own.
  - The share projects a container row `Shared tree (<stid>)` tagged `Page`
    under the page (crates/holon-loro/src/loro_share_backend.rs:1054-1100,
    called at :2242-2244) and hangs the shared root under it
    (`RootPlacement::Container`, :510-521).
  - The write-back reader stops at `Page`-tagged rows
    (crates/holon-app/src/turso_seams.rs:179-199), so the page's file loses
    the subtree and the container page renders to
    `<Page>/Shared tree (<stid>).org`.
  - A PAGE share keeps every block in the page's file (it only adds
    `:shared-tree-id:`).
  - Evidence: target/1667/probe-cause.log of lane-android-qol (temporary
    probe over `TestEnvironment`, removed after the run).
- In the desktop app the container page's file is never written.
  - The first write-back of the container document is SKIPPED by the fold
    gate: the holder lacks the shared root's new parent
    (`difference=block:spike1664-root@block:<mount>`, held 2, authority 3;
    crates/holon-filesystem/src/file_sync_controller.rs:9066-9075).
  - No later write of that document follows in the log, also not after the
    later edits under the share.
  - Evidence: target/1667/spike-desk-writeback-excerpt.log of
    lane-android-qol.
- The skip is the same in `TestEnvironment` when the shared block is the
  only child of its page (the spike's shape); phase 1's probe had siblings,
  which re-emit the root by accident.
  - The holder never gets the shared root: `home_by` emits a block only when
    `children_of(parent)` lists it (crates/holon-api/src/live_data/home_by.rs:545-590),
    and `children_of` reads Loro (crates/holon/src/core/sql_block_operations.rs:1188-1204),
    which answers the mount with the shared root's children
    (crates/holon-loro/src/loro_backend.rs:5217-5240). The container row
    exists only in SQL, which the fold gate compares against.
  - No later event of the root row re-emits it, and the authority resync
    needs 8 skips of the same difference (file_sync_controller.rs:658).
  - Evidence: target/1667/d2-app-vs-headless.md of lane-android-qol.

## Missing piece
- No keystone transition shares a block or a page on a single instance:
  `SharePage` needs `SutTwoInstance`, which only the two-instance PBT has.
- No test compares the sharer's org files with the blocks the store holds
  right after a live share. The boot test
  (crates/holon-integration-tests/tests/boot_suite/share_mount_boot_writeback.rs)
  reboots first, and its oracle compares the disk with the same write-back
  render, which cannot see blocks that the render leaves out.
- The headless `TestEnvironment` reproduces the bug; no test drew a block
  share of a block that is the only child of its page.
- Model: ShareBootWriteback.tla held the page as one version number
  (`store`, `disk`) and its `Share` changed neither store nor disk. A live
  share that moves blocks into another document, and a write that the fold
  gate skips, could not be expressed, so TLC could not reach the state.
  - The spec now models the container document, the holder fed by Loro's
    `children_of`, and the fold gate (`ShareShape`, `RootAlone`).
  - Config ShareBootWriteback_block_alone_fails violates
    `SharedSubtreeReachesDisk`; ShareBootWriteback_block_sibling_holds
    keeps it (the sibling re-emits the root by accident).
  - Evidence: target/1667/tlc-red.log of lane-android-qol.

## Remedy
Ruling SHAREFILE1667 = B (https://github.com/holon-space/holon-work/issues/1667#issuecomment-7334919691):
keep the dedicated container file `<Page>/Shared tree (<stid>).org` and fix
the lost write only. Oracle: after a block share settles, every block of the
vault is in exactly one org file, and the container file holds the full
shared subtree.

## Edits under the mount before the first restart (#1633)
- Card #1633 reported the same skip for a content edit under the mount with
  no restart (`held=1 authority=2`), on a tree before the #1667 fix.
- Same cause class: the holder lacked the shared root's new parent. Fixed by
  #1667 (6ba42224c14a, the fold reads a share mount's children from the rows).
- The #1667 live-share property in
  crates/holon-integration-tests/tests/boot_suite/share_mount_boot_writeback.rs
  now holds the #1633 shape as a static example: the shared block is its
  page's only child, its child gets one content edit, no restart. A second
  static example makes the edit before the first settle, so it races the
  container's first write; the generator draws both timings.
- The live edit's text must also be a line of an org file, so an oracle that
  compares disk with a render that both leave the edit out cannot pass.
- At the share the gate still skips the container document's first render
  once (`held=0`); the re-render writes it before `settle()` returns, with no
  authority resync.
