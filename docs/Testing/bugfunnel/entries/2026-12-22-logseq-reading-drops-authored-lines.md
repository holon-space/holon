---
id: 2026-12-22-logseq-reading-drops-authored-lines
date: 2026-12-22
gap: ORACLE
secondary: COVERAGE
model: none
status: FIXED
summary: >-
  The LogSeq adapter dropped authored lines without a word: text above the first bullet, a LOGBOOK drawer, a planning
  line without a date, and each code line that looks like a property.
---

## Bug
A code review of `crates/holon-markdown` found it. No user can reach it: no product code registers the adapter yet.
- `Intro` above the first bullet was in no block.
- A `:LOGBOOK:` drawer was in no block. Without `:END:` the rest of its bullet was lost too.
- `DEADLINE: call Bob` was in no field.
- `std::cout << x;` became a property `std`.
- A second `blocked-by::` or `REQUIRES::` line at the top of a page replaced the first one.
- `doc_id_from_content` and `parse` gave two page ids for a file with text above `id::`.

## Root cause
All in `crates/holon-markdown/src/logseq.rs` and `build.rs`.
- The loop of `parse` skipped each line above the first bullet, and the lines of a drawer.
- `parse_property` took each key without a space, also in a code fence.
- `apply_planning` dropped the error of the date after the caller had taken the line out of the content.
- The loop over the page properties stored each value of a key over the one before it.
- The page id had two scanners. Only one of them stopped at the first line that is no property.

## Missing piece
- Coverage litmus: could the generator write such a file? Partly. `tests/documents.rs` had bullets only.
- Oracle litmus: would a test go red on such a file? No. No test compared the text of the file with the blocks. The one
  test with a drawer counted the blocks without it, so it demanded the loss.

## Remedy
- `tests/authored_text_survives.rs` holds three properties: each piece of a drawn document is in the field that the piece
  names by hand, no word of a drawn line sequence disappears, and both readings give one page id.
- `tests/documents.rs` draws page text, drawers, fences, planning lines and property look-alikes.
- `parse` keeps each line that it cannot model as text of its block, and joins the values of a repeated dependency key. One scanner reads the page properties.
