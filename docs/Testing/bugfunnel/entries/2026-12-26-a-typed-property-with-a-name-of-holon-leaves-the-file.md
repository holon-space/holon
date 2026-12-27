---
id: 2026-12-26-a-typed-property-with-a-name-of-holon-leaves-the-file
date: 2026-12-26
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  When a person types a property such as `:created_at:` into an org file, Holon removes it from the file without a notice.
---

## Bug

Found by an agent that compared the org reader before and after the rewrite of
the file sync, and then measured the version before. That version has the fault;
the rewrite repairs it.

These texts leave the file at the first start, without a notice:

- a property or an argument of a source block with a name that Holon uses for a
  field of its own, for example `created_at`, `updated_at`, `completed`,
  `content`, `marks`, `sort_key` or `source_name`
- an empty script, `_{}` or `^{}`
- blanks at the end of a line

Rules of the new file sync that it broke (holon-work #1987): R14 (each line that was read ends in the store or in a named copy).

## Root cause

- The reader put the typed property under its plain name into the properties of
  the block. There it met Holon's own field of that name, and the writer leaves
  Holon's own fields out of the file.
- The reader took an empty script as a mark of length zero, so its characters
  were gone from the text.

## Missing piece

- Could a test generate it? No. The generator of property names did not draw the names of Holon's own fields.
- Would an invariant have flagged it? Yes. "The file holds each typed line after an edit beside it" is red for it.

## Model

Not a bug of the order of events.

## Remedy

- Done: `AuthoredKey::property` (`crates/holon-org-format/src/drawer.rs`) keeps a
  typed name of this kind apart from Holon's own field.
- Found now by `a_typed_property_is_written_back_as_typed_under_any_name`
  (`crates/holon-org-format/tests/drawer_value_codec_pbt.rs`). It takes the
  names from the schema, so a new field is covered at once.
- Open: a text that the version before removed from a file does not come back.
