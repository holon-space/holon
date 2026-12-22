---
id: 2026-12-22-a-fractional-number-is-read-as-another-integer
date: 2026-12-22
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  `Value::as_i64` cuts a float to an integer: 1.9 is read as 1, NaN as 0 and
  1e300 as the largest i64, so an operation can act with a wrong number.
---

## Bug
- An operation parameter, a panel sequence or a block time that holds a float is read as another integer, without an error
- Found by code review (holon-work #1348). No wrong action in the running app is known

## Root cause
- `Value::as_i64` in `crates/holon-pattern/src/value.rs` used the cast `f as i64`, which cuts the fraction, gives 0 for NaN and the nearest limit for a value out of range
- `TryFrom<Value>` for i64, i32 and u32 and `get_i64` go through it

## Missing piece
- Can a test reach the state? No: the accessor test in `crates/holon-api/src/tests.rs` read no float as an integer
- Would the oracle go red there? No test stated which floats are integers

## Remedy
- A float is read as an integer only when it has no fraction and fits an i64; all other floats give `None`, and the callers that need a number return their error
- Property test: `a_float_is_an_integer_only_when_it_is_that_integer`
- Keystone repro: none. The operation parameters that the keystone draws are integers already
