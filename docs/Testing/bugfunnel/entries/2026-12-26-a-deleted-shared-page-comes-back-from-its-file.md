---
id: 2026-12-26-a-deleted-shared-page-comes-back-from-its-file
date: 2026-12-26
gap: COVERAGE
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  When a person deletes a page that another person shared with them, the page comes back from its file as a private page, without a notice.
---

## Bug

Found by an agent that read how a deleted share looks to the file sync, and then
shown in the whole app, before the new file sync landed.

1. A person accepts a shared page. Holon writes its file.
2. The person deletes the page in Holon.

The file stays, and Holon takes it in again. The page is back, as a copy that is
no longer shared.

Rules of the new file sync that it broke (holon-work #1987): R12 ("absent" is a proven fact) and R11 (when a page leaves the store, its record ends).

## Root cause

- The record of a page names each document that the last sync saw: the main
  document and the one of the share.
- The deletion ends the share, so its document is not loaded any more.
- `held` (`crates/holon-file-sync-ports/src/loro_store/version.rs`) read a named document that is missing
  as "this store is older than the record". An older store cannot prove a
  deletion, so the file won.

## Missing piece

- Could a test generate it? No. No test deleted a shared page and then asked the store for it with the record of the last sync.
- Would an invariant have flagged it? Yes. "A page that the person deleted stays away" is red for it.

## Model

A hand-over bug: the share ends before the file sync asks for the page. No
`Models:` line names the version of the store. A spec does not pay off: the
question has four cases, and the property test runs all of them.

## Remedy

- Done: a share that no page shows any more and that is not loaded has ended. It
  is no sign of an older store, when the main document holds the last sync.
- Found now by `a_shared_page_is_deleted_only_when_the_store_has_its_deletion`
  (`crates/holon-file-sync-ports/tests/loro_store/the_port_tells_only_what_the_store_holds.rs`). It also
  runs a share that is not loaded yet and a store that is really older: there
  the page is not deleted.
