---
id: 2026-12-26-a-first-start-gives-a-refused-recipe-a-second-page
date: 2026-12-26
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  At the first start of the new file sync, a recipe that the version before had refused loses its tie to its page: Holon writes a second file for the page, and the sync does not come to rest.
---

## Bug

Found by an agent that read the import of the old records, before the new file
sync landed.

1. The version before took a recipe in and gave it a page. Later it refused the
   file, and it saved no text of the last sync.
2. The new version starts for the first time.

Holon then writes an `.org` file for the page of the recipe. At the next starts
the recipe counts as the second file of its page. A row that owes work without
a known text also keeps the sync from rest.

Rules of the new file sync that it broke (holon-work #1987): R3 (without a last sync no side wins in silence), R6 (what is owed ends) and R13 (the state of a file follows its page).

## Root cause

Both faults are in the import of the old rows
(`crates/holon-file-sync-ports/src/record_store/mod.rs`):

- `older_version` read "no saved text" as "this file never had a sync". So the
  recipe did not count as the home of its page.
- `not_known` ordered work that needs the text of the last sync. Without this
  text the work fails at each try.

## Missing piece

- Could a test generate it? No. The vaults of the version before that the tests open held no refused recipe.
- Would an invariant have flagged it? Yes. "The page keeps its id and gets no second file" and "Holon comes to rest" are red for it.

## Model

Not a bug of the order of events: one start over such a row is enough.

## Remedy

- Done: such a row is read as "the last sync is not known", with its page.
- Done: a row orders work only when its text is known.
- Found now by `row_1_old_refused_recipes_without_a_base_loro` and
  `row_1_old_refused_recipes_without_a_base_store` (`crates/holon-integration-tests/tests/span_capture_suite/ordinary_uses/old_recipes.rs`), and
  by `a_vault_of_the_version_before_loads_as_not_known`
  (`crates/holon-file-sync-ports/tests/the_records_come_back_whole.rs`).
- Each of the two repairs is needed: with only one of them the first two tests
  are red.
