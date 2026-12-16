---
id: 2026-12-16-one-node-index-for-two-docs-keeps-a-deleted-child-row
date: 2026-12-16
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  When the global and the layout doc have the same peer id, a delete in one doc
  makes a later page delete in the other doc leave the rows of the page's
  children in the database.
---

## Bug
A deleted page goes, but the rows of its blocks stay in `block_raw`. Seen in a
test run of the repaired incremental reader: the boot lost the row of the
`Archive` page, because a node of the other doc had the same `TreeID`.

## Root cause
`LoroProjection` kept one map `TreeID -> stable id` for two docs
(crates/holon-loro/src/loro_sync_controller.rs `tid_index`). A `TreeID` is
unique in one doc only. With one peer id in both docs it names a block in each:

- the map holds the block of one doc only, so a reader that trusts the map
  retracts the row of the other doc's block;
- a delete in one doc removes the entry that the other doc needs. A page delete
  names only the page, and the reader finds the children through the map, so
  the rows of those children stay.

The product can give both docs one peer id: `SessionConfig::loro_peer_id`
(crates/holon-app/src/wiring.rs) and the variable `HOLON_LORO_PEER_ID`
(`resolve_peer_id` in crates/holon-loro/src/loro_document.rs) go to every doc
of the store. Without them each doc draws a random peer id.

## Missing piece
Coverage: no test deleted in both docs under one peer id. Oracle: the sink rows
against the blocks of both docs would have gone red.

## Remedy
One index per doc. The PBT `the_sink_holds_exactly_the_rows_of_both_docs`
(crates/holon-integration-tests/tests/loro_suite/loro_projection_rows_follow_both_docs.rs)
draws both docs with one peer id and with two, and compares the sink rows with
both docs after each pass. It is red on the one common index.
