---
id: 2026-10-28-a-deleted-org-file-comes-back-from-a-stale-page-mirror
date: 2026-10-28
gap: ENVIRONMENT
secondary: COVERAGE
model: UNMODELLED
status: FIXED
summary: >-
  An org file the user deleted outside Holon can come back: a late block change of its page reaches the write-back while the page mirror still lists the page, so the write-back finds the old path and writes the file again.
---

## Bug
The hand-authored keystone case `deletion-undone-stands-when-a-copy-file-is-deleted-sqlonly-arm` goes red under load at `crates/holon-integration-tests/src/pbt/frontend_slice/components.rs:6067`: `gamma.org exists again after its blocks vanished`. On base b213f46d1edf, alone, 2 of 96 runs at 24 parallel runs (1-min load 59-66), 0 of 40 at 8 parallel runs (load ~50). In both red runs the write-back logs `Wrote …/gamma.org` for `block:ref-doc-2` about 20 ms after `on_file_deleted` cascade-deleted that page. Green runs never write gamma.org after the deletion.

Rules of the new file sync that it broke (holon-work #1987): R9 (a page and its lines come from one look into the store).
The old write-back broke it: it took the page from its mirror, and the store did not have this page any more.

## Root cause
- `FileSyncController::on_file_deleted` (crates/holon-filesystem/src/file_sync_controller.rs:2262) removes the page from the store and forgets the file state (`forget_file_state`, :3154, sets the net's ON_DISK to ABSENT).
- A block change of that page that arrives afterwards runs `on_block_changed_memoized` (:8458). It finds the path with `doc_id_to_path(…, WriteOwnFile)` (:8505), which asks `DocumentManager::name_chain` → `get_by_id`.
- The production `LiveDocumentManager::get_by_id` (crates/holon-app/src/turso_seams.rs:807) answers from its `live` mirror. Only the matview CDC stream removes a deleted page from that mirror, and it runs apart from the block-change stream. So the mirror still has the page and gives `gamma.org`.
- `catch_up_write` (crates/holon-filesystem/src/file_sync_controller/writeback.rs:328) sees disk ABSENT equal to the net's ABSENT and writes the file again.

## Missing piece
Litmus ENVIRONMENT: the keystone runs this path, but the two CDC streams reorder only under scheduler pressure, so the keystone is red in a few percent of loaded runs. Litmus COVERAGE (secondary): no test let a block change of a deleted page arrive before the page mirror dropped the page. Pinned by crates/holon-orgmode/tests/deleted_page_is_not_rewritten_from_a_stale_page_mirror.rs (a stale `DocumentManager` and an empty store), red on the base.

## Model
The bug is about the order of two streams. No spec had the page mirror as a variable. A spec does not
pay off now: the new file sync has no second copy of the page list that can be late.

## Remedy
- Done in lane #1987: the new file sync (`crates/holon-file-sync`) replaces the write-back that is
  described above. The old file sync controller, its write-back module and the pin test in
  `crates/holon-orgmode/tests` are gone.
- A change of the store gives the new sync only the ids of the pages. It reads the page from the
  store itself (`block_raw`, or the Loro document) before it writes, never from the page mirror. A
  page that the store has deleted gets no file.
- Found now by two tests in `crates/holon-app/tests`, with the real app loop, over SQL and over Loro
  (green in run u6778):
  - `page_and_file_both_go` (`file_sync_loop/page_and_file_both_go.rs`): the page and its file go in
    four forced orders. The change of the deleted page is handled when the file is already gone. The
    file stays away, also after a later edit of another page. This late change is the deletion of
    the page, not an edit of one of its lines; the sync gets the same event for both.
  - `a_deleted_file_is_asked_about_only_when_holon_held_more` (`file_sync_loop.rs`): the user deletes
    the file. Without an unwritten edit the page goes too. With an edit that Holon has not written
    yet, the page stays, a notice asks the user, and no file is written.
- The keystone step that deletes a document still checks that the file does not exist again
  (`delete_document` in `components.rs`).
- R9 is shown in part. With the planted fault `f14-the-page-and-its-lines-come-from-two-snapshots`
  the test `no_typed_word_is_lost_and_both_sides_agree_at_rest`
  (`crates/holon-file-sync/tests/world/property.rs`) was red in four fixed cases: the program stopped
  itself before it changed the store. This was run u8852, on a trial copy of an earlier commit with
  one more fault branch, not on the landed commit.
- The store side has its own test, `a_change_is_never_seen_in_half`
  (`crates/holon-file-sync-ports/tests/loro_store/a_change_is_never_seen_in_half.rs`): no reader sees
  a change of the store that is only half written.
