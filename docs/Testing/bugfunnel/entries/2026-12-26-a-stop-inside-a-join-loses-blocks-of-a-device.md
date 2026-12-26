---
id: 2026-12-26-a-stop-inside-a-join-loses-blocks-of-a-device
date: 2026-12-26
gap: COVERAGE
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  When Holon stopped while it put the store of another device in the place of
  its own, the next start could lack every block of the other device, or blocks
  of its own pages.
---

## Bug

A second device joined the vault of a first one, and its process stopped inside
the join. Two losses were seen after the next start:

- After a stop between the wipe of the own tree and the adoption of the other
  store: no block of the other device was there, and the pairing record said
  that the device had joined. Seen in 7 of 7 runs on `main`.
- After a stop behind the re-import of the own text (before or after the pairing
  record was written): the own blocks of a page were gone, the page itself
  stayed. Seen in 2 of 7 runs on `main`.

Found by reading and then by a rig that holds the join at each of its places
(lane #1182), before a user reported it.

## Root cause

The join replaced the content of the document that the running session used, in
several saved steps: marker, archive, promote, wipe, adopt, re-import, record.

- `adopt_staged_document` (`crates/holon-loro/src/device_pairing_op.rs`) saved
  the wiped tree before it imported the other store. `promote_staged`
  (`crates/holon-loro/src/pairing_swap.rs`) had already moved the only other
  copy, so the next start found an empty tree, brought in the own text and wrote
  the record.
- For the second loss the cause on `main` was not traced. In the lane, at the
  same order of steps, a trace showed that the first scan of the page files ran
  beside the end of the interrupted join: both wrote the same blocks. `main` has
  the same order by reading.

## Missing piece

- "Is there a transition sequence that reaches this state?" No. No test could
  stop a device inside a join; the pairing tests joined and then compared.
- "If a case had hit this state, would an invariant have gone red?" Yes. The
  pairing tests compare the blocks of both devices.
- No spec has a `Models:` line for the join. A candidate is a spec of the start:
  the steps of `finish_ready_join`, a stop between any two, and the person's
  text between the copy and the start.

## Remedy

The running session only copies the other store and marks the copy as ready. The
next start joins the two stores on files, before the store opens and before a
page file is read (`finish_ready_join`,
`crates/holon-loro/src/join_at_start.rs`). It builds the new store beside the
old one, and one rename makes it valid, so a stop leaves the old store or the
complete new one.

`crates/holon-loro/tests/a_join_is_finished_at_the_start.rs` stops the start at
each step, and `crates/holon-integration-tests/tests/a_join_blocks_no_action.rs`
compares the blocks, the rows and the page files of the whole device after it.

A join that the old program left half done is not repaired: its lines are in the
archive of the store.
