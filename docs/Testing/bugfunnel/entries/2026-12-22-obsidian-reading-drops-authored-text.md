---
id: 2026-12-22-obsidian-reading-drops-authored-text
date: 2026-12-22
gap: ORACLE
secondary: COVERAGE
model: none
status: FIXED
summary: >-
  The Obsidian adapter and the inline scanner lost or changed authored text: stars and underscores inside words, links
  without a label, frontmatter lines that are no plain pair, and the nesting of lists.
---

## Bug
A code review of `crates/holon-markdown` found it. No user can reach it: no product code registers the adapter yet.
- `snake_case_name` lost its underscores, and `**[[L]]**` had no link.
- `[](https://x)` and `[[a|]]` were in no field.
- `[[Page#Heading]]` lost its heading.
- `NOW is the time.` became a task.
- Nested frontmatter values were in no property. Frontmatter without its end was read two times.
- `~~~` opened no code block, and three backticks ended a block of four.
- Each list item had the heading as its parent.

## Root cause
All in `crates/holon-markdown/src/inline.rs`, `obsidian.rs` and `build.rs`.
- The scanner searched the next equal delimiter. It did not look at the characters beside it, and did not read the inner
  text again.
- A link with an empty label gave a mark of length zero, which was dropped with its source.
- One function read task words for bullets, headings and paragraphs.
- The frontmatter had two scanners for its end, and skipped each line without a colon.
- The list code kept no indentation.

## Missing piece
- Coverage litmus: could the generator write such a file? Partly. The token alphabet held `*`, but no `_`. The document
  generator had no frontmatter, no code fence and no nested list.
- Oracle litmus: would a test go red on such a text? No. The inline tests demanded only that marks are inside the content.

## Remedy
- `tests/inline_scan_properties.rs`: over all short token strings, the content and the delimiters of the marks explain
  each character. The examples of CommonMark 0.31.2, section 6.2, say which emphasis must be found.
- `tests/authored_text_survives.rs` draws frontmatter, fences and list trees, and compares each block and its parent.
- Emphasis follows CommonMark. The frontmatter has one scanner, and lines that are no frontmatter are body.
- Open: `[[Page#Heading|alias]]` keeps its page and its alias, but a link target has no place for the heading.
