---
id: 2026-12-22-a-guard-literal-or-key-panics-the-sql-compiler
date: 2026-12-22
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  The guard-to-SQL compiler panics for a date, list, map or quantity literal,
  for a property key with a quote or a dollar sign, and for an empty path.
---

## Bug
- `Guard::to_sql` returns a `Result`, but some guards end the process instead of giving an error
- Found by code review (holon-work #1347). The guard text cannot make these guards; a guard that is built by hand or deserialized can

## Root cause
All in `crates/holon-pattern/src/pattern.rs`.
- `Operand::Lit` held any `Value`, and `sql_value` panicked for the kinds that have no SQL literal; a NaN gave the SQL text `NaN` and Null gave `x = NULL`
- `sql_ident` asserted that a property key holds no `'` and no `$`
- `block_exists_sql` and `path_exists` asserted that a path has a segment

## Missing piece
- Can the property test reach the state? No: `crates/holon-advice/tests/pattern_agreement.rs` drew only text literals, only the property key `kind` and only paths with a segment
- Would the oracle go red there? Yes: a panic fails the test

## Remedy
- `GuardLiteral` cannot hold the kinds without a SQL literal; its deserialization refuses them
- A property key with a double quote, a backslash or a control character gives `GuardEvalError::UnsupportedPropertyKey`; every other key compiles. An empty path gives `GuardEvalError::EmptyPath`
- The lint rule `archlint/rules/no-panic-in-guard-sql.yml` refuses the macros `panic!`, `assert!` and `unreachable!` in the functions of the crate that have `sql` in their name. It does not see another form of panic (`unwrap()`, `std::panic!`) or a function with another name
- Keystone repro: none. The keystone runs the shipped guards only, and none of them holds such a literal, key or path
