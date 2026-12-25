---
id: 2026-12-25-a-file-with-the-text-of-another-page-stops-the-file-sync-of-the-vault
date: 2026-12-25
gap: COVERAGE
secondary: null
model: SPEC-COVERAGE
spec: docs/Testing/ModelChecking/RefusedFile.tla
status: FIXED
summary: >-
  When the file of one page holds the text of another page, the file sync of
  the whole vault stands still, without a notice.
---

## Bug

Found by an agent with a fixed case of the second landing of holon-work #2245,
which asks what else can hold up the one task that syncs all files.

1. Holon turns page A into a line of another page, and the old file of A goes.
2. The user saves the text of A in the file of page B.
3. Page B is edited in Holon. This step is not needed when Holon had refused
   the file of B before step 2.

From then on no edit in Holon reaches a file and no save reaches Holon, for
every page.

## Root cause

- The read of the file of B takes nothing for B, because the `#+ID` in it is
  the one of A. So the merge base of B stays.
- `catch_up_write`
  (`crates/holon-filesystem/src/file_sync_controller/writeback.rs`) finds
  another text on disk than the base and asks for a read. That read has the
  same end.
- One pass, `run_net`, runs the pages of the whole vault until none has a next
  step. Page B always had one, so the pass never ended.

A second form of the same fault: one file that gives no answer ended the poll,
the pass over all files and the search for new files with an error, so the
files behind it were not looked at.

## Missing piece

- Could a test generate it? No. No test had a step that saves the text of one
  page in the file of another, and no file in a test gave no answer.
- Would an invariant have flagged it? Yes. The vault tests ask that the sync
  comes to rest after each step.

## Model

Each page in `RefusedFile.tla` was alone: a read always moved its base to the
text on disk, and no change of another page waited for the end of the pass. So
TLC could not reach a page that always has a next step.

The spec has both now. `RefusedFile_stuck_fails.cfg` is the design before the
repair and is red. `RefusedFile_stuck_aside_holds.cfg` is the repaired design.

## Remedy

- The net keeps the text of the file and the text of the store of the last
  read and the last write of each page (`Tried`). A page that would do the same
  step with the same two texts again is set aside, a notice names its file, and
  the pass goes on. A new text of the file or of the page brings it back.
- A file that gives no answer has a notice, and the passes go on with the next
  file.
- `crates/holon-orgmode/tests/one_page_never_stops_the_sync.rs` draws saves of
  another page's text, files without an answer, new file names and starts on
  two pages, and asks after each step that the other pages sync and that each
  waiting page has a notice.
- The settle of the keystone asks for a notice for each page that is set aside.
