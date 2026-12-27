---
id: 2026-12-23-a-change-goes-into-a-share-that-just-ended
date: 2026-12-23
gap: COVERAGE
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  When a shared page leaves this device between the look and the write, the new file sync reports the text as saved and then removes the file that held it.
---

## Bug

Found in a review of the store code, before the new file sync landed, and shown by
a small program.

1. Holon reads a shared page and decides to take a changed file in.
2. The place of the shared page is deleted on another device.
3. Holon writes the change.

The write is reported as done. The next look finds no such page, so its file is
removed. The typed text goes without a notice.

Rules of the new file sync that it broke (holon-work #1987): R1 (the check and the act are one step).

## Root cause

The write (`crates/holon-file-sync-ports/src/loro_store/mod.rs`) read only the document of the share.
Nobody asked if a page still shows this share.

## Missing piece

- Could a test generate it? No. No test deleted the place of a shared page between a look and a write.
- Would an invariant have flagged it? Yes. Each word that a person typed must stand in the store, in a file, or in a copy that a notice names.

## Model

An order bug between two devices. No `Models:` line names the write into a share.
A spec does not pay off: the check and the write are now under one lock.

## Remedy

- Done: the write asks for the place of the share before and after the change. A
  share without a place gives "look again", never "done".
- Found now by `a_write_into_a_share_that_goes_is_never_done`
  (`crates/holon-file-sync-ports/tests/loro_store/a_line_moves_between_two_documents.rs`).
