---
id: 2026-12-16-a-merged-delete-leaves-a-dead-node-in-the-stable-id-index
date: 2026-12-16
gap: COVERAGE
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  An import that moves a page below a node this device deleted, and deletes a
  child of the page, leaves the child in the index of stable ids. A debug
  build stops at the check of the index.
---

## Bug
A debug build panics with "the stable-id index holds Some(..) but the tree
holds None: a committed change to the tree did not reach the index". A release
build does not have this check: there the dead node stays in the index until
the next full build. A lookup by stable id still answers correctly, because it
reads the node in the tree before it returns it. Found by the property that
compares the incremental reader with the full reader.

## Root cause
Loro gives an import as tree events. When one import moves a page below a node
that this device deleted, and deletes a child of that page, the events name
the page and not the child. The index read again only the nodes that the events
name and their subtrees (crates/holon-loro/src/stable_id_index.rs `refresh`),
and a deleted child is in no subtree. The index kept it.

## Missing piece
Coverage: `stable_id_index_pbt` moved a page into a node that the other device
deleted, but did not delete a child of the page in the same import. The oracle
(index against a full scan of the tree) was there.

Model: no spec names the events of an import. A spec does not pay off here:
the fault is what Loro reports, and only a compare with the real Loro tree can
show it.

## Remedy
`TreeWatch` tells when an import deleted a node. The index then goes through
the deleted nodes of the tree and drops each one that it holds. A walk of only
the nodes that the events name keeps the fault. The fixed state
`a_child_deleted_below_a_page_that_moves_into_a_deleted_node_is_not_found` in
crates/holon-loro/tests/stable_id_index_pbt.rs is red without this step, and
the state machine beside it now draws the state (rarely: it took some hundred
cases).
