---
id: 2027-01-01-a-key-at-once-after-the-first-letter-closes-the-app
date: 2027-01-01
gap: ENVIRONMENT
secondary: COVERAGE
model: UNMODELLED
status: FIXED
summary: >-
  A letter in the empty line of a page without lines and then Tab at once closes
  the app.
---

## Bug
On a page without lines, a letter in its empty line and then Tab, before the
window has drawn the new line, ends the app. Shift+Tab, and Home and then
Backspace, do the same. On a page with lines the tests did not see it. Found by
an agent with a test that sends keys without a pause between them, not by a
person.

The letter is lost. It is not in the org file after the app ended (5 of 5
runs, with Loro), and not in the database (10 of 10 runs, both stores).
- An end of the app at once after the letter, without Tab, loses it in the same
  way (10 of 10). With 300 ms between the letter and the end, the database
  holds it (10 of 10). So the app ends before the letter is written.
- If the Loro file holds it is not known: it did not show the letter in the
  runs with 300 ms either.

## Root cause
The first letter makes a real block, and the focus moves to it. The editor that
has the keyboard is still the one of the empty line until the window draws
again.

- `structural_target` (`frontends/gpui/src/views/editor_view.rs`) compared the
  id of its row with the focus. They differ now, so it returned the id of the
  row: the id of the empty line, which is no block.
- `structural_block_action`
  (`crates/holon-frontend/src/editor_view_model.rs`) asserts that it never gets
  such an id. Nothing catches a panic in a key handler.

Enter was not hit: it took the block that has the focus.

## Missing piece
- Litmus ENVIRONMENT: the failing code does not run in the keystone. Its driver
  makes the block of an empty line and waits for the row before it writes
  (`crates/holon-frontend/src/user_driver.rs`, "Wait for the newborn").
- Litmus COVERAGE: the window tests let the window settle between two keys.
- Model: `Keystroke.tla` has one number for the editor and its block, so an
  editor on a row that is no block cannot be written there, and `Structural`
  needs a block that exists. The fault is a wrong id, not an order in the store;
  the window test draws it directly.

## Remedy
An editor that the focus has left names the block whose text it edits
(`EditorViewModel::edit_target_id`), as its text writes do.
`frontends/gpui/tests/key_after_first_letter_windowed.rs` sends each key at once
after the first letters and compares the lines with those of slow keys.
