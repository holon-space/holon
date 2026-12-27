---
id: 2026-12-27-a-killed-pass-leaves-a-changed-entry-in-the-database-only
date: 2026-12-27
gap: ENVIRONMENT
secondary: COVERAGE
model: UNMODELLED
status: FIXED
summary: >-
  Holon is killed while it shows a changed entry: the change is in the database
  only, and the next change of the same entry removes it there too.
---

## Bug

- Found by reading the code, then shown with a killed process
- A person changes one field of an entry, and the process dies in the pass that writes the row
- The next start shows the change. When the person changes another field of the same entry, the first change goes from the database, the screen and the document
- A new entry is shown at the next start and is not in the document
- When the document cannot be saved, the table showed the change although a notice said that the pass had failed

## Root cause

- `project_entity_rows` in `crates/holon-loro/src/loro_sync_controller.rs` wrote the typed rows at the start of a pass, and the save of the document came at its end
- A typed row is replaced by the row of the document (`clear_absent`), so a field that only the database has is cleared

## Missing piece

- "Is there a transition sequence that reaches this state?" No. The keystone restarts sessions with typed entries under the SQL authority only, and no test ended a process inside a pass
- "If a case had hit this state, would an invariant have gone red?" Yes, a comparison of the row with what the person wrote
- Model: no `Models:` line names `project_entity_rows`. A spec does not pay off: the order is one save before one write in one function

## Remedy

- The pass reads the rows, saves the document and then writes the rows. A failed save fails the pass, which is tried again and raises the notice
- `killed_sessions` in `a_join_keeps_persons_and_types` draws edits, stops, kills, a process that dies inside the pass, and a save that fails
