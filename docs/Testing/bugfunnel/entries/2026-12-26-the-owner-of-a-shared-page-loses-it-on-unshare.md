---
id: 2026-12-26-the-owner-of-a-shared-page-loses-it-on-unshare
date: 2026-12-26
gap: COVERAGE
secondary: null
model: UNMODELLED
status: OPEN
summary: >-
  The owner of a shared page who stops the sharing loses the page and all its
  lines on the own device, without a notice.
---

## Bug
Found by reading the code for the pairing of a phone (#2126). The pairing
refuses while a share exists and tells the user to unshare first. For the
owner, that step deletes the page.

## Root cause
`share_subtree` moves the lines out of the main document into a document of the
share. `unshare` (`crates/holon-loro/src/loro_share_backend.rs`) takes an owner
and a guest through the same `teardown_share(.., TeardownCause::Unshare, ..)`:
it unregisters that document, deletes the mount, the rows and the snapshot.
Nothing puts the lines back into the main document, and the disclosure is
`None` for an owner who unshares.

## Missing piece
- COVERAGE litmus: no transition sequence of the keystone reaches the state,
  because the catalog has no `unshare`.
- ORACLE litmus: with such a transition, `inv-blocks-match-ref` goes red,
  because the reference keeps the owner's lines.
- The one test of an owner's `unshare`,
  `unshare_tears_down_share_and_prevents_resurrection`, asserted the loss.
- Model litmus: no `Models:` line names `unshare` or `teardown_share`.
  `ShareStopWorkers.tla` models the stop of a session, not the end of a share.

## Remedy
Open. `an_owner_who_unshares_keeps_the_page` (in-crate property test) states the
expected result; the spec candidate is the order of the steps of `unshare`
(end of the network, copy, close, save, delete of the share's file).
