---
id: 2026-12-26-the-entries-of-a-day-change-places-at-a-restart
date: 2026-12-26
gap: COVERAGE
secondary: ORACLE
model: UNMODELLED
status: FIXED
summary: >-
  The entries of a day page that two paired devices each made change places in the page file when a device restarts.
---

## Bug
Found by the restart step of the two-device tests of
holon-space/holon-work#1709. No text is lost.

- Two devices each make the page of one day and write one entry, then exchange.
- One edits an entry or renames the page. The day file has the entries in one order.
- After a restart, with no edit, the file has them in the other order.

## Root cause
- While the program runs, the file is rendered in the order of the tree: node by node. After a start it is rendered from SQL, `ORDER BY sort_key, id`.
- The sort keys were made for the children of one node at a time. The first entry of each node got the same key `80`, so the id decided in SQL (`effective_sibling_sort_keys`, `crates/holon-loro/src/loro_backend.rs`).
- Red on the product code before the repair: "the children of block:n0 after the exchange", `[n2, n1]` against `[n1, n2]`; in the whole app the modules `doubled_day_page_renamed` and `doubled_day_*_entry_edited`.

## Missing piece
- COVERAGE: no two-device test restarted a device.
- ORACLE: nothing compared the order of the tree with the order of the sort keys for a row with two nodes.

## Litmus answers
- Is there a transition sequence in the current catalog and wiring that reaches this state? No: the keystone has one device, and the two-instance slice had no restart.
- If a case had hit this state, would any invariant have gone red? Not before the restart: the two orders were never compared.

## Model
UNMODELLED: no `Models:` line names the sort keys. A spec does not pay off: the
fault is in how one state is read, and no order of steps avoids it once the page
has two nodes.

## Remedy
- The sort keys follow the tree order over all nodes of the id, the smaller node first (`children_of_all`, `crates/holon-loro/src/row_nodes.rs`), also in the incremental reader.
- `crates/holon-loro/tests/delete_takes_every_node_pbt.rs` asserts tree order = sort-key order on both devices.
- `restart_both` in `crates/holon-integration-tests/tests/two_instance_composed_pbt/after_pairing.rs` compares nodes, rows and files before and after a restart.
- A store that already holds such a day gets the new keys at its next full read, so its entries can change places once more. Not measured.
