---
id: 2027-01-01-a-line-put-below-nothing-is-in-no-file
date: 2027-01-01
gap: COVERAGE
model: none
status: FIXED
summary: >-
  An agent or a program could put a line without the page mark below nothing,
  by move_block, move_to_position or create; the line was then in no file,
  without a word.
---

## Bug
A line below nothing that is no page belongs to no org file. An agent's
`move_block` or `move_to_position` with the parent `sentinel:no_parent`, or a
`create` with no parent and no `Page` tag, was accepted, and the line left its
file. Nobody was told. Found by an agent that probed the ways to the top level,
not by a person. The person's gestures do not reach it: a drag names the row it
is dropped on, and Shift+Tab stops below the page.

A `create` that left `parent_id` out, also of a page or of a block that was
there, was refused by both stores in words that name no way out.

## Root cause
`OperationEngine::rehomed_root` (`crates/holon/src/api/operation_engine.rs`),
the door that every write of the engine passes, judged a new parent only for
the keywords of the new document. A parent of none was a parent like any other.

## Missing piece
- Litmus COVERAGE: the shared undo property (`crates/holon/src/testing/person_undo.rs`)
  moved its line only between two lines, and no test drew a move or a create to
  the top level.
- Model: no order of events or hand-over is involved.

## Remedy
The door refuses a line without the page mark below nothing, in words that name
the line and both ways out (a parent, or the page mark). An undo that gives a
line its old place back, and a write that comes from a peer or a file, stay
allowed. `OperationEngine::name_parent` names the parent a `create` leaves out:
a block that is there keeps its own, a new one goes below nothing. `rehome_entity` moves a leaf there through the dispatcher and never
meets the door. Holon's own places (`crates/holon-api/src/own_places.rs`, today
only "Proposals") stand there without the mark; Holon alone creates them, and a
command that creates a block with such an id is refused. The shared undo property draws the moves and creates to the top
level over both stores.
