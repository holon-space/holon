---
id: 2027-01-02-views-of-closed-pages-stay-in-the-database
date: 2027-01-02
gap: ORACLE
secondary: COVERAGE
model: UNMODELLED
status: FIXED
summary: >-
  Each page that was ever opened leaves its stored query in the database file,
  also after a restart. Every later write keeps all of them up to date, so
  typing gets slower with the number of opened pages.
---

## Bug

Opening a page makes a materialized view `watch_view_<hash>` for its query. No
code dropped it: not the closing of the page, not a limit, not a start.

## Root cause

- `MatviewManager` in `crates/holon-turso/src/matview_manager.rs` made a view
  for each query and had no record of who still uses it.
- The leases of the database actor (`crates/holon-turso/src/matview_lease.rs`)
  were there, but only tests took one.

## Missing piece

- No test compared the views in the file with the pages that are open.
- The time tests start with a new database and open few pages.
- No spec had the hand-over between an open page and the drop of its view.

## Remedy

- A page holds a lease, and its stream carries it. At rest the file holds the
  views in use, the preloaded ones and at most 20 idle ones.
- Test: `view_sweep_pbt::at_rest_only_views_in_use_the_last_closed_and_the_preload_stay`
  draws opening, closing, writing, quitting, resets and starts.
- Test: `closed_page_gives_back_its_view::a_closed_page_gives_its_views_back_on_a_quiet_database`
  closes pages through the real engine without a write after it.
- Model: `docs/Testing/ModelChecking/ViewSweep.tla` has the pages, the leases
  and the clean-up in one queue.
