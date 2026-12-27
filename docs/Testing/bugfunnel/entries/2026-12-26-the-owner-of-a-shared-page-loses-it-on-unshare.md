---
id: 2026-12-26-the-owner-of-a-shared-page-loses-it-on-unshare
date: 2026-12-26
gap: COVERAGE
secondary: null
model: UNMODELLED
status: PARTIAL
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

The owner's `unshare` had a second class of fault, found while the order of its
steps was tested: a reader asks "is the line in the main document?" and "is it
in a share?" without one guard over both questions. When the lines move home
between the two, both answers are no, and the reader takes the page for gone.
Four places asked so:
- `create_entities` (`crates/holon-loro/src/block_cell_registry.rs`): the
  ingest makes the line a second time.
- `get_all_blocks` (`crates/holon-loro/src/loro_backend.rs`): the walk has the
  page zero times.
- `project_pass` (`crates/holon-loro/src/loro_sync_controller.rs`): the full
  walk deletes the rows of the whole page; the next pass writes them again.
- The lookup of a write (`resolve_write_target_sync` in `loro_backend.rs`): the
  writer gets "Block not found".

A third fault was in the first version of the owner's new `unshare`: an edit
between the last pass of the share's projection and the move. The rows then
have the old words. The main projection does not know the page, so its next
pass makes the rows again; SQL refuses a row that is there with other words,
and the pass fails.

## Missing piece
- COVERAGE litmus: no transition sequence of the keystone reaches the state,
  because the catalog has no `unshare`.
- ORACLE litmus: with such a transition, `inv-blocks-match-ref` goes red,
  because the reference keeps the owner's lines.
- `unshare_tears_down_share_and_prevents_resurrection` ran an owner's `unshare`
  and asserted the loss.
- No test drew or forced an order of a reader's two questions and the steps of
  an owner's `unshare`.
- No test compared the whole main document before and after a guest's `unshare`,
  or paired a vault after its owner had unshared.
- Model litmus: no `Models:` line named `unshare` or `teardown_share`.
  `ShareStopWorkers.tla` models the stop of a session, not the end of a share.
- Model litmus for the third fault: `ShareEndKeeps.tla` had no rows. Its pass
  could only delete the rows of a page, and its header named the projection of
  the share as not in the model.

## Remedy
- An owner's `unshare` copies the lines into the main document in one write
  batch with the delete of the mount (`unshare_as_owner`,
  `loro_share_backend/owner_unshare.rs`).
- A guest's `unshare` still removes the copy on this device. It also closes the
  copy's document (`unregister_shared_doc`), so a key typed after the end is
  refused with a notice.
- The four places have one answer to both questions: three hold the main
  document's guard over them, and `project_pass` reads the shares again after
  the rows.
- `an_owner_who_unshares_keeps_the_page` compares the whole main document before
  and after; `the_page_has_one_home_before` (`at_each_step.rs`) holds that
  `unshare` at each step against writers, readers and a restart;
  `beside_the_owners_end.rs` covers the guest and the pairing.
- `docs/Testing/ModelChecking/ShareEndKeeps.tla` models the order of the steps
  of an owner's `unshare` and the two questions;
  `ShareEndKeeps_twoquestions.cfg` is red with the guard taken out.
- An owner's `unshare` holds the passes of the main projection while the lines
  move (`hold_passes`), and the first pass after it compares every row. The spec
  has the rows, the last pass and this lock; `ShareEndKeeps_passfree.cfg` (the
  lock is not held) and `ShareEndKeeps_changesonly.cfg` (no full compare) are
  red.
- An owner's `unshare` is refused while the page's file is held
  (`refuse_held_file`), because the exits of a hold do not work on an ordinary
  page. A share without a recorded role ends like the owner's, with a
  `kept-page-of-unknown-sharer` notice. The spec has both rules;
  `ShareEndKeeps_holdstart.cfg` and `ShareEndKeeps_oldrefused.cfg` are red
  without them.
- Open: a hold that begins after the second question of that `unshare` is not
  seen (#2518). The spec reaches it with `NeverLateHold`.
- The two-device keystone has the transition `UnsharePage`, with the page's file
  in step, edited outside, or held.
- Open: that transition does not draw the exit "Publish it here" of a hold.
- Open: the first look at a page after an outside edit of its file can show the
  old text, with and without a share (#1007).
- The incremental path of `project_pass` (`registered_share_rows`) asks in the
  same order. An owner's `unshare` cannot end within such a pass, because it
  waits for the lock of the passes. A guest's end and a delete do not wait;
  there the rows have to go.
