---
id: 2026-12-24-undo-of-typing-brings-back-only-the-last-word
date: 2026-12-24
gap: COVERAGE
secondary: ORACLE
model: none
status: FIXED
summary: >-
  With the Loro store, undo of typing brings back the last word only; every
  older step is dropped with the notice "History step dropped".
---

## Bug
A person types some words and presses undo for each of them. The first press
takes back the last word. Each further press takes back nothing and shows the
notice that a step was dropped. Redo has the same fault. Without the Loro store
every step comes back. In a source block undo of typing was refused as well,
with "source blocks cannot carry inline marks". Found in a counted trial of the
typing paths (#2366).

## Root cause
- A typing step holds the text as typed, with the space that ends the word. The
  SQL copy holds the stored form, without that space. `verify_precondition`
  (`crates/holon-core/src/undo.rs`) compared the two exactly, so the step looked
  as if another writer had changed the block.
- An undo writes the text together with its marks. `update_block_marked`
  (`crates/holon-loro/src/loro_backend.rs`) refused a source block also when the
  list of marks was empty.

## Missing piece
- Coverage: `TypeChars` recorded no undo step in the reference model of the
  keystone, so undo directly after typing had the weight of a rare action and
  no hand-authored case had that order.
- Oracle: in such a run the model takes back the action before the typing, so
  its verdict is red for a wrong reason (seen in six hand-authored trials).

## Remedy
- The check compares block text in the stored form of the kind of the block, by
  the function that the SQL write uses. Every other field stays exact.
- A source block accepts a text with an empty list of marks.
- `undo_of_typing_restores_every_step` types drawn pieces in text and source
  blocks and walks back and forth over every step, with and without Loro, also
  with a change by another writer.
- `typed_step` (`crates/holon-integration-tests/src/pbt/action_actor_state.rs`)
  is the one rule for what a typing step is; the keystone model and that test
  both use it.
