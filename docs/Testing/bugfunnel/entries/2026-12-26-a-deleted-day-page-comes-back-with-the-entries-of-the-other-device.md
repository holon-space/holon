---
id: 2026-12-26-a-deleted-day-page-comes-back-with-the-entries-of-the-other-device
date: 2026-12-26
gap: COVERAGE
secondary: null
model: CONFORMANCE
spec: docs/Testing/ModelChecking/BlockCarriers.tla
status: FIXED
summary: >-
  A day page that two paired devices each made comes back after its delete, with the entries of the other device.
---

## Bug
Found by the measurements of holon-space/holon-work#1709 (two paired devices
keep exchanging their edits), before its product code changed.

- Two devices each make the page of one day, exchange, and one of them deletes the page.
- The page is live again on both devices, with the entries of the other device below it.
- The children listing of such a page also showed the entries of one node only.

## Root cause
- Each device mints its own Loro tree node for the same id, so the id has two live nodes after the exchange. The row is the node with the smallest id (`row_carrier`, `crates/holon-loro/src/loro_backend.rs`).
- `delete_block` and `delete_blocks` removed that node only. The other node then was the smallest, and became the row.
- Red on the product code before the repair: `a_delete_takes_every_node_of_what_it_removes_fixed`, "our device after the delete", `n0 of theirs` is still there.

## Missing piece
COVERAGE: no test deleted a row that had two nodes. The pairing tests stopped after the first exchange, and the judge of the two-instance slice called each second node a fault.

## Litmus answers
- Is there a transition sequence in the current catalog and wiring that reaches this state? No: the keystone has one device, and the two-instance slice did not make one day page on both devices and delete it.
- If a case had hit this state, would any invariant have gone red? Yes: a deleted block that is live in the tree differs from the reference.

## Model
CONFORMANCE: `DeletedStaysDeleted` of `BlockCarriers.tla` is red for the design
`today` (a delete removes the smallest node), and holds for `fixed` (a delete
removes every node). The code took the forbidden step. The property below runs
the real code and is red on it before the repair.

## Remedy
- A delete takes every live node of the row and of the rows below it, and a row lists the children of all its nodes (`crates/holon-loro/src/row_nodes.rs`).
- Property: `crates/holon-loro/tests/delete_takes_every_node_pbt.rs` draws trees on two devices with shared ids, moves, exchanges and deletes.
- Whole app, two devices: the modules `doubled_*_deleted` in `crates/holon-integration-tests/tests/two_instance_composed_pbt/after_pairing.rs`, with a restart of both.
- Not repaired: an entry that the deleting device has not seen is lost, with one node too (holon-space/holon-work#1756).
