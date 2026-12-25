---
id: 2026-12-24-a-page-file-that-comes-back-loses-its-lines
date: 2026-12-24
gap: COVERAGE
secondary: null
model: UNMODELLED  # spec: holon-work#2118
status: PARTIAL
summary: >-
  When the file of a page goes and later comes back, as `git checkout` to
  another branch and back does it, Holon takes the page back with its title
  only and removes all lines from the file, without a notice.
---

## Bug

Found by an agent with a script that drives a whole Holon (holon-work #2118).

1. `Notes.org` is there when Holon starts.
2. The file goes. Holon takes the page out of the store.
3. The same file comes back.

The page in Holon and the file then hold only the header. No conflict copy and
no notice names the loss. With one changed line there is a copy with the whole
text and a notice that names only this line. A restart between the steps does
not help.

## Root cause

- `on_file_deleted_unsettled` (`crates/holon-filesystem/src/file_sync_controller.rs`)
  took the page out, but the base of the file stayed: in memory
  (`booted_base_hash`) and in the row of the file.
- The next ingest of the path read this base. A line that is in the base and
  not in the store counts as deleted in Holon, so Holon deleted each line from
  the file.

## Missing piece

- Could a test generate it? No. The property tests of the file sync delete a
  file, but no test put a file back at the path of a page that had left the
  store.
- Would an invariant have flagged it? Yes. "Each line that the user puts in a
  file is in the store" is red for it.

## Model

No `Models:` line names the deletion of a file. `ShareFileBase.tla` says
"Not modelled: deletes and moves". The hand-over is between the writes "the
base ends" and "the page leaves the store", with a stop or a new file between
them.

## Remedy

- Done: the base ends, in the row and in memory, before the first block leaves
  the store and before Holon removes a file. A start ends the base of each path
  that has no file and no page.
- Done: `crates/holon-orgmode/tests/a_returned_file_keeps_its_lines.rs` draws
  who deletes the page, when the file comes back, its text, a stop after each
  write, and a row write or a flush that fails.
- Open in holon-work#2118: the spec `ReturnedFile.tla` with a replay that is
  red on the design before the repair.
- Done in `2026-12-25-a-shared-page-leaves-the-share-when-its-file-goes`: the
  file of a shared page.
