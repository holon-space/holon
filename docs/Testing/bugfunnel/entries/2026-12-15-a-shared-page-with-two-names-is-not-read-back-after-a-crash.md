---
id: 2026-12-15-a-shared-page-with-two-names-is-not-read-back-after-a-crash
date: 2026-12-15
gap: COVERAGE
secondary: ORACLE
model: SPEC-COVERAGE
spec: docs/Testing/ModelChecking/ShareFileBase.tla
status: FIXED
summary: >-
  After a stop in the write of a shared page whose file has a second name, the
  next boot did not read the old text back, and a later write of a page could
  replace an exchange temp file that Holon had not read.
---

## Bug
- The write of a shared page moves the old page file to a temp path. A boot
  after a stop, and a hold exit, accept only a file with one name there. A
  page file with a second name was not read back, and the file sync of that
  process did not start.
- After a read of the temp path that failed, the next write of the page in the
  same process staged its text over that temp file.
- A boot that found the Base on the page removed the Intent and did not look at
  the temp path.
- A hold exit read the file once for the kept copy and once more for its write,
  so it replaced a save between the two reads with no copy of it. It looked the
  write path up by the page's name: after a peer renamed the held page, the
  exit replaced another file of the user at the new name.
- A new title from a peer moved a held file: its unread save was replaced by
  the render and the hold was gone. A peer's delete of the page removed the
  held file.
- When the swap back, the kept copy or the removal of the temp file failed, the
  write did not end. Holon's own text on the page could be read in as the
  user's, the save stayed at the temp path with no condition that named it, and
  a "publish it here" in that state could add its new blocks a second time.
- A boot beside an open write read a newer page text against one Base for all
  blocks: where the user had edited a block that the cut write changed, it did
  not say so for a shared page.
- After a stop in the write, a file that another program put at the temp path
  replaced Holon's text on the page, and no copy and no condition named that
  text. After the first write of a page that had no file, the component removed
  a file at the temp path and did not read it.
- The "held" condition stayed after the user deleted the held file or took the
  edit back, with no exit behind it.
- Found by code review while the rules of the exchange temp path were made
  stricter, not by a test.

## Root cause
- No durable record named the page file, so a boot could judge the temp file
  only by its number of names.
- `resolve_intent` (`crates/holon-filesystem/src/file_sync_controller.rs`)
  chose its result from the page text first, and some results did not read the
  temp path.
- `exit_hold` had no read of its own for the write: the write read the file
  again and derived its path from the page.
- An exchange that failed after its first swap had no state of its own: the
  session, the next write and the boot each guessed what was on the page.
- `materialize_page_identity_file` did not ask if the file is held.
- The condition, the quarantine and the token of a hold were cleared in
  different places.

## Missing piece
- Coverage: the harness
  `crates/holon-orgmode/tests/a_registered_mount_file_takes_edits_after_boot.rs`
  drew no page file with a second name, no save by rename, no refused read of
  the temp path, no stop in the write of a hold exit, no save between the
  read and the write of an exit, no failed swap back, copy or removal of the
  temp file, no file of another program at the temp path after a stop, and no
  new title or delete from a peer while the file is held.
- Oracle: no check said that a text at the temp path stays there until it is
  read in, kept, or known, and none compared the "held" condition with the
  exits that are possible.
- Model: `ShareFileBase.tla` had the exchange and the read of the old text as
  one step, no file had an identity, no other program could put a file with one
  name at the temp path, and its boot read the temp path where the
  code did not. The exit kept the text and took the write's text in one step,
  so no save could land between them. A swap back could not fail in it. The page has one name in the spec: a new
  title is only in the harness (SPEC-COVERAGE).

## Remedy
- The `file` row keeps the identity of the page file from before the exchange
  until the write ends. The running read, the boot and the hold exit use one
  rule at the temp path.
- A text at the temp path goes on the page only when the row records an
  exchange, and a file that is not the recorded one only after Holon's text is
  in a kept copy that a condition names.
- The boot reads the temp path before it ends the Intent, and a write starts
  only when the temp path is empty.
- An open write is one state. One function ends it, called by the next write,
  the next read and the boot, and a condition names the temp file until then.
- One read of the held file gives the exit its copy, its page and its write
  basis, and the write goes to that file. A new title waits until the hold has
  ended. The condition of a hold goes with the hold.
- The harness draws the missing cases. The spec has the steps of the exchange,
  the two steps of a hold exit, the second name and the record. `run.py` has a
  red design for each of: the text from the handle of before the exchange, the
  text read by path, a failed swap back that leaves Holon with the text of
  before the exchange, a refused read that keeps the text of before the exchange
  as the page's, a boot that empties the temp path without a read, a text with
  no recorded exchange that goes on the page, a replacement without a copy, and
  an exit that reads the page a second time for its write.
