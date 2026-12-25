---
id: 2026-12-24-the-old-file-of-a-line-stops-the-file-sync-of-the-vault
date: 2026-12-24
gap: COVERAGE
secondary: null
model: SPEC-COVERAGE
spec: docs/Testing/ModelChecking/RefusedFile.tla
status: FIXED
summary: >-
  When the old file of a page that is a line now is saved with text Holon
  cannot read and then with readable text, the file sync of the whole vault
  stands still until Holon starts again, without a notice.
---

## Bug

Found by an agent in the verification of holon-work #2199, with a script that
drives a whole Holon.

1. Holon turns a page into a line of another page. Its old file stays.
2. The user saves that file with a text Holon cannot read.
3. The user saves it again with a readable text and a changed line.

From then on no edit in Holon reaches a file and no save reaches Holon, for
every page. Main 21dd88bf does this in 40 of 40 runs, with and without Loro.
Main d815cfc1 did it in 0 of 40. A restart ends it.

When the user puts the old text back instead of a changed line, main does not
stand still, but it writes over the old file and drops its page id and title.

## Root cause

- `ingest_file` (`crates/holon-filesystem/src/file_sync_controller.rs`) keeps
  Holon's change when the `#+ID` of a file names a block that is no page. It
  saves the text as a conflict copy, names it in a notice and returns
  `Ingested`, but it does not take the text as the merge base.
- `catch_up_ingest`
  (`crates/holon-filesystem/src/file_sync_controller/writeback.rs`) then
  recorded the old Base hash. After a refused read `mark_once_readable` gave it
  the mark `ingested`, which asks for a write.
- `catch_up_write` found another text on disk than the Base and asked for a
  read. The read had the same end, so `run_net` never came to rest.
- One task runs the file sync of all pages and awaits `run_net`, so one file
  held all of them.

## Missing piece

- Could a test generate it? No. The keystone and the random comparison of two
  products have no step that saves a text Holon cannot read, and no test made
  such a save in the old file of a line.
- Would an invariant have flagged it? Yes. The random comparison reports a
  sync that never comes to rest.

## Model

`RefusedFile.tla` anchors `catch_up_ingest` and `catch_up_write`, but every
file in it belongs to a page. It has no "the page is a line now", so its
`Ingest` always moves the Base to the text on disk. TLC cannot reach a
readable text that Holon does not take, and `WaitingEditWritten` stays green.

## Remedy

- Done: `catch_up_ingest` asks for no write when the block is no page. The
  Base stays the text Holon took last, also after a restart. Its mark says
  that Holon has rendered nothing since, so an edit that waited for the refused
  file is written when the line is a page again.
- Done: `crates/holon-orgmode/tests/one_page_never_stops_the_sync.rs` draws
  readable and unreadable saves, edits in Holon, pages that become lines and
  back, and restarts. After each step the other pages sync in the usual time,
  and a page and its file have one text or a notice names the file. At the end
  an unchanged file is not read again.
- Done: `RefusedFile.tla` lets a page become a line and a page again.
  `RefusedFile_line_loops_fails.cfg` is the design before the repair and is red.
- Done: one page never holds back another. See
  `2026-12-25-a-file-with-the-text-of-another-page-stops-the-file-sync-of-the-vault`.
