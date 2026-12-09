---
id: 2026-12-09-secret-op-param-stored-verbatim-in-operation-log
date: 2026-12-09
gap: ORACLE
secondary: null
model: none
status: FIXED
summary: >-
  The local operation log stored every param of an executed op as given, so a
  credential param (the pairing invite of `pair_with_owner`, the share ticket
  of `accept_shared_subtree`) sat in the `operation` table, readable by any
  local SQL reader.
---

## Bug
Found by the verifier of #1618 in a code read, outside a test. Card #1784.
After `device.pair_with_owner` or `tree.accept_shared_subtree`, the
`operation` row of that op held the invite or the ticket in its `operation`
JSON column. MCP `execute_raw_sql` and every other local reader of the
database could read it.

## Root cause
The dispatcher hands every observer a copy of the op's params
(crates/holon/src/api/operation_dispatcher.rs, `params_for_observer`), and
`OperationLogObserver` serializes that copy and the inverse into the
`operation` and `inverse` columns (crates/holon/src/core/operation_log.rs,
`log_operation`). No descriptor said that a param is a credential, so the log
had nothing to tell a credential from a block id. Both ops are irreversible,
but an irreversible op still gets its row.

## Missing piece
An invariant. The two-instance PBT drives both production ops
(crates/holon-integration-tests/tests/two_instance_composed_pbt.rs, the
pairing and mount helpers; the `SharePage` step of the shared model), so the
interaction was generatable (COVERAGE: no). No invariant read the `operation`
table after a pair or ticket step (ORACLE: yes, a check would have gone red).

## Remedy
- A credential param is declared by its type at the op signature
  (`holon_api::Secret`); the op macro carries the mark into the descriptor
  (`OperationParam::secret`).
- The dispatcher hands its observers the op and its inverse with every marked
  param replaced by `holon_api::REDACTED`, by the descriptor of each op, so
  the operation log stores the marker in both columns. Rows written before
  are rewritten once when the dispatcher boots, with a logged count.
- `TwoInstanceHandle::assert_no_logged_operation_holds` runs after every pair
  and ticket step on both instances; the operation-log PBTs in
  crates/holon/src/core/operation_log.rs cover drawn marked and unmarked
  params at the dispatch boundary and in the stored-row rewrite.
