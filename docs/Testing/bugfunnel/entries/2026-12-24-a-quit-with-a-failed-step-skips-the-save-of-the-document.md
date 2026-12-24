---
id: 2026-12-24-a-quit-with-a-failed-step-skips-the-save-of-the-document
date: 2026-12-24
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  A quit after a background task got stuck or a share task panicked skipped the
  last save of the document and kept the vault locked, so an edit that the
  projection had not read yet was gone after the restart.
---

## Bug
Found by reading in the review of the device endpoint lane (holon-work #2096),
then shown by a test. No user report.

## Root cause
`stop_session` in `crates/holon-app/src/session.rs` returned at the first step
that failed. The steps after it did not run: the checkpoint of the document,
the close of the database and the release of the vault lock. An edit reaches the
document's log file only in a projection pass, so for an edit after the last
pass the checkpoint is the only save. `shutdown_session` also dropped the error
of the org write-back when a later step failed.

## Missing piece
Could a run in the keystone reach this state? No: no transition makes a watcher
hang or a share task panic before a quit. Would an invariant go red? Yes: the
edit is missing after the restart.

## Remedy
Every step of the quit runs, and the error names each step that failed. Covered
by `crates/holon-app/tests/quit_after_a_failed_task.rs` (a stuck watcher, a
panic, both, none) and by `a_refused_write_back_fails_the_shutdown_by_name`. The
model class is none: no other order of the same events saves the edit, because
the return at the first failure skips the save in each of them.
