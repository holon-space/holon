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
  then cuts the first one, no copy is left. The same write takes the page's own
  indented source block into a list beside it. Repaired for most places; a copy
  above a named table or before a block without an end is still lost, and a
  `#+NAME:` line behind a copy before the first heading can be lost.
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

The page's own source block has a second fault of the same kind: when it is
indented and a list stands beside it, Holon's write puts it where org reads it
as a part of the list item. The next read then finds no block there. Found by
the verifier of this lane, for a copy; the page's own block loses it on main too.

## Root cause
`keep_subtrees` (`crates/holon-org-format/src/subtree.rs`) puts the copies that
a file holds back into Holon's text of it. It looked for their ids among the
headlines only, and skipped an id that it did not find.

For the list: a writer kept the indent of the `#+BEGIN_SRC` line, and org reads
an indented line after a list item as a part of the item. A list ends only at a
line without indent or after two empty lines. `source_lines_after`
(`crates/holon-org-format/src/models.rs`) now asks the parser, and takes the
indent off the block's own lines where they would go into the list. The text of
the block keeps every byte. The empty line that Holon writes below a list is
dropped at the end of a file, so a copy there stood directly behind the list:
`with_source` writes that line.

## Missing piece
- Litmus COVERAGE: no test makes the interaction. The property on
  `keep_subtrees` drew headlines only, and the keystone copies headings only.
- Not ORACLE: a drawn source block in the same property is red without a new
  check.
- Model: none. No order of the same events keeps the block.

## Still open
A copied source block still leaves the file at Holon's next write, and after the
cut of the first one its text is in no file and not in the store, when it
- stands above a table that has a `#+NAME:` line, or
- stands before a `#+BEGIN_SRC` block that has no end. With the Loro store its
  lines stay as plain text of the heading, but the block is gone.

Main before this repair loses the copy in the same files. One loss is new with
this repair: a `#+NAME:` line behind a copy that stands before the first heading
becomes the name of the copy, and with the Loro store it is gone after the cut
and a restart. Main keeps that line and loses the copy. The copy goes to the
end of the heading's own text, and nothing checks that the parser still sees it
there as a source block: `with_source` does not, and `keep_copies` only asks
whether the text can be parsed. Card: #2249.

## Remedy
- Done: `keep_subtrees` places source blocks too, and refuses a write that would
  drop an image it is asked to keep.
- The property on `keep_subtrees` draws every kind of block the parser knows
  and reads both texts and the result with the parser.
- `crates/holon-integration-tests/tests/org_suite/a_copied_block_below_another_heading.rs`
  runs the user's steps through the file sync, also with a list beside the
  block. A page whose text stands before its source blocks keeps its bytes when
  nobody edits it. Text behind an indented source block goes in front of it, and
  each later write keeps every byte that is there.
- `crates/holon-org-format/tests/a_source_block_beside_a_list.rs` draws pages
  with a list beside an indented source block, the page's own one and a copy.
- Open: the random comparison of the file sync draws copied source blocks: #2203.
- Open: the places under "Still open": #2249.
