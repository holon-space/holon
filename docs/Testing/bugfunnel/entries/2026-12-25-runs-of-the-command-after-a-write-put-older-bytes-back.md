---
id: 2026-12-25-runs-of-the-command-after-a-write-put-older-bytes-back
date: 2026-12-25
gap: ENVIRONMENT
secondary: ORACLE
model: UNMODELLED
status: FIXED
summary: >-
  Holon started the user's command after each file write beside the runs that
  still worked. With `jj new` as the command, older bytes came back into the
  files, and Holon took them in as an outside save without a notice.
---

## Bug
Found in real use of a vault whose `hooks.post_org_write` is `jj new`: newer
text was gone without a notice. A script outside Holon showed the cause: with 4
runs of `jj new` at once the page held older bytes in 10 of 40 rounds, with one
run at a time in 0 of 40.

## Root cause
`FileSyncController::run_post_write_hook`
(`crates/holon-filesystem/src/file_sync_controller.rs`) spawned one process per
write and waited for none. With the setting `snapshot.auto-update-stale=true`, a
`jj` run that finds its working copy stale writes the files anew from what
another run recorded, which can be older than the last write. It came only when
a file of the repository changed during the runs (here the error text of the
runs, kept in the vault), and never without the setting.

## Missing piece
ENVIRONMENT: no test rig sets a command after a write, so no test had another
program that writes into the vault because Holon wrote. ORACLE: a failed run
was only a line in the log.

Model: no spec names this function. A spec does not pay off: the hand-over is
one transition with two inputs, and the drawn test covers its orders.

## Remedy
`PostWriteCommand` (`crates/holon-filesystem/src/post_write_command.rs`): one
run at a time, one more run after writes during a run, and a notice for a failed
or very long run. Tests in
`crates/holon-filesystem/src/file_sync_controller/post_write_command_tests.rs`:
the drawn test with an example command, and one with real `jj`.
