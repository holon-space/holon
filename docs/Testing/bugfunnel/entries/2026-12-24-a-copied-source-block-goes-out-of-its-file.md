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
  indented source block into a list beside it. Repaired; a few pages with an
  image, with an open begin line, with a line that the user removed or with a
  line such as `:END:` in a source block still move text without a notice.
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

The text beside a source block can take it in: a list takes in an indented
block, a `#+NAME:` line of a table takes the block as its own, and a
`#+BEGIN_SRC` line without an end takes in all up to the next end line. Both
writers, the renderer and `with_source` for a copy, wrote the block there without
a look at what org reads. The next read then found no block, and the data-loss
guard stopped every later write of the page.

`with_source_block` (`crates/holon-org-format/src/models.rs`) now asks the
parser. It takes the end of the text where org reads the block there, if needed
without the indent of the block's own lines or behind an empty line, and else
the front of the text that takes the block in. The text of the block keeps every
byte. When no place works for a copy, the write is refused with an error that
names the block. A notice says when text moved to the other side of a
source block, except in the cases under "Still open".

## Missing piece
- Litmus COVERAGE: no test makes the interaction. The property on
  `keep_subtrees` drew headlines only, and the keystone copies headings only.
- Not ORACLE: a drawn source block in the same property is red without a new
  check.
- Model: none. No order of the same events keeps the block.

## Still open
No text is lost in these cases.

- An image or keyword line that stands beside a source block can change its
  place or lose the empty line beside it: #2302.
- A page with an open `#+BEGIN_SRC` line and source blocks that spell `SRC` in
  two ways: the open line can move to the other side of a block without a notice.
- The user removes a text line that stands before a source block, and the same
  write puts text from behind the block in front of it: no notice says so, and
  main gives one. The notice compares only the numbers of lines: #2448.
- The user removes the source block itself: a notice can say that text went in
  front of a source block, as on main: #2448.
- A source block, the page's own one or a copy, whose text holds a line such as
  `:END:` or `#+END_QUOTE`: text can move to the other side of it without a
  notice, also when Holon only adds a line: #2448.
- A source block without an `:id` whose text holds an `#+END_SRC` line breaks in
  two when Holon writes its id: #2429.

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
  with lists, keyword lines, open blocks and open drawers beside a source block,
  the page's own one and a copy.
- Open: the random comparison of the file sync draws copied source blocks: #2203.
- Open: the places under "Still open".
