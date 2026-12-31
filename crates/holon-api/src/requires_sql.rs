//! The `:REQUIRES:` eligibility fragment: a block qualifies only when EVERY
//! requirement row of it resolves to a done block.
//!
//! A correlated `NOT EXISTS` cannot express this: an unresolvable
//! `required_id` yields no join row, which reads as SATISFIED. The quantified
//! form is a per-block aggregate, so it splits around the query's WHERE clause:
//! the joins into the FROM, the grouping after it. Both halves are required
//! together.
//!
//! The LIVE copies are the vault's two now-query source blocks: the page's
//! `now-query::src::0` and the tool's `now-for-agent::src::0`, which adds the
//! agent params.

use crate::types::TaskState;

pub const REQUIRES_DONE_JOINS_SQL: &str = "LEFT JOIN block_requires br ON br.block_id = b.id\nLEFT JOIN block bl ON bl.id = br.required_id";

/// See [`REQUIRES_DONE_JOINS_SQL`]. `required_id` is NOT NULL, so a dangling
/// requirement still counts on the left; the equality holds because a
/// requirement that resolves to a done block is a resolved one, so
/// `count(all) = count(done)` means every requirement resolves AND is done.
pub fn requires_done_having_sql() -> String {
    let done = TaskState::is_done_sql("bl");
    format!("GROUP BY b.id\nHAVING count(br.required_id) = sum(iif({done}, 1, 0))")
}

/// Each task with what the target of each of its requirements is: one row per
/// requirement, or one with a NULL `required_id`. `target_id` is NULL when the
/// target does not exist, `target_state` when it is no task. One query, so that
/// a watch shows a task and its targets at the same commit; no column `id`,
/// because a watch takes rows with the same `id` as one row.
///
/// `looks` finds the task of each requirement in round 0 and its target in
/// round 1. It is recursive because only a recursive arm seeks `block` by id
/// when the view is made; other joins compare each task with each block. Its
/// filter is a CASE because from an OR the engine derives a filter on `round`,
/// and then each later change reads all of `looks`.
pub const TASKS_WITH_TARGETS_SQL: &str = "\
WITH RECURSIVE looks AS (
    SELECT br.block_id AS look_id, br.required_id, 0 AS round,
        NULL AS task_id, NULL AS parent_id, NULL AS sort_key, NULL AS content,
        NULL AS task_state, NULL AS task_state_category,
        NULL AS target_id, NULL AS target_state
    FROM block_requires br
    UNION ALL
    SELECT l.required_id, l.required_id, l.round + 1,
        CASE WHEN l.round = 0 THEN b.id ELSE l.task_id END,
        CASE WHEN l.round = 0 THEN b.parent_id ELSE l.parent_id END,
        CASE WHEN l.round = 0 THEN b.sort_key ELSE l.sort_key END,
        CASE WHEN l.round = 0 THEN b.content ELSE l.content END,
        CASE WHEN l.round = 0 THEN json_extract(b.properties, '$.task_state') ELSE l.task_state END,
        CASE WHEN l.round = 0 THEN json_extract(b.properties, '$.task_state_category') ELSE l.task_state_category END,
        CASE WHEN l.round = 1 THEN b.id END,
        CASE WHEN l.round = 1 THEN json_extract(b.properties, '$.task_state') END
    FROM looks l LEFT JOIN block b ON b.id = l.look_id
    WHERE CASE WHEN l.round = 0 THEN json_extract(b.properties, '$.task_state') IS NOT NULL ELSE l.round = 1 END
)
SELECT task_id, parent_id, sort_key, content, task_state, task_state_category, required_id, target_id, target_state
FROM looks WHERE round = 2
UNION ALL
SELECT b.id, b.parent_id, b.sort_key, b.content, json_extract(b.properties, '$.task_state'),
    json_extract(b.properties, '$.task_state_category'), NULL, NULL, NULL
FROM block b
WHERE json_extract(b.properties, '$.task_state') IS NOT NULL AND b.requires = '[]'";
