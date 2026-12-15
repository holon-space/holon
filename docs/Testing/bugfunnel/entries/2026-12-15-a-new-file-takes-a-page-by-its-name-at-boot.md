---
id: 2026-12-15-a-new-file-takes-a-page-by-its-name-at-boot
date: 2026-12-15
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  After a restart, a file without an id took the page that has its name,
  although another file declares that page, and the blocks of the page left the
  store.
---

## Bug
While Holon is closed, the user gives the page's file another name and writes
a new `Notes.org` without an id, or adds a file whose name differs from the
page's only in its spacing. The next start read the new file as the page's
text: the blocks of the page left the store and stayed only in the page's own
file, which Holon refused with DUPLICATE DOCUMENT ID. In a running session the
same new file is refused and nothing is lost. Found by a code review, not by a
test.

## Root cause
- A file without an id finds its page by its name chain, and it was refused
  only when `doc_home` named another file. `doc_home` is empty at a start until
  each file is read, so the file that the scan read first took the page.
- The other two statements about a page's file were not asked: the `#+ID:` that
  another file declares, and the page that a `file` row records. A row with an
  empty content hash was skipped before its document was read.
- Holon itself made such second files: `doc_id_to_path` asked the title for the
  path of a page whose file has another name. The write went to the title's
  file, which then became the page's home, and the user's file was refused.
- With two files for one page, Holon wrote the page over the file that its own
  notice called "NOT ingested", and the text of that file was lost.
- A copy of the page's file that sorts before it is enough: without Loro, the
  user copies the file while Holon runs and adds a line to each of the two. The
  next start read the copy as the page's file and wrote the page over the
  original. The line in the original was lost, also when nothing was edited in
  Holon.
- A file that became the page's text took away each block that it lacked,
  without a look at whether an edit in Holon had ever reached a file. The text
  was in no file, no copy and no notice.
- A file that gets the id line of another page became that page's file, and a
  later edit of the old page was written over it.

## Missing piece
- Litmus COVERAGE (can the tests generate it?): no. No generator wrote a file
  without an id under a page's name between two sessions, and none drew the
  order in which a start reads the files.
- Litmus ORACLE (would an invariant find it?): yes, "no block leaves the store
  unless the user deletes it" fails on the first such start.
- Why the model checking did not find it: the defect is the answer to "whose
  page is this file?", given at the read of one file inside one component. No
  other component takes part, so there is no hand-over to model. The read order
  of the files is an input, and the property test draws it.

## Remedy
- At a start, a file without an id that names an existing page waits until the
  scan has read every other file (`IngestOutcome::WaitsForScan`,
  crates/holon-filesystem/src/file_sync_controller.rs). No file is read twice.
- `rival_for_named_page` then asks, in this order: the home of this session, a
  file on disk that declares the page, a file on disk that its row records for
  the page. With a claimant the file is refused as in a running session. A claim
  that cannot be read refuses the file too, with the reason.
- One page has one recorded file: `persist_file_projection`
  (crates/holon-app/src/turso_seams.rs) takes the page away from each other row
  in the transaction that records it, also when Holon sees the file renamed.
- Two rows of an older database: the page is the one file that holds the bytes
  of its own row. Otherwise, and when nothing is recorded for several files of
  the name, Holon reads none of them and writes the page to no file. The files
  keep their bytes, no block leaves the store, and each notice names the page and
  all the files. The user puts the page's `#+ID:` line into the right file, or
  renames the others. Then that file is read in the same session.
- A file without an id on the page's recorded path takes the page at once, also
  beside other files with the page's name. It gets its id line back.
- `keep_unheld_texts` saves the page as Holon has it as a conflict copy, with a
  notice, before a read takes away a text that only Holon has. Two reads do
  that. First: a file that is not the recorded one becomes the page's text and
  lacks a text of the page. Second: a file lost a block that was edited in Holon
  after the file was last written.
- The store changes only when the copy is on disk. If the copy cannot be
  written, the file waits, and the notice names the failed write. The user saves
  the file again or starts Holon again. On a read-only file system Holon does
  not try again before that.
