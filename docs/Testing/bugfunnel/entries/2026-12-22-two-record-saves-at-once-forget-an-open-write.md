---
id: 2026-12-22-two-record-saves-at-once-forget-an-open-write
date: 2026-12-22
gap: COVERAGE
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  When the new file sync saves the records of two files at the same time, one record goes back to its older state and forgets a write that is still open.
---

## Bug

Found in a review of the record store, before the new file sync landed, and shown
by a small program: one of the two open writes was lost in each run.

The open write tells Holon that it removed a line itself. Without it, the missing
line looks like a deletion by the person.

Rules of the new file sync that it broke (holon-work #1987): R5 (memory changes only after the disk took the write).

## Root cause

`save` (`crates/holon-file-sync-ports/src/record_store/mod.rs`) copied all known rows, waited for the
database, and then put its copy in place of the known rows. The save that ended
last put back the older rows of the other one.

## Missing piece

- Could a test generate it? No. The tests made one save after the other.
- Would an invariant have flagged it? Yes. "Each saved record comes back whole" is red for it.

## Model

An order bug. No `Models:` line names the record store. A spec does not pay off:
saves now run one after the other, and the property test draws their order.

## Remedy

- Done: one save runs at a time, and the known rows change only after the
  database took them.
- Found now by `a_record_comes_back_whole_after_a_stop_at_each_step`
  (`crates/holon-file-sync-ports/tests/the_records_come_back_whole.rs`), which draws groups of saves at
  once and saves that the caller drops.
