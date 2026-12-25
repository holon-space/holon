---
id: 2026-12-25-a-command-that-makes-the-pages-of-a-path-writes-over-a-page
date: 2026-12-25
gap: COVERAGE
secondary: ENVIRONMENT
model: UNMODELLED
status: FIXED
summary: >-
  "Turn into page" with a destination path, and a click on a link, write over a
  page of that path when it has a blank title or is not in SQL yet; its text is
  gone and undo does not bring it back.
---

## Bug
Found by the verifier of #2352, by reading the code and with three tests, not
by a person. Card: #2406.

A path of "Area" and "Sub" names two pages that the command makes when they are
missing. Two pages count as missing although they hold a text:

- a page with a blank first line and a text below it;
- a page that Loro has and the SQL projection does not have yet.

The command puts a new page on the same id. The text of the page goes. For
"Turn into page" only a caller that gives `destination_path` reaches this, so an
agent over MCP. For a link, each click on a link with a path does.

## Root cause
- `resolve_destination_chain` (`sql_operation_provider.rs`) plans over SQL, so a
  late page is missing for it.
- `page_slot` (`identity_recognition.rs`) answers "create" for a page without a
  title. It gets the title and the parent only, so it cannot see the text.
- `run_convert_block_to_page` and `run_create_page_from_link`
  (`operation_engine.rs`) sent a `create` for each missing page without a look
  at the id. `create` on a held id writes over the block.

## Missing piece
- Litmus COVERAGE: no transition sequence gives the state. The keystone
  transition `BlockToPage` gives no `destination_path`, and no transition makes
  a page with a blank title and a text.
- Litmus ORACLE: the test of #2352 compares each word, tag and block before and
  after, so it goes red as soon as the path is drawn.
- Secondary ENVIRONMENT: a page that SQL does not have yet needs the projection
  held back, which the keystone does not do.
- Model: no `Models:` line names these functions. A spec does not pay off: it
  is one command under one admission fence, and the property over the real
  stores draws the late page.

## Remedy
FIXED for the erased text. Before the first write, both commands read each page
of the path that SQL calls missing from the write authority, by the id that the
path gives it. In `block_to_page_plan.rs`, `check_page_id` answers for the pages
of a path, and `page_write`, which calls it, for the page of the title:

- The id is free: create the page.
- The id is held by a page with the title: a page of the path is used and its
  content stays; the page of the title is used only when it has no content, else
  refuse.
- The id is held by an untitled page without content: give it the title,
  field by field, so that undo keeps the page.
- The id is held by an untitled page with text, tags, properties or blocks, by a
  page with another title, or by a page that stands elsewhere: refuse. The notice
  names the page. Nothing was written.

Tests: `org_suite::turn_into_page_keeps_the_page` draws paths of 0 to 2 pages,
for both commands, with and without Loro.

## Known limits
- While SQL is late, a page of the path that has another id is not found: the
  command makes a second, empty page beside it (#2437). Its text stays in the
  store, but its org file can hold only the empty page.
- A page that SQL finds at an old place or with an old title is not looked up in
  the write authority: the new page can land below a renamed or moved page, and a
  link can answer with a deleted one (#2437).
- Other places create at a held id without this check, among them
  `create_forcing_id` (`loro_seams.rs`, `turso_seams.rs`).
- Undo of the first title of a page leaves its org file with the id line alone.
  Every command that gives a first title does this, `set_field` too.
