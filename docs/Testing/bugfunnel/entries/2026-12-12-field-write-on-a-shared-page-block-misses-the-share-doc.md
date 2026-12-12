---
id: 2026-12-12-field-write-on-a-shared-page-block-misses-the-share-doc
date: 2026-12-12
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  A content or scalar field write through the cell registry on a block of a
  shared page failed with "not found in Loro tree", so an outside edit of the
  shared page's file was quarantined and typing into such a block failed.
---

## Bug
- An outside edit of a block in a shared page's org file failed the owner's
  ingest: `BlockCellRegistry::write_field(content): Block .. not found in Loro
  tree`, and the file was quarantined. The edit never reached the peer.
- Found by the two-instance composed PBT
  (`crates/holon-integration-tests/tests/two_instance_composed_pbt.rs`, static
  example `outside-edit-of-a-shared-page-reaches-the-receiver`) in card #1634.
- The editor's content cell takes the same path: typing into a block of a
  shared page failed the same way. Shown by the `Typed` static example of the
  holon-loro PBT below before the fix, so the bug is older than card #1634 and
  affects the app.

## Root cause
- `BlockCellRegistry::resolve_node_meta`
  (`crates/holon-loro/src/block_cell_registry.rs`) looked the block up only in
  the global doc and the layout doc. A block of a page share lives in the
  share's own doc. `with_shared_trees` gave the shared-tree store only to the
  backend, which routes structural writes, not to the cell resolution.

## Missing piece
- No test wrote a field through the cell registry on a block that lives in a
  share doc.
  - Litmus (coverage): no. The holon-loro share tests did structural writes
    only; in the two-instance PBT an outside edit of a shared page was drawn 0
    times in 2x8 random cases (SharePage must come first), so only the static
    example reaches it.
  - Litmus (oracle): yes. The write fails loud, and the ingest quarantines the
    file, which the harness reports.
- Model: none. The failure does not depend on the order of events: the lookup
  never searched the doc that holds the block.

## Remedy
- `resolve_node_meta` resolves the block through `LoroBackend::resolve_node`,
  the same route every structural write takes (layout, global, then the
  loaded shares by their stable-id index).
- PBT `loro_share_backend::tests::a_field_write_on_a_shared_page_block_lands_in_the_share_doc`
  draws block, field (content, collapsed, editor-cell typing) and value; the
  share doc must hold the value. Red before the fix, green after.
