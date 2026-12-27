---
id: 2026-12-21-the-old-file-of-a-page-turned-into-a-line-makes-it-a-page-again
date: 2026-12-21
gap: COVERAGE
secondary: null
model: UNMODELLED  # spec card #2070
status: FIXED
summary: >-
  The user turned a page into a line in Holon while its file still existed. The
  next ingest of that file made the line a page again, so Holon's change was
  lost without a notice.
---

## Bug

Found in lane #1796 (holon-work #1796) by a random case of the orders PBT in
`crates/holon-orgmode/tests/a_change_in_holon_reaches_its_files_whole.rs`: the
file sync created block e as a page while the store held e as a line. The case
is pinned there as `a_stale_file_of_a_page_holon_made_a_line`.

The lane is red on it. Main is not proven to make the page: on main the same
steps gave an orphan or a quarantine before the page could be seen.

## Root cause

1. Holon turns page e into a line of another page. The file e.org stays on
   disk with `#+ID: e`.
2. Holon sees a disk change of e.org, or starts again, and ingests e.org.
3. `ingest_file` (crates/holon-filesystem/src/file_sync_controller.rs) asks
   only whether a PAGE has the id. No page has it, so it takes the id for a new
   one and creates the page, over the line the store holds.

## Missing piece

- COVERAGE: no generator drew an ingest of a file whose `#+ID` names a block
  that the store holds as a line.
- The oracle was there: the test store of the orders PBT refuses a page that the
  file sync creates over a stored block. It went red as soon as a case drew it.

## Model

UNMODELLED. The hand-over is between the store, which says what kind of block
the id is, and the file, which claims it as a page. ShareFileBase.tla and
ShareBootWriteback.tla anchor `ingest_file`, but they model one file and its
Base, with no block that changes between page and line. The PBT below draws the
three answers of the store instead.

## Remedy

- Done in lane #1987: the new file sync (`crates/holon-file-sync`) replaces `ingest_file`. A save
  into the old file of the line goes to the line and to the lines below it, and no page is made.
- Found now by `a_save_into_the_old_file_of_a_line_goes_to_the_line`
  (`crates/holon-file-sync/src/run/tests/away.rs`, green in run u6682). It compares the exact writes
  to the store for an unchanged file, a changed line, a new line, a deleted line and a moved line.
- The old file goes when the other file has each of its lines
  (`the_old_file_of_a_line_goes_only_when_the_other_file_has_each_of_its_lines`, same file and run).
