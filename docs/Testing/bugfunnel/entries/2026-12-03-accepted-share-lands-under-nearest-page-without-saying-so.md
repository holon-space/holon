---
id: 2026-12-03-accepted-share-lands-under-nearest-page-without-saying-so
date: 2026-12-03
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  accept_shared_subtree under a plain block places the share under that
  block's nearest page (else "Shared with me"), while its description and the
  docs say "under parent_id" and the response names no parent.
---

## Bug
Found by the Android iroh spike (holon-space/holon-work #1664), not by a
test. The phone accepted a share under the plain block
`spike1664-phone-host`, and the share appeared under the page `index`. Card
#1669.

## Root cause
- Placement is by design (Amendment A, docs/Architecture/Model.md "A mount
  never sits under a non-page"): both share kinds place a page, and pages
  nest only under pages.
  - Accept bubbles the target to its nearest page ancestor, else to the
    "Shared with me" root (`accept_shared_subtree`,
    crates/holon-loro/src/loro_share_backend.rs).
  - `share_subtree` bubbles the mount the same way, else puts it at the root.
- The defect is in the contract text and the result:
  - The op description said "Accept a shared subtree under `parent_id`".
  - docs/Reference/SUBTREE_SHARING.md said "create a mount node under
    `parent_id`"; ADR 0028 H7 said every accepted share goes to "Shared with
    me".
  - Neither response named the parent it used.

## Missing piece
- No test accepted a share under a plain block and checked where it went.
  - The holon-loro two-peer tests accept under pages only.
  - The keystone `SharePage` draws the receiver parent from
    `receiver_pages()` only
    (crates/holon-integration-tests/src/pbt/transitions/share_page.rs).
- Litmus COVERAGE vs ORACLE: the fix adds a generator that draws non-page
  parents (`arb_accept_parent`), so COVERAGE.
- Model: none. No order of events changes the placement.

## Remedy
Ruling TARGET1669 = a: keep the placement and make it loud.
- Both responses carry `placed_under`: the block URI of the placed row's
  parent (`share_subtree`: JSON null when it has none).
- The op descriptions, the module doc, SUBTREE_SHARING.md and ADR 0028 H7
  state the rule of Model.md.
- PBT `accept_reports_where_it_placed_the_share`
  (crates/holon-loro/src/loro_share_backend.rs) checks `placed_under` against
  the model, the SQL parent and the Loro parent for three parent shapes and
  both share kinds.