- The first case makes one copy too when the user renamed the page's file and
  edited it, although nothing was changed in Holon: that file has no Base yet.
- A file that Holon refuses stays the file of its page, also after a restart: an
  edit in Holon waits for it and goes to no second file. When two refused files
  declare the page, none of them is its file.
- `doc_id_to_path` gives the recorded home of a page. The title decides only for
  a page that has no home. This is a read; no write moves the home any more.
- A page whose file became the file of another page has no file. Holon writes to
  neither file, and a notice names the page and the file, also after a restart.
  The page gets a file again when the user gives it another title.
- The user deletes the last file that waited to be the page's: the page gets its
  file again in the same session (`on_file_deleted`).
- The DUPLICATE DOCUMENT ID notice calls the refused file a copy only when it
  had the same text. Else, and when Holon cannot compare, the notice says that
  the file can have text that is not in Holon, and to compare before deleting.
- Not repaired here: a vault in which an earlier Holon wrote a second file, and
  the user then writes over that file. The page can lose its blocks: #1930.

## Tests
- `a_file_without_an_id_takes_no_claimed_page::a_file_without_an_id_takes_no_claimed_page`
  (crates/holon-orgmode/tests/sync_controller_mutation_pbt.rs): it draws what
  happened to the page's file, the new files and their ids, the read order, the
  recorded rows (none, one, two), the edit during the wait, the way the user
  ends it, and restart or no restart. It fails when a run does not reach a choice with no row and a choice
  with two rows.
- `a_document_is_recorded_for_the_last_file_that_recorded_it`
  (crates/holon-app/tests/file_row_document_id.rs): the real statements, with
  rows of an older database and with a write that the database refuses halfway.
- `new_file_under_a_moved_pages_name`
  (crates/holon-integration-tests/tests/boot_suite): the assembled app, each
  case. It also fails when Holon writes a second file for the page.
- `several_files_with_one_pages_name_wait_for_the_users_choice`
  (the same suite): the assembled app with several files of the name and nothing
  recorded, with and without Loro. The ways out: other names for the others, the
  page's id line in one file in the session or at the next start, deleting all.
- `the_chosen_file_gets_the_page_and_the_other_file_keeps_its_text` (the same
  suite): the page was changed in Holon during the wait.
- `two_files_with_one_page_id_lose_no_text`,
  `two_files_with_one_page_id_and_one_base_lose_no_text`,
  `two_files_with_one_page_id_and_one_text_recorded_lose_no_text` (the same
  suite): two files that declare one page, with the rows of an older database,
  and what the notice tells the user to do.
- `a_pages_file_follows_its_page` (the same suite): a page renamed or moved in
  Holon takes its file along, and a file that the user renames stays the page's.
- `a_page_keeps_its_file_without_its_id_line` (the same suite): the user takes
  the id line out, with and without a second file of the name, before and after
  the file scan.
- `a_file_on_the_recorded_path_is_the_pages` (the same suite): other files have
  the page's name. The page has no edit of its own, or one that its file never
  got, because the disk took no writes or because Holon ended abruptly.
- `a_copy_only_for_text_that_only_holon_has` (the same suite): the changes that
  need no copy make none, and each write of the start fails in turn.
- `a_file_moved_outside_loses_no_text` (the same suite): a search over lists of
  moves, edits in Holon, edits in files and restarts. Each text of the user is
  in the store or in a file that a notice names. A copy with a new line in both
  files runs as fixed cases too, and so does a file that became another page's.
- `a_page_keeps_its_blocks_and_its_own_lines` (the same suite): the page keeps
  its blocks and has only its own lines, also when Holon refuses the file that
  took the place of the page's file.
- `a_block_deleted_in_the_file_keeps_the_change_the_file_never_had`
  (crates/holon-orgmode/tests/a_registered_mount_file_takes_edits_after_boot.rs):
  a block changes in Holon and the user deletes it in the file, while Holon runs
  or is closed. The change is in one copy; without a change there is no copy.
- Two files that exchange a part of their blocks: not drawn here (#1934).
- Keystone: not extended. The property sits on the lowest layer that sees the
  read order.
