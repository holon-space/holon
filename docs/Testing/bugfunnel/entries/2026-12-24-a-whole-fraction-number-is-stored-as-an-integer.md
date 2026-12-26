---
id: 2026-12-24-a-whole-fraction-number-is-stored-as-an-integer
date: 2026-12-24
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  `set_field` of a block property with 2.0 stores 2 in the SQL block store, so
  the property changes its kind.
---

## Bug
- A property that gets the value 2.0 reads back as the integer 2; the create of a block with the same value keeps 2.0
- Found by an agent that wrote one value of each kind into a property

## Root cause
- `BagEntry::set` spelled a `Float` as the SQL literal `2`, and `json_set` stores that literal as an integer

## Missing piece
- Could a test generate it: no, no generator of `set_field` drew a whole `Float`
- Would an oracle go red: yes, a comparison of the value read back

## Remedy
- `BagEntry::set` spells a `Float` as JSON
- The property of `holon::testing::person_undo` writes one value of each kind in its fixed cases and draws floats
