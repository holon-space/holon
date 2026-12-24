---
id: 2026-12-24-an-undo-of-a-block-property-overwrites-another-writers-change
date: 2026-12-24
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  One undo of a task state (or of any other block property) takes back a
  change that an agent made after it, without a message.
---

## Bug
- A person clicks the state toggle, an agent sets the task to CLOSED, the person presses undo: the task has no state any more, and the answer is "applied"
- The same with redo, and with each other block property
- A second form: a pick of the keyword that the block already has stores an undo step, so the next undo changes nothing
- Found by an agent that examined the red keystone seed of `2026-12-24-the-reference-counts-a-toggle-of-several-clicks-as-one-undo-step`

## Root cause
- `set_field` of both block stores (`sql_operation_provider.rs`, `loro_block_operations.rs`) reported no `FieldDelta` for a value in the properties bag
- `Precondition::forward` was empty then, so `check_stale` had nothing to compare
- `changes_are_vacuous` reads an empty list as "changed", so a write of the present value was journaled

## Missing piece
- Could the keystone generate it: in principle yes, but it needs a toggle, an agent's state edit of the same row and an undo directly in this order, and no fixed case has them
- Would an oracle go red: yes, the reference keeps an agent's state across an undo (`carry_block_text_across_history`)
- No test on the operation layer mixed the steps of a person with those of another writer

## Remedy
- Both stores report the old and the new value of a block property, and `SqlUndoStateReader` reads properties
- `holon::testing::person_undo` is the shared property (generator, model, run); `undo_takes_back_own_step` runs it over the SQL store and over the Loro store
- Model question: the order of the events was right, the check had no value to compare
- Open: writes of tags, of marks, and of a pantry amount still report no change that the check can read
