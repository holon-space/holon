---
id: 2026-12-23-journal-feed-draws-siblings-in-id-order
date: 2026-12-23
gap: ENVIRONMENT
secondary: ORACLE
model: none
status: FIXED
summary: >-
  The Journals feed draws the lines of each day in the order of their ids, so
  after Enter the new line can stand above the line it was split from. The
  store has the right order.
---

## Bug
Open "Journals" in the left sidebar, click a line under a day, type, press
Enter. The new line stands at the place of its random id among its siblings: 5
of 11 tries drew it above. After Tab it stands at the right place. The day page
opened by itself was right in 10 of 10 tries. Reported by Martin. Card: #2202.

## Root cause
The feed draws a day with `from descendants`. That query gave no `sort_key`,
because `block_with_path` had no such column. The tree sorts by
`col("sort_key")` and gives a row without that column the largest key, so all
siblings were equal and the id decided. `focused_children` had the same gap. A
page inside a page draws its lines with the same query, so it had the same fault.

## Missing piece
- ENVIRONMENT: the keystone visits the feed, but its headless renderer drew
  each `live_query` without rows. Only the window filled it, so no headless
  check saw a line of a day.
- ORACLE: no invariant compared the drawn order of siblings with the store.
- Model: no order of events makes it go away; the first paint is wrong too.

## Remedy
- `block_with_path`, `descendants` and `focused_children` give `sort_key`.
- The keystone reads the rows of a live query through `watch_query_live`, as
  the window does, and `inv-drawn-sibling-order` compares the order in each
  view that draws lines. Two hand-authored cases open the feed.
- `crates/holon-frontend/tests/drawn_order_matches_store.rs` draws random trees
  over both queries and edits them.
- `frontends/gpui/tests/drawn_sibling_order_windowed.rs` presses Enter in the
  feed of a real window.
- Open, each a known red or a named gap:
  - a view whose sort column is missing draws the lines in the order of their
    ids without a notice (#2202, second landing)
  - the live tree ignores a sort rule above its item template, so the right
    sidebar draws the oldest pin first; the snapshot tree ignores `"-sort_key"`
    written as a string, and the snapshot board does not sort (#2202, second
    landing)
  - a live list without `sortkey` ignores the `ORDER BY` of its query (#2204)
  - `descendants` does not give `tags`, which a condition of the block profile
    reads (#2207)
