---
id: 2026-12-22-a-late-save-that-the-store-refuses-goes-without-a-copy
date: 2026-12-22
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  When a program saves a text late and the store refuses it, the new file sync deletes the text after some minutes, without a copy and without a notice.
---

## Bug

Found in a review of the steps of the sync, before the new file sync landed. A
program can still write into a file that Holon has just replaced. Holon keeps
the replaced file for some minutes for this reason and takes a late text in.

Rules of the new file sync that it broke (holon-work #1987): R14 (each line that was read ends in the store or in a named copy) and R10 (a notice names the copy).

## Root cause

When the store refused such a text, the end of the job (`crates/holon-file-sync/src/run.rs`) marked
it as decided. A decided file is removed after its waiting time.

## Missing piece

- Could a test generate it? No. The store of the tests did not refuse a late text.
- Would an invariant have flagged it? Yes. Each word that a person typed must stand in the store, in a file, or in a copy that a notice names.

## Model

Not a bug of the order of events: the answer of the store alone leads to it.

## Remedy

- Done: `refused_slot` (`crates/holon-file-sync/src/decide/take.rs`) keeps a copy with a notice
  before the text counts as decided.
- Found now by `no_typed_word_is_lost_and_both_sides_agree_at_rest`
  (`crates/holon-file-sync/tests/world/property.rs`), with the fixed case "the store refuses the
  text of a slot".
