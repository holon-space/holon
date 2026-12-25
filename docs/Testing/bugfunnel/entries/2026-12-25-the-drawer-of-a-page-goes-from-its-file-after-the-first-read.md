---
id: 2026-12-25-the-drawer-of-a-page-goes-from-its-file-after-the-first-read
date: 2026-12-25
gap: COVERAGE
secondary: ENVIRONMENT
model: UNMODELLED
status: PARTIAL
summary: >-
  Holon reads a file with a page drawer above its title and writes the file
  back with the id only. The user's other drawer lines are gone, with a general
  notice that names the page but not the lines, and nobody edited anything.
---

## Bug

Found by the review of holon-work #1924, in a rig with the two product stores.

1. A file starts with a drawer that holds `:ID:`, `:kind: base` and
   `:rest: stays`, above `#+TITLE:`.
2. Holon reads the file.
3. Holon writes the file. It holds `#+ID:` and no drawer.

With Loro and without it. Not tried in the real app.

## Root cause

- `build_block_params` (`crates/holon-orgmode/src/block_params.rs`) forwards
  only the listed `_` carriers of a parsed block to the store. The drawer of a
  page (`_file_properties`) was not in the list, so its row never had it.

## Missing piece

- Could a test generate it? No. The merge tests drew pages, but their rig keeps
  the rows in memory, where nothing is left out.
- Would an invariant have flagged it? Yes. "The row holds each field that the
  parser reads" and "the bytes of the file stay" are both red for it.

## Model

No order of events matters: each first read loses the field. A spec does not
show it.

## Remedy

- Done: the drawer goes to the store with the other carriers.
- Done: `RENDERER_VERSION` 3 reads each file once more, so a row of an older
  build gets its drawer before Holon writes the page again.
- Done: a field that a stored page lacks, or that cannot be read, comes from
  the file and is not deleted.
- Done: `a_page_keeps_the_change_of_each_side_loro` and `_sqlonly`
  (`crates/holon-integration-tests/tests/org_suite/outside_edit_keeps_unsaved_edit.rs`)
  and `a_field_that_the_row_of_a_page_lacks_stays_in_its_file`
  (`crates/holon-app/tests/file_sync_text_merge_keeps_deletes.rs`).
- Open: a write does not ask the file. A row without the drawer that Holon
  writes before it reads the file, for example a row from another device with an
  older build, still deletes the drawer.
