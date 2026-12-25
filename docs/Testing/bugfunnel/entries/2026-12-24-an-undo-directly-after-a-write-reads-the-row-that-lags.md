---
id: 2026-12-24-an-undo-directly-after-a-write-reads-the-row-that-lags
date: 2026-12-24
gap: ENVIRONMENT
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  In a Loro session an undo directly after a move, a create or a typed letter
  is refused with "state changed under undo", although nobody else wrote.
---

## Bug
- A person moves or creates a block, or types a letter, and presses undo at once: the change stays
- Found by an agent with a probe: 200 times a write and an undo at once, unoptimized test build; 23 of 200 undos of a move and 55 of 200 undos of a create were refused

## Root cause
- `SqlUndoStateReader::field_value` read the present value from the SQL row
- In a Loro session the Loro document accepts the write, and the row follows some milliseconds later

## Missing piece
- Does the failing path run in the keystone: yes, but each keystone step waits until the row has settled, so no undo meets the lag

## Remedy
- The reader takes the id, the parent, the text (#2366) and the properties of a block from `WriteAuthorityReads`, the store that accepted the write
- `an_undo_does_not_depend_on_the_row_that_lags` puts the old row back by hand before each undo, so the lag is forced
- A spec does not pay off: the undo has one reader now, and it does not depend on the projection
