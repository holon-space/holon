---
id: 2026-12-16-two-loro-readers-disagree-and-the-view-engine-stops
date: 2026-12-16
gap: COVERAGE
secondary: ORACLE
model: UNMODELLED
status: FIXED
summary: >-
  One device deletes a page while the other writes under it. After the sync
  the view engine of a device stops, and its views stay as they are until the
  next start.
---

## Bug
After a two-device sync the view engine stops with "LoroGlobal fed N changed
rows with no outstanding commit". The sample names the blocks written under
the deleted page, and in some runs `block:journals`.

## Root cause
Two functions read rows from one Loro tree, and they gave different rows
(crates/holon-loro/src/loro_backend.rs): `incremental_block_changes_noting`
reads the nodes that the tree events name, `snapshot_blocks_from_doc_noting`
reads the whole tree. The engine got the incremental rows first. A full walk
in the same pass then corrected them, with no commit that explains the change,
and the engine stopped, as it must.

- Liveness: the incremental reader tested only the direct parent of a node.
  Loro puts only the root of a deleted subtree below `Deleted`, so a block two
  levels below a deleted page counted as live.
- Carrier: when two nodes carry one stable id, the full reader takes the
  smallest `TreeID`. The incremental reader took the node it read last, and
  removed the row when one of the two nodes was deleted. Both devices create
  `block:journals`, so it has two nodes after the first sync.

## Missing piece
Coverage: no test compared the two readers, and the engine law over Loro drew
no import that races a delete. Oracle: the two-device test printed this stop
and went on, because it had a tolerance for it.

Model: no spec names the two readers. A spec does not pay off here: the fault
is not an order of events. Two functions give different answers for one state,
and a differential property is the right tool.

## Remedy
Both readers use one liveness rule (`is_node_alive`: no deleted ancestor) and
one carrier rule (`row_carrier`: the smallest live node). The incremental
reader also reads the subtree of each node whose liveness changed.

- crates/holon-loro/tests/incremental_reader_agrees_pbt.rs: the rows before
  plus the incremental result equal the full read, for each field.
- crates/holon-integration-tests/tests/loro_suite/loro_engine_versions_equal_the_authority.rs:
  an import races the delete of a page, and a full walk after the feed
  changes no row.
- The two-device slice has no tolerance: after every step, a stop on either
  device is red.

The block written under the deleted page is still lost. That is the known red
`entry-under-peer-deleted-page-lost`.
