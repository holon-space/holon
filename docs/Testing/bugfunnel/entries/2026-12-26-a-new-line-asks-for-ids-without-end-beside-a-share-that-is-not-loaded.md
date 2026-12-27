---
id: 2026-12-26-a-new-line-asks-for-ids-without-end-beside-a-share-that-is-not-loaded
date: 2026-12-26
gap: COVERAGE
secondary: ENVIRONMENT
model: UNMODELLED
status: FIXED
summary: >-
  While a page that was shared after the last sync is not loaded, a new line in the file of another page makes the new file sync ask the store for one id after the other without end.
---

## Bug

Found by an agent that reviewed the code, before the new file sync landed.

1. Somebody shares a page. This device knows of it, but cannot load it yet.
2. A person types a new line without an id into the file of another page.

The line does not come into Holon, and the job that reads the file never ends.
No text goes: the line stays in the file.

Rule of the new file sync that it broke (holon-work #1987): R6 (what is owed ends).

## Root cause

Holon makes an id for the new line and asks the store if the id is free. A
share that is not loaded can hold each id that is not found, so the Loro store
answers "not loaded" for it. The file sync took this answer as "not free", made
the next id and asked again.

## Missing piece

- Could a test generate it? No. In the test store, only the lines of the page that is not loaded had the answer "not loaded", never an id that nobody has.
- Would an invariant have flagged it? Yes. The test world stops a run with too many steps.

## Model

No order bug: one job asks again and again, without a second party. A spec does
not pay off here.

## Remedy

- Done: an id that Holon just made is free also when a share is not loaded (`free` in `crates/holon-file-sync/src/lines.rs`).
- Done: the test store answers for a new share that is not loaded as the Loro store does.
- Found by `files_a_new_line_comes_in_while_a_new_shared_page_is_not_loaded`
  (`crates/holon-file-sync/tests/world/files/new_share.rs`), which draws the moment of loading.
