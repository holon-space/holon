---
id: 2027-01-02-a-query-that-comes-after-its-row-is-not-drawn
date: 2027-01-02
gap: ORACLE
secondary: null
model: UNMODELLED
status: OPEN
summary: >-
  A block that comes into an open page together with its query sometimes shows
  its title only: no result and no buttons of the view, until something else
  draws the row again.
---

## Bug

Found by a window test, `soft_keyboard_tap_windowed`, that opens the text of an
operation on a fresh page: in some page starts the block of the query had no
result to tap. Card: holon-space/holon-work#2879.

Rate, debug build on a loaded Linux machine: 18 of 480 page starts on main
0d78aa32, and 14 of 480 with the change of the lane that found it, both programs
at the same moment (two-sided exact test p = 0.59). It was not seen in the
running app.

## Root cause

- A row asks whether its block has a query (`has_query_source`) when it is
  interpreted. The answer comes from a list with a change stream of its own,
  read without a subscription: `register_entity_lookups`,
  `crates/holon-profiles/src/lib.rs`.
- The inputs that interpret a row again do not name that list: `RowInputs`,
  `crates/holon-frontend/src/reactive_view.rs`.
- So when the list learns of the query after the last time the row was
  interpreted, the row keeps the shape without a query. In the log of two lost
  page starts the row is interpreted for the last time 16 and 35 ms before the
  late entry. That this entry is the one of the query is concluded from good
  page starts, as the log line does not name the list.

## Missing piece

- Coverage (litmus: can a test reach the state?): yes. Each window test that
  seeds a block with a query into an open page reaches it now and then.
- Oracle (litmus: would an invariant go red?): no. No invariant says that a
  drawn row has the shape that its block gets when it is interpreted now.
- Model: no spec names these two streams. Candidate: the order of the row
  stream and of a lookup list, with the property "at rest, each row has the
  shape of the newest list".

## Remedy

Open: interpret a row again when a list that it has read changes for its block.

`soft_keyboard_tap_windowed` starts a page again when it meets this fault, at
most twice and only before the first key. It asks the app for the shape of the
row now; when that is a query block and the page drew none, the order is shown.
Any other missing block is red at once. Each new start writes a line with the
name of this entry. The repair takes this out again.
