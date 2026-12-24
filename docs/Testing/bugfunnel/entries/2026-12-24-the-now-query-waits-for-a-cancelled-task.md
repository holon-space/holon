---
id: 2026-12-24-the-now-query-waits-for-a-cancelled-task
date: 2026-12-24
gap: ORACLE
secondary: COVERAGE
model: none
status: PARTIAL
summary: >-
  The now-query kept a task waiting for a requirement that was CANCELLED, CLOSED or done by a keyword of its page,
  while the task ranking freed the same task; the test oracle had the same rule, DONE only.
---

## Bug

Found by reading the code. The SQL for `:REQUIRES:` counted a target as done only when its keyword was `DONE`, and it
did not read `task_state_category`. The ranking (`rank_tasks`) reads the category first and then takes DONE, CANCELLED
and CLOSED as done. So a task could be ranked and be absent from the now-query at the same time.

## Why the tests did not find it

- The view tests drew only TODO and DONE for a target.
- The evaluator in `pbt/query_ast.rs`, the oracle for the SQL, also compared with `DONE`.
- No test compared the now-query with the ranking.

## Fix

- `TaskState::from_stored` and `TaskState::is_done_sql` hold the one rule; the ranking, the SQL fragment, the text of
  `now_for_agent` and the oracle take it from there.
- Tests: `sql_done_rule_equals_task_state` and `the_now_query_and_the_ranking_free_the_same_tasks`, one case per stored
  state.

Still open: the two now-query blocks in the vault hold a copy of the old SQL until a person replaces it.
