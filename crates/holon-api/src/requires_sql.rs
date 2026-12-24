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
