---
id: 2026-12-22-a-write-that-reports-an-error-removes-the-saved-text
date: 2026-12-22
gap: COVERAGE
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  When a disk reports an error for an exchange of two files that it made all the same, the new file sync removes the text that a person had saved.
---

## Bug

Found in a review of the disk code, before the new file sync landed. Network
disks can do a rename and still report an error.

Rules of the new file sync that it broke (holon-work #1987): R2 (a replacement is one step, and Holon looks at what it replaced).

## Root cause

Holon writes a page by an exchange: its new text stands in a second file, the
slot, and the two files change places. After an error, `unmoved`
(`crates/holon-file-sync-ports/src/disk.rs`) removed the slot without a look, because it should hold
Holon's own text. When the exchange was made, the slot holds the text of the
person.

## Missing piece

- Could a test generate it? No. The disk of the tests did nothing when it reported an error.
- Would an invariant have flagged it? Yes. Each word that a person typed must stand in the store, in a file, or in a copy that a notice names.

## Model

A hand-over bug between Holon and the disk. The specs name `change` in `disk.rs`,
which calls `unmoved`, but no `Models:` line names `unmoved`. Candidate:
`FileSlot.tla` with an exchange that is made and reports an error.

## Remedy

- Done: after an error Holon looks at the slot. Only its own text, unchanged, is
  removed; else the end of the write counts as not known.
- Found now by `a_move_with_an_error_loses_no_text`
  (`crates/holon-file-sync-ports/tests/the_disk_port.rs`), which draws the error and if the move was made.
