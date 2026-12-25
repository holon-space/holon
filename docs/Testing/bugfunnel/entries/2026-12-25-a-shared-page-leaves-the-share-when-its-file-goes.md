---
id: 2026-12-25-a-shared-page-leaves-the-share-when-its-file-goes
date: 2026-12-25
gap: COVERAGE
secondary: null
model: UNMODELLED  # spec: holon-work#2408
status: FIXED
summary: >-
  When the file of a shared page or of a shared block goes on one device, that
  device leaves the share, and lines of the page can go.
---

## Bug

Found by an agent with a script that drives a whole Holon (holon-work #2408).

A file that goes takes lines from a shared page, and this device is out of the
share, without a notice on the device of the recipient of a shared block. A
file that comes back does not bring the share back.

## Root cause

`on_file_deleted_unsettled`
(`crates/holon-filesystem/src/file_sync_controller.rs`) treated the file of a
shared page as every other file: a page without its file is deleted. For a
shared page this deletes shared content, which only an act in Holon may do.

Two more places forgot a missing file that is shared:

- The scan at a start deleted the `file` row of a missing file
  (`crates/holon-app/src/turso_seams.rs`). The row holds the base, so a file
  that came back later undid the edits made meanwhile.
- The pass over all files (`re_render_all_tracked`) skipped a missing file, and
  forgot an edit that was still to be written, or a page that had left Holon.

## Missing piece

- Could a test generate it? No. The property test of a file that comes back
  drew no shared page, and no test with two devices took a file away.
- Would an invariant have flagged it? Yes. "Each line of the share is on both
  devices" is red for it.

## Model

`ShareFileBase.tla` says "Not modelled: deletes and moves". The hand-over is
between the deletion of the lines and the end of the share, with a sync between
them. The repair takes the hand-over away: a file that goes writes nothing into
the shared document. The test of two devices forces that order
(`*_goes_with_a_sync_inside`).

## Remedy

- Done: the page and the share stay, the notice `shared-page-file-gone` says
  that this device has no file for the page, and Holon does not write the file
  again.
- Done: a file that is back is compared with its old base, and gets the edits
  made meanwhile.
- Done: `crates/holon-orgmode/tests/a_returned_file_keeps_its_lines.rs` draws
  shared pages, shared blocks and pages with a share below.
- Done:
  `crates/holon-app/tests/shared_page_file_goes_on_one_of_two_devices.rs` runs
  two devices with real files and the real sync.
