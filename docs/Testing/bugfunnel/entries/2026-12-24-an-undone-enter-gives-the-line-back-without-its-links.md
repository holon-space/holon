---
id: 2026-12-24-an-undone-enter-gives-the-line-back-without-its-links
date: 2026-12-24
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  Enter splits a line that has a link or bold text. The undo brings the text
  back in one line, but the link and the formatting are gone, without a message.
---

## Bug
- A line with a link, Enter in the line, then undo: the text is complete, the link is plain text
- Found by reading the code of the split; the composed keystone drew it two days later with a typed link

## Root cause
- The inverse of `split_block` (`crates/holon-core/src/traits.rs`) held the text of the line without its marks, and `restore_join` wrote a plain text

## Missing piece
- Could the keystone generate it: yes, and it did, but it is rare. Only the two link forms of `typing_text_strategy` (4 of 18 parts of its weight) put a link into a line, and the next step must split that same line
- Would an oracle go red: yes, `inv-blocks-match-ref` compares marks
- No example test of the split had a line with marks

## Remedy
- The inverse holds the text together with its marks, and the undo writes both in one step
- `holon::testing::person_undo_page` draws splits in lines with links and formatting, over both stores, with the typed link as a fixed case
- Fixed keystone case: `undo-of-a-split-in-a-typed-link-gives-the-link-back`
