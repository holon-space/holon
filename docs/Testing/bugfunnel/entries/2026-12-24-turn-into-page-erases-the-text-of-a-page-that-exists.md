---
id: 2026-12-24-turn-into-page-erases-the-text-of-a-page-that-exists
date: 2026-12-24
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  "Turn into page" on a line with the title of a page that exists erases the
  text of that page, shows an error, and undo does not bring the text back.
---

## Bug
Found by reading the code, not by a person. Card: #2352.

A line `Plan` in page A becomes the page A/Plan. Later a person writes a
sentence above the first headline of A/Plan and uses "Turn into page" on the
line `Plan` again. An error appears, and the sentence is gone. A second line
`Plan` or `plan` in A does the same. A page that was moved away from A is
pulled back.

## Root cause
- `block_to_page_plan` derived the id of the page from its path and did not look
  for a page at this place.
- `run_convert_block_to_page` refused only a holder with another title.
- `create` on an id that exists updates its block and returns no inverse. The
  command stopped at the missing inverse, after the write. So it also failed for
  each page that exists and is empty.
- For a line with text below its title, the plan derived the id from the title
  and the text. The page of this title was then not found, and the command made
  a second page beside it.

## Missing piece
- Litmus COVERAGE: the keystone transition `BlockToPage` drew only lines with
  children. The first conversion takes the children away, so no line was
  converted a second time.
- The reference model let an equal title go on, as the product did.
- Model: none. No hand-over between two writers is involved; the plan, the check
  and the writes run under one admission fence.

## Remedy
FIXED. The plan looks for the page by its place (`page_at`, the rule of a link
click). Before the first write, the engine reads the page from the write
authority, which has text that the SQL projection does not have yet.
`BlockToPagePlan::page_write` then decides:

- No page: create it. Its id comes from the first line of the text, its title.
- The page of the line's title has content (text, tags, properties or blocks):
  refuse. The notice names the page.
- A page that was moved away: refuse. The notice names the page and its place.
- A page that the line links to already: refuse. The notice names the page.
- An empty page: complete it in place, with an inverse for each write.

Tests: `org_suite::turn_into_page_keeps_the_page` (each kind of content and each
spelling, with and without Loro, files and undo compared) and
`turn_into_page_under_lag` (text that the SQL projection does not have yet). The
keystone draws lines without children now, and the reference model has the same
rule.

## Known limits
- With a destination path, the pages on that path are not checked; main has the
  same gap.
- After a page was moved away, its old place cannot get a new page of the same
  title with this command, as after a rename (PageIdentityDeterminism.md §5.3).
- A page that the command made in a document with an own `#+TODO:` ring holds
  that ring as a property, so it counts as a page with content.
