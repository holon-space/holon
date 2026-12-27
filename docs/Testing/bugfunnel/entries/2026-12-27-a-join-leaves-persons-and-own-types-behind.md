---
id: 2026-12-27-a-join-leaves-persons-and-own-types-behind
date: 2026-12-27
gap: COVERAGE
secondary: ORACLE
model: none
status: FIXED
summary: >-
  After two devices were paired, the joining device lost its persons, its own
  types and their rows from the store, and it showed none of the owner's.
---

## Bug

A device with persons and types of its own joined another device. Its persons,
types and typed rows stayed in the archive, and no notice said so. The database
still showed them, but an edit was refused. The owner's persons and typed rows
came with the store and were never shown, on a new device too.

## Root cause

- `build` in `crates/holon-loro/src/join_at_start.rs` added only the blocks of
  the joining device to the owner's document. The root maps of the typed rows
  and of the declared types were not read.
- The projection wrote only the typed rows that a document event named. A
  document that is loaded from its file raises no event, so no start wrote the
  owner's rows into the database.

## Missing piece

- "Is there a transition sequence that reaches this state?" No. No join test
  wrote a person or declared a type.
- "If a case had hit this state, would an invariant have gone red?" No. The join
  tests compared the blocks and the files only.
- Litmus for an order bug: no order is needed, so `model: none`.

## Remedy

The join takes the types and typed rows over in the same step as the blocks. On
one id or type name with other content the owner's stays, and the notice names
what is only in the archive. The join leaves a mark, and the next start fills
the typed tables from the document. The test
`a_join_keeps_persons_and_types` pairs real sessions and reads the database.
