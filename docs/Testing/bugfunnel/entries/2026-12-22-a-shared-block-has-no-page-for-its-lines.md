---
id: 2026-12-22-a-shared-block-has-no-page-for-its-lines
date: 2026-12-22
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  When a person shares a single block, the new file sync takes its lines out of the file of the page and writes them into no other file.
---

## Bug

Found in a review of the store code, before the new file sync landed, and shown by
a small program. It is the fault of
`2026-12-02-block-share-leaves-shared-blocks-on-no-org-file` again, in new code.

Rules of the new file sync that it broke (holon-work #1987): R8 (at rest each line is in exactly one file).

## Root cause

A shared block gets a page of its own. `crates/holon-file-sync-ports/src/loro_store/view.rs` looked for
this page only in the main document, where it is the place of the share and no
page. So the lines counted as "on another page", and that page stayed unknown
for ever.

## Missing piece

- Could a test generate it? No. All shares of the tests were shares of a whole page.
- Would an invariant have flagged it? Yes. "At rest each line is in exactly one file" is red for it.

## Model

Not a bug of the order of events: each shared block has it.

## Remedy

- Done: the page of a shared block is read from the document of the share.
- Found now by `a_shared_block_has_a_page_of_its_own`
  (`crates/holon-file-sync-ports/tests/loro_store/a_line_moves_between_two_documents.rs`).
