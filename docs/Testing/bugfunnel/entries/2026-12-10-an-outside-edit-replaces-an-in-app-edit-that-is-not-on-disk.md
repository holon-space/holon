---
id: 2026-12-10-an-outside-edit-replaces-an-in-app-edit-that-is-not-on-disk
date: 2026-12-10
gap: COVERAGE
secondary: ORACLE
model: CONFORMANCE
spec: docs/Testing/ModelChecking/ShareFileBase.tla
status: FIXED
summary: >-
  With the Loro store, an outside save of an org file overwrote a change made
  in Holon to the same block that was not on disk yet, without a message.
---

## Bug
Found by a code audit of the ingest, then shown by a keystone static example.
Type into a block in Holon, and save another line of the same block in an
editor before Holon writes the file. The typed text is gone, and no condition
names it.

Three more losses have the same cause, the first two in both store modes:
- A task state, property, tag or move made in Holon is undone when the file
  changes another field of the block.
- An outside delete of a block removes a change that Holon made in it or below
  it.
- Text whose formatting one side changed loses the change of the other side.

## Root cause
- `ingest_file` (crates/holon-filesystem/src/file_sync_controller.rs) merged
  the text three-way (Base, file, store) only for the SqlOnly store. The
  comment there said that with Loro "the live CRDT already merges". It does
  not: the ingest gave the file's text to `update_text_field`, which makes the
  CRDT text equal to it and so deletes what the file does not hold.
- All other fields of a block that differs from the Base were taken from the
  file as a whole, also the fields that the file had not changed.

## Missing piece
- Litmus COVERAGE: "Is there a transition sequence that reaches this state?"
  No. `ExternalLineEdit` took only blocks of one line, so an outside edit of
  one line and an in-app edit of another line of one block never met, and no
  transition drew a property, a tag, formatting or a delete against a change
  that is not on disk.
- Litmus ORACLE: "Would an invariant have gone red?" For the text, yes: the
  model keeps both lines. For the conformance test of shared pages, no: it
  accepted the loss of Holon's edit as long as a condition was shown.
- Model: `Ingest` of the spec puts the difference between Base and file on the
  document, so the spec forbade the step that the code made. No conformance
  run drew an edit of Holon that was not on disk before an outside edit.

## Remedy
- One merge rule for both stores, per field: the file's change against the Base
  is put on what the store holds. Where both changed one field differently,
  Holon's value stays, a condition names the field and the file's value, and a
  conflict copy keeps the whole file. A block that the file deleted stays if
  Holon changed it or a block below it, and a condition names it.
- With Loro, the text is read, merged and written under one hold of the
  document's write lock.
- `outside_edit_keeps_unsaved_edit`
  (crates/holon-integration-tests/tests/org_suite/) draws both stores, with and
  without a restart, each field, formatting, moves, deletes and a peer's edit.
  It also showed that an outside delete of a heading with children failed its
  first ingest with Loro, because the children were deleted after the heading;
  deletes now go deepest first.
- The keystone holds the static example
  `an-outside-edit-of-another-line-keeps-the-unsaved-in-app-edit`.
- The spec states `NoStoreEditLost`; `ShareFileBase_replace_fails` replays the
  ingest that replaces the text and violates it.
- Open: page title, page text and file-level properties are not merged this
  way.
