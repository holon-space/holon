---
id: 2026-12-24-the-view-of-an-advice-rule-grows-with-the-square-of-a-tag
date: 2026-12-24
gap: ORACLE
secondary: ENVIRONMENT
model: none
status: PARTIAL
summary: >-
  The stored view of an advice rule keeps a row for each pair of blocks with a
  common tag, also when no block matches the rule, so the database file grows
  with the square of the most frequent tag.
---

## Bug
A look at the size of a used database showed that one advice rule filled most
of the file, although the rule had no result. Each write of a block with a
frequent tag is slow for the same reason. Found by an agent (#2155).

## Root cause
`synthesize_matview` (`crates/holon-advice/src/synthesis.rs`) joined
`block_tags` with itself on the tag, and joined the tests of the rule after
that. The engine runs the joins of a view in their written order and stores
each result that feeds a further join. So it stored all pairs.

## Missing piece
- Oracle: every test of the rule compared the result of the view. None counted
  the rows that the engine stores for it, so a drawn case with this state
  passes.
- Environment: no test had many blocks with one common tag.

## Remedy
- Both sides of the join are subqueries that hold only the matching blocks.
- `crates/holon-advice/tests/rule_view.rs` counts the stored rows for three
  store sizes and each kind of predicate
  (`the_stored_rows_follow_the_matching_blocks`,
  `a_rule_without_a_match_stores_no_pairs`), and compares the view with a plain
  query over drawn blocks, rules and restarts
  (`the_view_equals_the_plain_query`).
- An existing store gets the new view at its next start. The file does not get
  smaller by that: the database uses the free pages again for new data.
- Open: the first run of these tests, red before the fix and green after it.
