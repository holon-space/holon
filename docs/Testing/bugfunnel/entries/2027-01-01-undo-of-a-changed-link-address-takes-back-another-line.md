---
id: 2027-01-01-undo-of-a-changed-link-address-takes-back-another-line
date: 2027-01-01
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  A person changes one letter in the address of a link, or pastes the words of
  a line without their format, and presses undo: the old address or format
  never comes back, and the undo takes back an edit in another line.
---

## Bug
- Found by reading the code during the work on typed text, then shown by a test on main: 30 of 264 runs red, each red cell red in each run.
- Both stores: a changed link address or page name of a link with words of its own.
- Loro only: the same words pasted without their format.
- Loro only: a program sets the text of a line with another link address (`set_field` of the content without the text before it); the address changed, but undo had no step.
- The write changes only the marks; the person sees the change, but undo has no step for it and takes back the step before it, often in another line.

## Root cause
- Both stores reported only the change of the text (`set_typed_text` in `crates/holon-loro/src/loro_block_operations.rs`, `write_content` in `crates/holon/src/core/sql_operation_provider.rs`).
- The Loro store wrote a `set_field` of the content without the text before it as text alone and reported only the text; the marks that the dispatcher read from it followed in a write whose report nobody reads.
- The engine writes no undo step when every reported change has equal old and new values (`changes_are_vacuous` in `crates/holon/src/api/operation_engine.rs`). A change of the marks alone looked like no change.

## Missing piece
- Coverage: the drawn test of typed lines typed letters only; it never drew a new link address or a paste over a line, and it undid each line alone, so no step could reach into another line.
- Model: the fault does not depend on the order of events.

## Remedy
- The stores report the change of the marks when the text is equal and the marks differ; the rule of the engine stays.
- In both stores the marks change has a staleness check (`FieldDelta::new`): an undo after another program changed the address is refused and says why.
  - Another device puts a letter before the link: the places of the marks shift, so undo refuses there too and says why. A told refusal loses nothing.
- The Loro store writes a `set_field` of the content without the text before it with its marks as one value, as the SQL store does, and reports the marks when only they change. A text without marks goes alone as before: an editor that commits the shown label again keeps the stored marks in both stores.
- Property test with fixed cases: `crates/holon-integration-tests/src/pbt/frontend_slice/typed_over_line.rs` (`drawn_lines_hold_the_shown_text` and the `fixed_` tests of addresses and pastes): both stores, undo and redo of each line and then of the whole history, the store, the editor and the page file at both ends, another program's address, a letter of another program before the link, letters typed after the address, a program that sets another address, a restart (no undo, as for typed text).
