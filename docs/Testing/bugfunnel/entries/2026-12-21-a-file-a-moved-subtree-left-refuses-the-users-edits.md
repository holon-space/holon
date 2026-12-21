---
id: 2026-12-21-a-file-a-moved-subtree-left-refuses-the-users-edits
date: 2026-12-21
gap: ORACLE
secondary: COVERAGE
model: UNMODELLED  # spec card #2070
status: OPEN
summary: >-
  A file that still held Holon's put-back of a block whose page had moved to
  another file was refused on every later ingest, so the user's edits of that
  file were never applied and the stale lines never left it.
---

## Bug

Found in lane #1796 (holon-work #1796) by the orders PBT of
`crates/holon-orgmode/tests/a_change_in_holon_reaches_its_files_whole.rs`
under a planted fault (input r4) and in the w5 variant of that input.
Ruling WAIT1796: the outside edit that waits forever is in scope.

## Root cause

1. The put-back of a held block writes Notes.org with block e while
   Other.org still declares e.
2. The user deletes a line of Notes.org; then e's parent moves under page a,
   so the store routes e to a.org.
3. Each ingest of Notes.org meets e in Other.org and `colliding_block_slug`
   (crates/holon-filesystem/src/file_sync_controller.rs) refuses the whole
   file, because the authority routes e to neither of the two files.
4. A refused file is not written back, so nothing removes e from Notes.org:
   Notes.org can be neither ingested nor rewritten.

## Missing piece

- ORACLE: the orders PBT exempts every line Holon touched from "the edit
  came back", so the unapplied user deletion was not seen (ORACLE1796w).
- COVERAGE: no lower-layer test drew a slug that the authority routes to a
  third file.

## Model

UNMODELLED. The hand-over is a block-slug claim between three files (the
claimant, the candidate, the authority's file). ShareFileBase.tla anchors
`ingest_file` but models one file and its Base, with no slug claims;
RefusedFile.tla models one refused file. A spec of slug claims across files
would have to model the store's authority walk; the lowest-layer PBT
`a_colliding_slug_is_refused_only_when_contested`
(crates/holon-orgmode/tests/sync_controller_mutation_pbt.rs) draws every
authority target instead.

## Remedy

`colliding_block_slug` admits the candidate when the authority routes the
slug to a third file that is on disk and the candidate already declared the
slug at its last projection (a leftover, not a new copy). An unknown
authority, a missing third file and a copy the current edit added stay
refused. Status OPEN until the red and green jobs of lane #1796 run.
