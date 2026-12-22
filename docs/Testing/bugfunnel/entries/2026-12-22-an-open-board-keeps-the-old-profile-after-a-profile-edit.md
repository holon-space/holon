---
id: 2026-12-22-an-open-board-keeps-the-old-profile-after-a-profile-edit
date: 2026-12-22
gap: ORACLE
secondary: COVERAGE
model: none
status: FIXED
summary: >-
  After an edit of an entity profile, the cards of an open board show the old
  profile until the next row change. A board card also does not change to its
  focused form.
---

## Bug
Found by the settle property of holon-frontend while its cases were extended,
and by reading the drivers; not measured in the running app. The board is a
shipped view that draws its cards with `render_entity()`. Expected: an open view
shows what a new first paint of the same rows shows. Observed: the board keeps
the old profile and the old focus.

## Root cause
A driver re-interprets rows only for the inputs it subscribes to
(crates/holon-frontend/src/reactive_view.rs). `create_grouped_driver` subscribed
to the rows and the space. The interpret of a card reads the profile and the
focus too. An input that a driver did not subscribe to was also not in
`UiWatermark::owed()`, so a wait for a settled view ended with old rows in it.

## Missing piece
- ORACLE: the settle property drew profile and focus changes under a
  board, but stopped the judgement of the rows there, as a named known defect.
- COVERAGE, keystone: no transition for a profile edit under an open board was
  found in crates/holon-integration-tests/src/pbt.

`model: none`: the input was not connected at all, so no order of the same
events shows it without a further row change.

## Remedy
Fixed for the board. The grouped driver has the inputs space, profile and focus
of the flat driver. Each one is in `owed()` until the cards show it.

`every_owed_driver_settles_on_found_cases`
(crates/holon-frontend/tests/driver_settle_schedule.rs) is red on the old code
for the board under a profile edit and under a focus change, and green on the
new code.

An open tree still keeps the old profile of a row until the row is built again
(card #2153): with the present way to update a row, a profile edit would delete
unsent text in a chat box of the tree. The settle property names this exception,
and `a_profile_edit_keeps_the_text_typed_into_an_open_tree` guards the text.
