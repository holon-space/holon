---
id: 2026-12-26-a-start-stops-at-a-day-page-with-two-nodes
date: 2026-12-26
gap: COVERAGE
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  A paired device that still owes the re-import of its old content does not start any more when a day page has two nodes, and an owner with such a page can pair no further device.
---

## Bug
Found by a code read for holon-space/holon-work#1709 (which check of "one node
per id" runs, and when), then shown by a test.

- A device whose re-import after the pairing is deferred (a block has no parent) repeats it at each start.
- With a day page that two devices each made, that start stops the program, now and at each later start.
- The check also ran at the end of a pairing, so a new device got the owner's content and then reported a failed pairing.

## Root cause
- `reimport_from_archive` (`crates/holon-loro/src/device_pairing_op.rs`) failed when any id of the store named more than one live node, not only an id that it doubled itself.
- `crates/holon-loro-wiring/src/loro_module.rs` runs it at each start while the pairing marker stands, and ends the program on an error.
- Red on the product code before the repair: "boot 1 stopped at a page with two nodes: after pairing, 1 block id(s) name more than one live node: block:2026-09-07 ×2".

## Missing piece
COVERAGE: no test gave the re-import a store that already had an id with two nodes.

## Litmus answers
- Is there a transition sequence in the current catalog and wiring that reaches this state? No: no test paired a device with an owner that had exchanged with another device, or started one that owed a re-import after an exchange.
- If a case had hit this state, would any invariant have gone red? Yes: the start and the pairing fail.

## Model
UNMODELLED: no `Models:` line names the re-import. A spec does not pay off: the
check is one step, and it was wrong about its own postcondition.

## Remedy
- The re-import compares the nodes of each id before and after itself, and fails only for an id that it doubled.
- `crates/holon-loro/tests/pairing_boot_degraded.rs`: `a_page_with_two_nodes_does_not_stop_a_boot_that_owes_a_reimport`, and `a_reimport_that_doubles_its_own_block_fails` for the check that stays.
- `a_new_device_pairs_with_an_owner_that_holds_a_doubled_day` (`crates/holon-integration-tests/tests/two_instance_composed_pbt/after_pairing.rs`) pairs a third device in the whole app.
