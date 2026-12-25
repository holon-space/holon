---
id: 2026-12-25-an-edit-is-lost-when-a-kill-comes-before-the-first-base
date: 2026-12-25
gap: COVERAGE
secondary: null
model: UNMODELLED
status: PARTIAL
summary: >-
  An edit in Holon is lost, without a copy and without a notice, when Holon is
  killed before it wrote the file, the file had no merge base, and another
  program changed the file before the next start.
---

## Bug

Found by an agent in a rig that kills Holon after an edit (holon-work #1924).

1. The row of a file holds a hash and no base. A file is in this state when
   nobody changed it since an older version of Holon read it, or when its base
   could not be stored.
2. Holon starts and skips the file, because its hash is in the row.
3. The user edits a block. Holon is killed before it writes the file.
4. Another program changes the file. Holon starts again.

The block then says what the file says.

## Root cause

- `ingest_file` (`crates/holon-filesystem/src/file_sync_controller.rs`) returned
  at the skip and recorded no base. Only a write of the file recorded one.
- Without a base the next start cannot tell Holon's edit from old text, and the
  file wins.

## Missing piece

- Could a test generate it? No. The drawn stops came after Holon's edit. None
  came in the read before it, and no restart test had a file without a base.
- Would an invariant have flagged it? Yes. "Each change is in the page or in a
  copy that a notice names" is red for it.

## Model

The order matters: read, base, edit, kill, outside change. No spec models the
skip of a start or a row without a base. `ShareFileBase.tla` names
`ingest_file` for the file of a share, which always has a base. A spec does not
pay off: one process writes the base and the row one after the other, and the
test runs a stop before each of these writes.

## Remedy

- Done: the start that skips such a file records its base
  (`record_missing_base`).
- Done: `edits_after_the_first_read_of_a_file_outlive_a_start`
  (`crates/holon-app/tests/file_sync_text_merge_keeps_deletes.rs`) stops the
  first read before each write, then edits both sides and starts again.
- Done: `an_outside_save_after_a_kill_keeps_an_unsaved_edit`
  (`crates/holon-integration-tests/tests/org_suite/outside_edit_keeps_unsaved_edit.rs`)
  does the same with the whole app, with and without Loro.
- Open in holon-work#1935: the edit is still lost when the stop comes before the
  record of the base, or when the row names a base whose file is gone. The
  ignored `an_edit_beside_a_changed_file_without_a_base_is_kept` shows it.
