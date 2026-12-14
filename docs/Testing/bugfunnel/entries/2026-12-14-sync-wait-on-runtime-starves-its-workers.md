---
id: 2026-12-14-sync-wait-on-runtime-starves-its-workers
date: 2026-12-14
gap: ENVIRONMENT
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  With two tokio workers the keystone hangs at 0 % CPU: every worker sits in a
  synchronous wait for a query future that only a free worker can drive.
---

## Bug
Found by the measurement round of the card that gives each keystone case a
small worker count: a 2-worker run of `hand_authored_keystone_regressions`
stood still for 1 h 26 min at 0 % CPU. The `sample` stacks
(`target/1852/w2-hang-sample.txt` in the lane) name `ReactiveEngine` and
`watch_query` under `live_query_build`; the test thread waits in the
harness's `Runtime::block_on`.

## Root cause
- Five synchronous call sites waited for an async call on the app runtime
  with `thread::scope` + a bridge thread that ran `Handle::block_on`, and the
  caller blocked in `join()`:
  - `crates/holon-frontend/src/reactive.rs` (`watch_query`, `list_templates`,
    `resolve_block`)
  - `crates/holon-app/src/headless_builder_services.rs` (`watch_query`)
  - `frontends/gpui/src/render/builders/live_query.rs` (`resolve_block_path`)
- A caller on a tokio worker keeps that worker blocked in `join()`. With K
  such callers on W workers and K ≥ W, no worker is left to drive the futures
  the bridge threads wait for: a deadlock without a panic or a timeout.

## Missing piece
- Litmus (ENVIRONMENT): the failing path runs in the keystone, but the
  keystone ran with as many workers as cores, so K ≥ W never occurred. Only
  a 2-worker runtime reaches the state.
- Litmus (COVERAGE): the interactions that trigger it are already generated;
  no transition is missing.
- Model: no `Models:` line names these functions. A spec does not pay off:
  the defect is a resource bound (free workers), which the W = 2, K = 2 PBT
  on the helper checks directly.

## Remedy
- One helper, `block_on_runtime` in `crates/holon-api/src/bridge_thread.rs`,
  replaces the six bridge threads (the five frontend sites and
  `BlockCellRegistry::arm_text_undo`).
- On a thread of a multi-thread runtime it waits in `block_in_place`, so a
  worker hands its core away.
- Every other caller keeps the bridge thread, so no caller gets a new panic.
  A current-thread runtime that waits on its own future still hangs; that
  case stays out of scope.
- A red-first PBT draws W workers and K ≥ W concurrent synchronous waits,
  with W = 2, K = 2 as a fixed example; it hangs on the old pattern and ends
  with the helper.
- The keystone runs with 2 workers in the next card of the stack, so the
  environment that found the hang becomes the gate's environment.
