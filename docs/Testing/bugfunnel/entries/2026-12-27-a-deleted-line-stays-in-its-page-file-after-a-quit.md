---
id: 2026-12-27-a-deleted-line-stays-in-its-page-file-after-a-quit
date: 2026-12-27
gap: ENVIRONMENT
secondary: ORACLE
model: UNMODELLED
status: FIXED
summary: >-
  A line deleted in Holon soon after it was written to its page file could stay
  in that file. Holon then wrote nothing more to the file, also after the next
  start, mostly without a notice.
---

## Bug
Found by a measurement outside the test suite, on one device without sync
(main 06a83701607d, test build on Linux). Create a line, wait until its page
file has it, delete it, quit Holon, start it again.

- The page file still had the deleted line after the quit and after the next
  start: in 9 of 80 cases, in 60 of 80 when the delete came at once after the
  line was in the file. A longer pause before the quit, up to 2 seconds, did not
  help.
- The store was right in all cases.
- A line written in Holon after the next start did not reach the file within 30
  seconds in any of the 32 wrong cases that tried it. In 30 of these 32 no notice
  about the file stood after the start; 2 had `writeback-lossy`.
- A change of the file from outside ended it: the outside line arrived, the
  waiting lines were written, the deleted line stayed away.

## Root cause
The trace of one case shows `UNGROUNDED WRITE-BACK REMOVAL` 17 ms after the
quit, then the quarantine of the file. The check stands in
`crates/holon-filesystem/src/file_sync_controller.rs`: it refuses a write that
takes a line out of the file without a permission for this removal, and
`quarantine_writeback` then stops every later write of the page. Why the
permission was missing is not known.

## Missing piece
ENVIRONMENT: could the keystone generate it? It has the delete and a restart,
but it waits after each step until store and files agree, so no quit meets a
delete whose write is still on its way.
ORACLE: would an invariant go red? A comparison of file and store would; a file
that is no longer written mostly has no notice, and nothing asks for one.
Model: no spec names the write-back or the quit of the old file sync in a
`Models:` line.

## Remedy
The rewrite of the file sync (#1987) replaces the write-back and its quarantine.
On it the same measurements gave 0 wrong of 80, three times, and every new line
reached the file. `crates/holon-app/tests/created_line_deleted_then_quit.rs`
keeps nine of these cases, with Loro and without.

The specs of the new file sync have no step for a clean quit. The nearest are
`Crash` in `crates/holon-file-sync/spec/FileCrash.tla`, an end at any moment that
loses what was not saved, and `Restart` in `FilePages.tla`, which starts with all
records saved. Spec candidate: a quit step in `FileCrash.tla` that waits for the
last write.
