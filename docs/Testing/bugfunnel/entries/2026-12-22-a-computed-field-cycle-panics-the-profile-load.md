---
id: 2026-12-22-a-computed-field-cycle-panics-the-profile-load
date: 2026-12-22
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  Two computed fields that read each other stopped Holon with a panic: at the
  start for a vault profile, at the declaration of a type, and in the task
  ranking for a prototype block.
---

## Bug
Found by a review of the profile crate, outside an automated test. A profile with
`a_flag: b_flag` and `b_flag: a_flag` stopped the start of Holon.

## Root cause
The shared sort `topo_sort_kahn` panicked on a cycle, and each caller reads text
that a user writes. `TypeRegistry::check` promises to refuse the same types as
`register`, but it did not look for a cycle. `add_computed_fields` changed the
registered type before it sorted.

## Missing piece
The generator of the sort property drew only fields without a cycle. No test
compared `check` with `register`. The failure is a function of one profile, with
no order of events, so no spec models it.

## Remedy
`holon_expr::dependency_order` returns `DependencyCycle`, and its text shows one
real circle (`a_flag -> b_flag -> a_flag`). The parser, the vault admitter,
`check`, `register`, `apply_parsed_profile` and `resolve_prototype` return it as
an error.

Pinned by:
- `computed_fields_are_sorted_or_refused_with_their_cycle` (holon-profiles, any
  edges between up to eight fields)
- `crates/holon-profiles/tests/computed_field_cycle_refusal.rs`
- `crates/holon-profiles/tests/vault_profile_admission_is_history_free.rs`
- `a_prototype_whose_properties_read_each_other_is_refused_with_the_cycle`
  (holon-petri)

Known limits:
- `expr_references` also finds a name inside a string. Two fields that name each
  other only in strings are refused.
- A cycle that exists only after a vault profile and a type profile are joined is
  not refused. There is no sort after the join, so there is no panic.
