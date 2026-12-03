---
id: 2026-12-02-disk-change-after-failed-read-never-read
date: 2026-12-02
gap: COVERAGE
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  A file that changed on disk after its read failed (or while the read ran) was
  never read again until restart, because every disk-change report wrote the
  same empty `DiskChanged` token.
---

## Bug
Found by the convergence generator of the write-back net PBT
(`writeback_net::tests::converge`) while it was extended to draw read outcomes;
the generator carried a `shortcut:` restriction that skipped a report while a
`DiskChanged` token was held, and drew a read overtaken by a catch-up report as
Done. A user who fixes a file after a read failure would see the fix ignored
until the next boot.

## Root cause
- The watcher shell (`FileSyncController::on_file_changed`), `record_base` and
  every effect that saw the file move wrote `DiskChanged` with empty content.
- An equal write is no change in the executor, and a failure mark is keyed by
  the content `ReadDisk` read. So a report over a held (failed) token changed
  nothing, and a report while `ReadDisk` ran left the same failure key after
  that read failed: `converged` stayed `ReadFailed` for a newer file.
- Red log: `target/lane-1477/red.log` of the lane (static example
  `FileChanges, Complete(Definite), FileChanges` → `ReadFailed`, model
  `ReadingDisk`).

## Missing piece
- Litmus COVERAGE: the generator could not draw a report while `DiskChanged`
  was held or while the read ran into a definite failure (its restrictions
  skipped them). With them drawn, the existing oracle (`converged` against the
  model) went red at once.
- Litmus ORACLE: had a case reached that state, the model comparison would have
  flagged it; no invariant was missing.
- Model: no spec anchors `ReadDisk` or the `DiskChanged` writers
  (`rg -n 'Models:' docs/Testing/ModelChecking/*.tla`). A spec does not pay off
  here: the converge PBT drives the executor itself over every order of
  reports and read outcomes.

## Remedy
- `DiskChanged{generation}`: `DiskGenerations` (crates/holon-filesystem/src/writeback_net.rs)
  raises a per-document counter on every observed change; the shell writes it at
  every `DiskChanged` writer. Not a hash, not a clock, never persisted.
- The `ReadDisk` guard reads the generation, so a failure mark holds for its
  generation only; `DiskChanged` is a register, so a catch-up's newer report
  replaces an unread one.
- The converge and stop generators draw reports in every state; the converge
  run settles the net after the steps.
