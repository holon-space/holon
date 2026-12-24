---
id: 2026-12-24-a-copied-source-block-goes-out-of-its-file
date: 2026-12-24
gap: COVERAGE
secondary: null
model: none
status: PARTIAL
summary: >-
  A source block that the user copies into another page, outside a copied
  heading, goes out of that page's file at Holon's next write. When the user
  then cuts the first one, no copy is left. Repaired for most places; a copy
  above a named table, indented beside a list, or before a block without an end
  is still lost.
---

## Bug
The user copies a source block into a second page and puts it below a heading of
that page, or before its first heading. Holon's next write of the second page
takes it out, with every edit the user made in it. No notice names the loss.
Found by an agent while it read the log of another lane's file sync test, not
by a test. Card: #2236.

- On main's product code, with the Loro store and without it: 12 of 12 copied
  source blocks are gone after Holon's next write, and 12 of 12 are in no file
  and not in the store after the cut. Copied headings: 0 of 12.

## Root cause
`keep_subtrees` (`crates/holon-org-format/src/subtree.rs`) puts the copies that
a file holds back into Holon's text of it. It looked for their ids among the
headlines only, and skipped an id that it did not find.

## Missing piece
- Litmus COVERAGE: no test makes the interaction. The property on
  `keep_subtrees` drew headlines only, and the keystone copies headings only.
- Not ORACLE: a drawn source block in the same property is red without a new
  check.
- Model: none. No order of the same events keeps the block.

## Still open
A copied source block still leaves the file at Holon's next write, and after the
cut of the first one its text is in no file and not in the store, when it
- stands above a table that has a `#+NAME:` line,
- is indented and a list stands before or after it below the same heading, or
- stands before a `#+BEGIN_SRC` block that has no end. With the Loro store its
  lines stay as plain text of the heading, but the block is gone.

Main before this repair loses the copy in the same files. The copy goes to the
end of the heading's own text, and nothing checks that the parser still sees it
there as a source block: `with_source` does not, and `keep_copies` only asks
whether the text can be parsed. The property draws only plain text beside a
source block, so it does not find this. Card: #2249.

## Remedy
- Done: `keep_subtrees` places source blocks too, and refuses a write that would
  drop an image it is asked to keep.
- The property on `keep_subtrees` draws every kind of block the parser knows
  and reads both texts and the result with the parser.
- `crates/holon-integration-tests/tests/org_suite/a_copied_block_below_another_heading.rs`
  runs the user's steps through the file sync.
- Open: the random comparison of the file sync draws copied source blocks: #2203.
- Open: the places under "Still open": #2249.
