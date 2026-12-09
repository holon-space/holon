---
id: 2026-12-09-share-worker-outlives-session-stop
date: 2026-12-09
gap: ENVIRONMENT
secondary: COVERAGE
model: UNMODELLED
spec: docs/Testing/ModelChecking/ShareStopWorkers.tla
status: FIXED
summary: >-
  After a session stop in the same process, the share's save and sync workers
  of the stopped session wrote the share snapshot again, so a snapshot the next
  boot had quarantined loaded at a later boot and an edit under the mount of a
  failed load was accepted with no failure shown.
---

## Bug
The boot property `share_mount_boot_keeps_writeback_running`
(`crates/holon-integration-tests/tests/boot_suite/share_mount_boot_writeback.rs`)
went red in its static case and in some generated draws: "boot 1: edit 0 ...
under the mount of a failed load was accepted". Its known-red row
`share-stop-resaves-quarantined-snapshot` was widened twice by gate reds
(a draw with no live edit, a draw with the failed load at boot 1) before the
mechanism of those draws was traced.

## Root cause
- `stop_session` (`crates/holon-app/src/session.rs`) stopped the boot's tasks
  and the store, but not the per-share workers of `LoroShareBackend`. A worker
  ends only when its `DebouncedCommitWorkerHandle` drops, and the session's
  container keeps the backend alive.
- Both per-share workers write `shares/<id>.loro` from the old session's
  in-memory document: the save worker after 150 ms, the sync worker as the
  save-before-push of `sync_with_peers` after 500 ms.
- Trace (temporary log lines at both write points, doc pointer per session):
  the stop returns, the snapshot is corrupted, the next boot quarantines it,
  then "pre-push save writes snapshot" with the stopped session's document
  makes the file valid again; the boot after it loads the share and accepts
  the edit. The widened draws are the same write: it lands either after the
  quarantine (the boot after next accepts) or between the corruption and the
  next load (that boot accepts).

## Missing piece
- Environment: the late write races the next boot's share load. The generated
  draws reach it only when the boot is slow enough (gate load), so they were
  red in gate runs and green alone.
- Coverage: the keystone cannot draw a restart over a store with a share mount
  (`SharePage` only in two-instance mode, `Reboot` off by default).
- Model: no spec anchored `stop_session` or a session restart. `PeerHeal.tla`
  anchors `spawn_sync_worker` and `sync_with_peers`, but it has one session and
  no stop, so it cannot reach a worker that outlives its session.

## Remedy
- `DebouncedCommitWorkerHandle::stop` flushes a pending commit and joins the
  task; `cancel` drops it and joins the task.
- `LoroShareBackend::stop_workers` stops every share's save worker with a
  flush; it cancels and joins the sync and projection workers and the
  rehydrate sync kicks, as a sync dials peers that may never answer. It names
  the share of a failed stop. `stop_session` calls it; a killed session
  cancels every worker.
- The boot property waits for the stopped session's workers before the next
  boot, so a late write always lands on the snapshot that boot loads; three
  static examples replay the widened draws.
- `crates/holon-loro` properties stop a worker inside its debounce window and
  inside its write, and a share backend inside each worker's debounce window,
  also with a pending sync to an unreachable peer.
- `docs/Testing/ModelChecking/ShareStopWorkers.tla`: TLC finds the restored
  quarantine on the `today` design and holds on the `fixed` one.
