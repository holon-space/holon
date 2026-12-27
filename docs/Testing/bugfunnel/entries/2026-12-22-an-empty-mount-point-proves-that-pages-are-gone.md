---
id: 2026-12-22-an-empty-mount-point-proves-that-pages-are-gone
date: 2026-12-22
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  When the drive of the vault is not mounted and its empty folder stays, the new file sync reads each file as deleted, so each page can be deleted in Holon.
---

## Bug

Found in a review of the disk code, before the new file sync landed. The folder
of the vault is there and it can be listed, but it is only the mount point of a
drive that is away.

Rules of the new file sync that it broke (holon-work #1987): R12 ("absent" is a proven fact).

## Root cause

The proof that a file is gone (`gone_proof` in `crates/holon-file-sync-ports/src/disk.rs`) asked only for
a folder that is present and does not list the file. An empty mount point gives
this answer for each file.

## Missing piece

- Could a test generate it? No. The tests removed files and folders, but never the drive below them.
- Would an invariant have flagged it? Yes. "A page goes only when a person deleted it or its file" is red for it.

## Model

Not a bug of the order of events: each look at the empty folder gives the wrong answer.

## Remedy

- Done: a folder counts as the vault only when it holds the hidden folder .holon. Without it
  nothing is gone, no listing is a proof, and nothing makes this folder again.
- Found now by `a_vault_without_its_mark_proves_nothing_gone`
  (`crates/holon-file-sync-ports/tests/the_disk_port.rs`), which draws the empty mount point.
