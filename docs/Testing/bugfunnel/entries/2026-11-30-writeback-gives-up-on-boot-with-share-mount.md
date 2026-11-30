---
id: 2026-11-30-writeback-gives-up-on-boot-with-share-mount
date: 2026-11-30
gap: COVERAGE
secondary: ENVIRONMENT
model: UNMODELLED
spec: docs/Testing/ModelChecking/ShareBootWriteback.tla
status: FIXED
summary: >-
  After a restart with an existing share mount, org-writeback gave up for the
  life of the process ("Edits are not reaching disk"): its stream read the
  mount's children before the share document was loaded.
---

## Bug
Martin's Android dev app showed "Edits are not reaching disk — org-writeback
gave up after 4 restarts" on every boot after he shared a page. Found during
the device checks of lane #1409 (lane-1585 `target/jobs/c1409.device-check.*`);
card #1623.

## Root cause
- The org-writeback stream starts when `FileSyncStarted` resolves in phase 1
  (`crates/holon-app/src/turso_seams.rs:1177` →
  `crates/holon-orgmode/src/di.rs:1164`).
- The share rehydration runs only in post_ready, after the org scan, when
  `LoroSyncControllerHandle` resolves (`crates/holon-app/src/wiring.rs:904` →
  `crates/holon-loro-wiring/src/loro_module.rs:524`).
- The seeding `home_by` fold reads the mount's children
  (`BlockCellRegistry::live_children` → `LoroBackend::list_children`), and
  `route_through_mount` refuses while `get_shared_doc` gives None
  (`crates/holon-loro/src/loro_backend.rs:3405-3417`).
- The supervisor restarts without delay and stops after 3 restarts in 60 s
  (`crates/holon-api/src/live_data/supervision.rs:47-50`), so 4 deaths in
  100-325 ms spend the budget before the rehydration ends (device logs:
  "rehydrated 1 shared subtree(s)" 70-250 ms after "GIVING UP").

## Missing piece
- Coverage: no test restarts with an existing share mount and then checks that
  edits reach the org files.
  - Litmus (coverage): the keystone draws `SharePage` only in two-instance mode
    and `Reboot` only under `HOLON_PBT_REBOOT=1`, so no default draw reaches a
    boot over a store with a mount.
  - Litmus (oracle): a case that reached the state would go red, since the
    org files would stop following the store.
  - `boot_suite/device_key_entry_boot.rs` boots twice with shares, but it
    checks no write-back.
- Environment (secondary): the order is fixed by the boot phases, but how many
  stream deaths fit before the rehydration depends on timing.
- Model: no spec anchors the supervisor's restart budget, the rehydration or
  `route_through_mount`; `HomeBySettle.tla` anchors the stream's spawn but
  says "A supervised restart (Supervised::Reset) is not modelled".

## Remedy
- The rehydration is the `SharesRehydrated` DI marker
  (`crates/holon-loro-wiring/src/loro_module.rs`). The `FileSyncStarted`
  provider resolves it before the org scan and the org-writeback spawn
  (`crates/holon-orgmode/src/di.rs`). No larger budget, no delay.
- A share whose document does not load gives a `RehydrationFailed` condition
  that names the mount and the document. `live_children` reads that mount's
  children from the SQL cache, so write-back of the other documents keeps
  running and edits under the mount are refused.
- `docs/Testing/ModelChecking/ShareBootWriteback.tla`: TLC finds the give-up
  trace on the "today" design and none on the "ordered" design.
- A boot PBT restarts with a share mount and checks the org files after edits
  under and outside the mount.
