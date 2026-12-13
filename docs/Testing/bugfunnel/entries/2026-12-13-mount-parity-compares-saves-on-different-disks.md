---
id: 2026-12-13-mount-parity-compares-saves-on-different-disks
date: 2026-12-13
gap: FALSE-ALARM
model: none
status: FIXED
summary: >-
  The mount-vs-ordinary-file parity check of the registered-mount PBT compared
  the two stores after the user appended a headline to two different files, so
  a different sibling order was reported with no defect behind it.
---

## Bug
The generator of `a_registered_mount_file_takes_edits_after_boot` drew a block
share that takes an outside title edit, a Holon crash before the write of a
new headline, and a user's save that appends an id-less headline inside
Holon's next write. The mount's store held the new headline before the
appended one; the ordinary file's store held them in the other order. Found by
the lane's own PBT, not by a person.

## Root cause
- After the restart, the mount's boot refuses the block share's container
  title and writes the render back, so its file holds the new headline. The
  ordinary file takes the title and writes nothing: its file still lacks the
  new headline, which only its store holds.
- The user's save appends at the end of each file. Each store follows the
  file its user saw, so both orders are right.

## Missing piece
- No product defect: the parity oracle assumed the same user edit in both
  runs, but the edit was made on two different files.
- Litmus ORACLE (would a stronger invariant find a defect?): no, the oracle was
  too strong.

## Remedy
Fixed in the PBT: before a step that saves the vault file outside Holon, two
files whose headline order differs set the runs apart. After such a save the
two stores are not compared; instead each store must hold exactly its own
file's blocks in the file's order, and only a block of a write that died
before it reached the file may be missing from the file. Both cases are static
examples; an example test shows that a save on two equal files still compares
the stores, and that a block lost from a store fails the per-file check.
