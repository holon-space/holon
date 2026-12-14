---
id: 2026-12-14-the-vault-state-folder-takes-names-it-did-not-make
date: 2026-12-14
gap: COVERAGE
model: none
status: FIXED
summary: >-
  Holon used each name in its state folder `<vault>/.holon` as its own file or
  folder, whatever kind that name had, so a name of another kind made by
  another device took Holon's writes and its cleanup of old bases.
---

## Bug
The vault is written by other devices too, and Holon's state folder lies in
it. The writer lock, the bases, the kept copies and the database marker used
`.holon`, `writer.lock`, `bases`, `kept` and the files below them without a
look at what kind of name was there. Found by a code review, not by a test.

## Root cause
- `VaultLock::acquire` made `.holon` with `create_dir` (an existing name of any
  kind was accepted) and opened `writer.lock` with `create(true)`, then cut it
  and wrote the holder record.
- `BaseSidecars` made `bases` in `.holon` with `create_dir_all`, asked `exists`
  (false for a name whose target is missing) and swept every unclaimed file of
  the folder, whatever its name.
- `keep_copy` and `write_marker` made their folders with `create_dir_all`;
  `write_marker` wrote with `std::fs::write` and `read_marker` read the name
  whatever its kind.

## Missing piece
- No generator drew the kind of a name in the state folder: every test made
  `.holon` itself, as a real folder.
- Litmus COVERAGE (can the tests generate it?): no, no test planted a name of
  another kind there.
- Litmus ORACLE (would an invariant find it?): no oracle compared the files
  around the vault before and after Holon ran.

## Remedy
- One function (`StateDir`, crates/holon-filesystem/src/state_dir.rs) gives a
  folder of the state folder: each part is checked with the new port method
  `entry_at` before it is made, and made alone. A part of another kind is
  refused with its path.
- The lock is made with `create_new`, else checked and opened without cut, and
  the opened file is compared with the checked one. The start is refused with
  the path when `.holon`, `writer.lock`, `bases` or `kept` is of another kind.
- The bases, intents, kept copies and the marker go through `StateDir`; the
  sweep removes only names of its own form.
- PBTs on the real file system draw each kind for each name and compare the
  files around the vault before and after:
  `acquire_changes_only_its_own_files_and_refuses_what_is_not_real`,
  `the_bases_change_only_their_own_files_in_a_real_folder`,
  `each_part_of_the_state_folder_is_checked_before_it_is_made`,
  `a_kept_copy_lands_only_in_real_folders_of_the_state_folder`,
  `the_boot_reads_and_sweeps_only_real_folders_of_the_state_folder`,
  `a_refused_kept_copy_keeps_each_save_of_the_user`,
  `the_guard_changes_only_its_own_marker_in_a_real_state_folder`.
- Keystone: not extended. These tests sit on the lowest layer that sees the
  names, on the real file system.
