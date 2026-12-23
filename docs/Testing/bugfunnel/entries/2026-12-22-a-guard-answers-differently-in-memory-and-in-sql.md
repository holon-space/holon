---
id: 2026-12-22-a-guard-answers-differently-in-memory-and-in-sql
date: 2026-12-22
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  The same guard gives another answer in memory than in SQL for an ordered text
  comparison, a boolean, a whole float, a large integer, a text literal on an
  INTEGER column and a property key with a dot.
---

## Bug
- The operation menu reads a guard in memory (`crates/holon-frontend/src/value_fns/ops_of.rs`), the dispatcher reads it in SQL (`crates/holon/src/api/guard_world.rs`)
- A difference shows an operation that is then refused, or hides one that works
- Found by code review (holon-work #1347). No shipped guard is known to give a wrong answer; the guard text can make one today: `integration.configurable == "1"`

## Root cause
All in `crates/holon-pattern/src/pattern.rs`.
- `compare_2valued` compared `Value`s: a stored `true` or `1.0` was not equal to the literal 1, and numbers were ordered through `f64`, so 2^53 + 1 was not above 2^53
- `cmp_2valued_sql` compared without a test of the kind: SQL ordered texts, and the affinity of an INTEGER column changed the literal `'1'` to a number
- `sql_ident` wrote a property key without quotes into the JSON path, so `a.b` read the key `b` inside `a`

## Missing piece
- Can the property test reach the state? No: `crates/holon-advice/tests/pattern_agreement.rs` drew only text cells, only `==` and `!=`, and only the property key `kind`
- Would the oracle go red there? Yes: it compares the binding sets of both evaluators on real Turso

## Remedy
- One comparison rule for both evaluators; the SQL form tests `typeof` first and the property key is quoted in the path
- `GuardLiteral` permits only a text or an integer as a literal, and `Guard::from_body` refuses an ordered text comparison
- The agreement test draws absent, null, text, date, integer, float and boolean cells, every operator and property keys with punctuation; `crates/holon-net/tests/refinement_agreement.rs` draws text, integer, float and boolean cells and every operator. Each found case is a fixed example of the agreement property
- Keystone repro: none. The keystone runs the shipped guards only, and none of them compares these kinds
