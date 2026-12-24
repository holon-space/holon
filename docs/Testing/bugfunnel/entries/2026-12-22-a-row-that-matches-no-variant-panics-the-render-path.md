---
id: 2026-12-22-a-row-that-matches-no-variant-panics-the-render-path
date: 2026-12-22
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  A row that matched no variant of its profile stopped the resolver with a
  panic.
---

## Bug
Found by a review of the profile crate, outside an automated test. Three profiles
reached the panic:

- a profile with only conditional variants, for an entity without a default
- a profile with only computed fields, for an entity without a type
- a profile whose unconditional variant uses a widget that the frontend does not
  have

## Root cause
`resolve_with_computed` and `resolve_with_variants` took it as given that one
variant always matches. No check at load assured this.

## Missing piece
No generator drew a profile without an unconditional variant, or a frontend
without one of its widgets, together with a row that matches nothing.

## Remedy
A profile that leaves rows without a variant is refused at load
(`ProfileRefused`, `TypeProfileRefused`). For the other two ways the resolver
gives the empty `default` profile and the computed values. One WARN names the
variant and the missing widgets.

Pinned by:
- `crates/holon-profiles/tests/profile_is_refused_or_renders_every_row.rs`
- `crates/holon-profiles/tests/malformed_type_profile_refusal.rs`
