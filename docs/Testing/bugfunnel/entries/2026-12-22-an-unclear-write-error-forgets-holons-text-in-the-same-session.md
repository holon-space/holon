---
id: 2026-12-22-an-unclear-write-error-forgets-holons-text-in-the-same-session
date: 2026-12-22
gap: COVERAGE
secondary: null
model: SPEC-COVERAGE  # model work: holon-work#2115
spec: docs/Testing/ModelChecking/ShareFileBase.tla
status: PARTIAL
summary: >-
  After a write of a page file that failed without saying whether the new text
  landed, the next merge in the same session knows only the old base, so a save
  over Holon's text can delete a line that the user never deleted.
---

## Bug

Found in lane #1796 (holon-work #1796) by reading the code, in the review of
the repair for a save that lands between Holon's write and its read-back.

The forced case
`a_line_holon_moved_away_and_back_stays_after_an_unclear_write_error` shows it:

- Main (0012b7f3) loses line d in 3 of 3 runs. d is gone from the store and
  from every file. No conflict copy holds it and no notice names it, so the
  loss is silent.
- Lane #1796 keeps d in 3 of 3 runs, in the store and in the page file, beside
  the user's change.

The same case with a rename of the file (the same name with `_and_a_rename`)
has the same result: main loses d in 3 of 3 runs, the lane keeps it in 3 of 3.
No notice on main names d.

The order that loses a line:

1. Holon moves line d to another page and writes the old page's file without d.
   The write returns an error after the new text is on disk.
2. The user opens that text, changes another line and saves.
3. Holon moves d back before the file is read in.
4. The merge compares the save with the old base, which holds d. The save lacks
   d, so d counts as deleted by the user. No notice names it.

## Root cause

`replace_via_temp` (`crates/holon-filesystem/src/fs_port.rs`) renames the temp
file over the page and then syncs the folder. An error of that sync comes after
the new text is in place.

`note_exchanged` (`crates/holon-filesystem/src/file_sync_controller.rs`) records
such a write as `PageNow::Unknown` and keeps its Intent open. On main (0012b7f3)
the ingest passes the open Intent to `base_per_block` only when the base came
from the boot (`.filter(|_| !booted.is_empty())`). In a running session the
Intent is ignored.

## Missing piece

- Could a test generate it? No. No test let a write land and return an error
  while the session went on. Only the crash and restart orders were drawn.
- Would an invariant have flagged it? Yes. The end check of
  `crates/holon-orgmode/tests/a_change_in_holon_reaches_its_files_whole.rs`
  compares every line of the store and the files, and every notice.

## Model

`ShareFileBase.tla` anchors `replace_via_temp`, but its `Rename` step puts the
new text on disk, moves the Base and closes the Intent in one step. No step of
that write returns an error after the rename, so TLC cannot reach the new text
on disk beside the old Base in a session that goes on. The
state "a write that may have reached the disk" belongs to holon-work#2115, which
has to add the step of a write that lands and returns an error. Its replay of
the merge that knows only the old base must violate a property.

## Remedy

- Done in lane #1796: the ingest passes each undecided Intent to
  `base_per_block`, in a running session too.
- Open: the model step and its replay (holon-work#2115).
