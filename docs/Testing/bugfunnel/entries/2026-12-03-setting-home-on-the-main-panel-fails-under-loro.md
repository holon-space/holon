---
id: 2026-12-03-setting-home-on-the-main-panel-fails-under-loro
date: 2026-12-03
gap: FALSE-ALARM
secondary: null
model: none
status: FIXED
summary: >-
  The test driver set `:home:` with a partial `block.update`, which the Loro
  wiring serves as an upsert that needs `parent_id`; the property editor
  dispatches `block.set_field`.
---

## Bug
The lane of #1649 found it with a GPUI windowed check, and again with the
keystone tour over the `full_headless` wiring. A `SetHome` step failed before
Go Home ran: `block.update` on `block:default-main-panel` returned
"parent_id is required for block creation".

## Root cause
`SutNavHistoryWrite::apply_set_home`
(crates/holon-integration-tests/src/pbt/frontend_slice/components.rs)
dispatched `block.update` with only `id` and `home`. The Loro wiring forwards
`update` to its upsert `create`, which requires `parent_id`
(crates/holon-loro/src/loro_block_operations.rs:1869-1872 and :883-887). The
SQL wiring accepts a partial `update`, so the sql_only static examples passed.
The production property edit dispatches `block.set_field`
(crates/holon-frontend/src/user_driver.rs:828), which both wirings serve.

## Missing piece
- No product defect behind this failure: the driver used an op shape that the
  property editor never dispatches.
- Litmus COVERAGE: the keystone draws `SetHome` at weight 1, and its fixed
  examples ran only in the sql_only wiring
  (crates/holon-integration-tests/src/pbt/composed/static_examples.rs); the
  keystone tour now replays `SetHome` over the Loro wiring.

## Remedy
Fixed: `apply_set_home` dispatches `block.set_field`, and the keystone tour
(crates/holon-integration-tests/hand-authored-regressions/keystone-tour.ndjson)
replays `SetHome` over the `full_headless` wiring. Open question
for main: a partial `block.update` succeeds in the SQL wiring and fails in the
Loro wiring.
