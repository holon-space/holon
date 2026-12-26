---
id: 2026-12-24-backspace-joins-a-line-into-a-page-title-or-a-picture-path
date: 2026-12-24
gap: ORACLE
secondary: COVERAGE
model: none
status: FIXED
summary: >-
  Backspace at the start of a line below an embedded page adds the text to the
  title of the page. Below a picture it adds the text to the path of the
  picture. Holon says nothing.
---

## Bug
- Below an embedded page: the title changes, and with it the name of the file and the target of the links
- Below a picture: the picture has a path that does not exist
- The same with a source block or a line of another type, above or below
- Found by reading the code of the join

## Root cause
- `join_block` (`crates/holon-core/src/traits.rs`) looked at the kind of the parent only, not at the kind of the line above or of the line itself

## Missing piece
- Page: the keystone can make an embedded page (`BlockToPage`) with a line below it. The reference (`join_merge_target` in `crates/holon-pbt-core/src/capabilities.rs`) stopped at a page above and joined into it, as the app did, so both sides were equal
- Picture: a picture comes only from an org file of the start, as section content of a heading. The reference did not look at the kind of the line above either

## Remedy
- The join refuses these lines and writes nothing; the person reads the reason (`a_refused_backspace_tells_the_person_why`)
- The reference has the same rule
- `holon::testing::person_undo_page` draws each kind above and below the joined line, over both stores
- Fixed keystone case: `backspace-below-an-embedded-page-writes-nothing`
