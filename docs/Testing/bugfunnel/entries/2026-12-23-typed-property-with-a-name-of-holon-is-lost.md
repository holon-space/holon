---
id: 2026-12-23-typed-property-with-a-name-of-holon-is-lost
date: 2026-12-23
gap: COVERAGE
secondary: ORACLE
model: none
spec: null
status: PARTIAL
summary: >-
  A property that a person writes under a name that Holon uses inside, such as
  `:level:` or `:created_at:`, takes the place of Holon's value or is lost.
---

## Bug
What happens to a line `:NAME: typed` in a headline drawer:
- `:level:`, `:sequence:`, `:scheduled:`, `:deadline:`, `:SCHEDULED:`,
  `:DEADLINE:` and `:TODO:` in a drawer: the next write of the file leaves the
  line out, also when nothing was edited.
- `:created_at:`, `:depth:`, `:content:` and each other name of a block field:
  the typed value stands in the block under the name of Holon's field. The org
  renderer writes the line back, but the way to the store drops it with a
  warning in the log only.

An argument `:NAME typed` in the header of a source block takes the place of
Holon's value for the names of both lists. An unedited header is written back.

Found by a review of the store port of the file sync, not by a test.

## Root cause
- `AuthoredKey` in `crates/holon-org-format/src/drawer.rs` puts a `\` before an
  authored key that Holon uses itself. Its list held only `_`-names and
  `org_properties`, while the renderer hides more names
  (`is_hidden_drawer_key`) and the block has fields with more names.
- `build_block_params` in `crates/holon-orgmode/src/block_params.rs` drops each
  key with the name of a block column.

## Missing piece
- Litmus COVERAGE (can a test generate it?): no. The round trip of a typed
  drawer line drew the key `note` only.
- Litmus ORACLE (would an invariant find it?): in part. The text comparison
  finds a lost line, but nothing looked at the place of Holon's own value.

## Remedy
- The escape covers each hidden drawer key and each name of a block field, for
  the reader and for the renderer.
- `a_typed_property_is_written_back_as_typed_under_any_name` goes through all
  these names in both places and draws names and values. It compares the text
  after an edit beside the line, and Holon's own properties.
- Open: `build_block_params` still drops the names of block columns.
- Open: `:contributes_to: {{slot}}` and `:advice_suppressed: {{slot}}` in a
  template lose their line when the block is edited. `lift_edge_properties` in
  `crates/holon-org-format/src/parser.rs` stores the text under the bare name,
  which the renderer hides. The spellings `contributes-to`, `CONTRIBUTES_TO`,
  `advice-suppressed` and `REQUIRES` keep the line.
- Open, and told as a render loss: `:properties:` in a headline drawer is read,
  but the renderer cannot write a key with the name of the drawer.
