---
id: 2026-12-16-a-start-writes-a-copied-page-over-the-original-file
date: 2026-12-16
gap: COVERAGE
secondary: null
model: SPEC-COVERAGE
spec: docs/Testing/ModelChecking/ShareBootWriteback.tla
status: FIXED
summary: >-
  Two files have one page id and different text. Without Loro, a restart gives
  the page to the copy and then writes the copy's text over the original file.
---

## Bug
The user copies a page file inside the vault, so both files have one page id.
Holon refuses the copy and raises a notice. The user writes a line into each
file and edits the page in Holon. After a restart Holon reads the copy first,
because its name sorts first, and refuses the original. It then writes the text
of the copy over the original: the user's line and the edit made in Holon are in
no file and not in the store. Found by a probe of an agent on a booted app
without Loro, not by a test. With Loro both lines stay.

## Root cause
- `ingest_file` refuses a file that has an id of another file with
  `RefusedWhileClaimed`. That is an `Ok` outcome, and only an `Err` put the file
  into `quarantined`, the one thing that `catch_up_write` asks before it writes.
  The notice said that the file is in quarantine from write-back; it was not.
- Without Loro the write-back takes the file of a page from the page's name
  (`doc_id_to_path`), so it wrote to the refused original and not to the copy
  that the page was read from. With Loro the recorded home decides.

## Missing piece
- Litmus COVERAGE (can a test generate it?): no. The tests of a copied page
  compare the notice and the store, but none writes different text into the two
  files and then restarts.
- Litmus ORACLE (would an invariant find it?): no test compared the bytes of the
  refused file before and after the restart.
- Model: no spec has two files with one page id, so TLC cannot reach it.
  `RefusedFile.tla` covers the rule that the repair uses: a refused file gets no
  write.

## Remedy
- `settle_quarantine` (`crates/holon-filesystem/src/file_sync_controller.rs`)
  puts a file that is refused for an id of another file into the same quarantine
  as a file that the adapter refuses, for a page id and for a note id.
- `doc_id_to_path` sends the page's edits to the file that the page was read
  from when the file of the page's name is refused.
- Booted app, with and without Loro:
  `a_refused_file_keeps_its_text_beside_a_copy_*`. It is a fixed sequence, not a
  random draw.
- Not repaired: which of the two files gets the page at a start. The other file
  keeps its text and has a notice.
