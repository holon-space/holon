---
id: 2026-12-16-edit-in-holon-writes-over-a-refused-file
date: 2026-12-16
gap: COVERAGE
secondary: null
model: SPEC-COVERAGE
spec: docs/Testing/ModelChecking/ShareBootWriteback.tla
status: FIXED
summary: >-
  After Holon refuses a saved file, the next edit of that page in Holon writes
  over the file: the user's saved text is gone, and the notice is gone too.
---

## Bug
The user saves a page file that the org adapter refuses, for example with a
priority in the headline and another one in the drawer. Holon leaves the file
alone and raises a notice. The user then edits the page in Holon. Holon writes
the page from its store over the file and removes the notice. Found by a probe
of an agent on a booted app, with and without Loro, not by a test.

## Root cause
- A refused read records the bytes of the file as `Base`, with the mark
  `refused-read` in `Base.authority` (`catch_up_ingest` in
  `crates/holon-filesystem/src/file_sync_controller/writeback.rs`).
- The mark is not the hash of a store text, so `CatchUpWrite` was enabled at
  once. The quarantine stopped that write, but the stopped write returned
  `Base` with the hash of the store: the mark was gone.
- The next edit found disk equal to `Base` and no mark. `catch_up_write` took
  this for "the user put the file back to its Base", lifted the quarantine and
  wrote.
- 120bf10e6c4 (2026-12-10) added this exit of the quarantine for files of a
  share. ac73512c453 (2026-12-12) made it ask for the mark, which holds for the
  first write only.
- A rename of the page in Holon loses the text by another way: Holon writes a
  file with the new name from its store and removes the refused file. After a
  restart the page has two files instead. The rename did not ask whether the
  old file is refused, and a boot did not know the page of a refused file.

- A file that is refused because it names two page ids is written over in the
  same way, before any restart. With the write stopped, a restart shows one
  more hole: the `file` row names the first id, so the boot cannot give the
  refused file to its page. The page has no mark then, and an edit made in
  Holon while the file was refused is not written after the correction.

## Missing piece
- Litmus COVERAGE (can a test generate it?): no. The tests of the two commits
  refuse a file of a share and then put it back to its Base. No test saved a
  file that the adapter refuses and then changed the store two times, and the
  keystone has no step that saves such a file.
- Litmus ORACLE (would an invariant find it?): no test compared the bytes of a
  refused file before and after a step of Holon.
- Model: `ShareBootWriteback.tla` names `catch_up_write`, but it has no refused
  read, so it cannot reach this state.

## Remedy
- `CatchUpWrite` is not enabled while `Base.authority` is `refused-read`
  (`store_moved` in `crates/holon-filesystem/src/writeback_net.rs`). Only a read
  of other file content, or the file being gone, ends the refusal.
- The mark ends with the refusal, also when the read owes no write or runs
  outside the net (`mark_once_readable` and `settle_ingest`). Without this the
  repair would add a page that stops writing without a notice.
- The page of a file that becomes readable after a restart gets one confirming
  write, also when the boot could not tell its page (`readable_again`).
- While the file is refused, each edit in Holon asks for one read of it, so a
  correction that the file watcher lost is found.
- `RefusedFile.tla` models the refused read, the stopped write and the restart.
  The old step violates `RefusedTextKept` and `NoUserTextLost`; the repair holds
  both, and `WaitingEditWritten`.
- A rename in Holon waits while the file of the page is refused: no new file
  and no removal (`refuses_projection_change` in
  `crates/holon-filesystem/src/file_sync_controller.rs`). The read that ends
  the refusal moves the file. A boot takes the page of a refused file from its
  `file` row.
- Net: `converged_is_the_file_and_the_store_agreeing_with_nothing_owed` draws a
  refused read and asserts that no write is asked for over its text.
- Controller: `a_refused_file_waits` draws the reason of the refusal, the edits
  and the end.
- Booted app: `a_refused_file_keeps_its_text_with_loro` and
  `a_refused_file_keeps_its_text_without_loro` add moves between pages,
  renames of the page and of its parent, and restarts.
- Keystone: not extended. The refusal is a property of one file and its page,
  and the booted-app test drives the same production wiring.

## Known limit
- When the correction and Holon change the same note, the titles merge without
  Loro. With Loro the text of the file replaces Holon's edit without a notice.
  This is so on every page, also one that was never refused, and before this
  repair too (job c1940.nextest.20261216T145047Z). The property of the booted
  app was red on it (job c1940.nextest.20261216T144223Z); it now permits this
  one state and counts it.
- Before the repair the text of the file was lost in this case. Now it stays.
