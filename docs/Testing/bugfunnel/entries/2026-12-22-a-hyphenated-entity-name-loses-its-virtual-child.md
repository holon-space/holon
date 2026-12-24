---
id: 2026-12-22-a-hyphenated-entity-name-loses-its-virtual-child
date: 2026-12-22
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  A virtual child declared for `cc-session` was not found for the type
  `cc_session`, so its lists had no empty line to type into.
---

## Bug
Found by a review of the profile crate, outside an automated test. The only shipped
profile with a virtual child is `block`, so no user saw it.

## Root cause
The map of the virtual children had the name as the profile spells it for a key.
All other maps of the registry use `TableName`.

## Missing piece
No test declared a virtual child for a name with more than one word.

## Remedy
The map has `TableName` keys.

Pinned by `a_virtual_child_is_found_from_each_spelling_of_the_entity` in
`crates/holon-profiles/tests/computed_field_cycle_refusal.rs`.
