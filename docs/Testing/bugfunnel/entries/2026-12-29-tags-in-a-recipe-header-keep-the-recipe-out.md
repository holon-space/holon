---
id: 2026-12-29-tags-in-a-recipe-header-keep-the-recipe-out
date: 2026-12-29
gap: ENVIRONMENT
secondary: COVERAGE
model: UNMODELLED
status: FIXED
summary: >-
  The new file sync refused each recipe whose header has a line `tags`, with an
  error notice per file. The old one took the recipe in and dropped the tags.
---

## Bug
Found before the landing of the new file sync (#1987), by a trial outside
the test suite. A recipe with `tags: [Suppe, schnell]` in its
header did not come into Holon, and a later change of the file did not arrive.
The file itself was not changed. The old file sync took the recipe in without
its tags, and told nobody.

## Root cause
The core refuses a file with a property whose name Holon keeps for itself
(`typed_name` in `crates/holon-file-sync/src/decide.rs`). A format is to rename
such a property with `outside_name` first. Only the format of the tests did so.

## Missing piece
ENVIRONMENT: the core was tested with a format of its own that renames these
names, so the tests did not show that the real format of the recipes does not.
COVERAGE: no recipe of a test had such a name in its header.
Model: no spec speaks of the names of properties.

## Remedy
`VaultFormat::read` in
`crates/holon-file-sync-ports/src/adapters/vault_format.rs` renames the header
names with `outside_name`. `a_recipe_gives_its_page_its_steps_and_its_rows`
draws all kept names over the real plugin, and
`a_name_that_holon_keeps_loses_no_file_and_no_line` runs a recipe and org files
with these names through the whole app.
