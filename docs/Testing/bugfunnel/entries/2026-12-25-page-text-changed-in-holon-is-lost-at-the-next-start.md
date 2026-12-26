---
id: 2026-12-25-page-text-changed-in-holon-is-lost-at-the-next-start
date: 2026-12-25
gap: COVERAGE
secondary: null
model: UNMODELLED
status: PARTIAL
summary: >-
  A change made in Holon of a page's title, own text, drawer or header lines is
  lost at the next start when Holon stopped before it wrote the file. The
  file's text wins, without a conflict copy and without a notice.
---

## Bug

Found by an agent in a rig that starts the file sync on a store that is newer
than its file (holon-work #1924).

1. The user changes the title, the text above the first headline, a page
   property or a header line in Holon.
2. Holon stops before the file has the change.
3. Holon starts again. The file was edited in the meantime, or its row says
   "behind its store", or a new renderer version recorded nothing yet.

The page then says what the file says. The same change of a block is merged.

## Root cause

- `ingest_file` (`crates/holon-filesystem/src/file_sync_controller.rs`) merged
  each block with the base. It gave the page row to `sync_document_metadata`,
  which takes the file's page whole.

## Missing piece

- Could a test generate it? No. The merge tests drew edits of blocks only.
- Would an invariant have flagged it? Yes. "Each change is in the page or in a
  copy that a notice names" is red for it.

## Model

`ShareFileBase.tla` names `ingest_file`, but for the file of a share, with one
text per file and no field of a page. A spec does not pay off: the fault is a
field without a merge, which each order of store and file write shows.

## Remedy

- Done: the page is merged with its file against the base, field by field.
  Where both changed one field, Holon's value stays, and a copy with a notice
  keeps the file.
- Done: `text_newer_than_its_file_outlives_a_start`
  (`crates/holon-app/tests/file_sync_text_merge_keeps_deletes.rs`) runs each
  pair of edits, each state of the file's record and a stop before each write.
- Open in holon-work#2443: a change that Holon stores between the read and the
  write of the page in `ingest_file` is overwritten.
- Open: a stop between the write of the base and the write of its row leaves no
  base. The merged text is then in a copy; a changed page property is not.
