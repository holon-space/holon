# ADR 0008: `sort_key` serialization migration (legacy snapshots)

**Status:** Accepted (2026-05-29) — realized in Phase 8
**Deciders:** Martin
**Context:** On-disk/serialization compatibility after [ADR 0005](0005-children-as-ordered-list.md) removed `Block.sort_key` from the domain entity.

## Problem

ADR 0005 deleted the `sort_key: String` field from `holon_api::block::Block`. But order was already persisted before that change:

- **Loro** docs store sibling order as a tree **fractional index** (the real authority). Historically the domain `sort_key` string was *also* round-tripped through some snapshots.
- **Turso** `block_raw` / matviews keep a `sort_key` **column**.

A reader on the new code hitting *old* bytes must not panic on an unexpected field, and must not silently lose sibling order.

## Decision

The encoding is **retained internally per adapter; only the domain field is removed.** No on-disk or DB schema migration is performed.

1. **Loro adapter — authority is the fractional index, not any serialized domain string.** Children order is read from the Loro tree's fractional index (`LoroBackend`), which the adapter has always stored independently of the domain field. Any `sort_key` value that happens to sit in a legacy snapshot's block metadata is **ignored** — it was never the source of truth.
2. **Turso adapter — `sort_key` column retained.** It is an adapter-internal detail (ADR 0005). Reads sort on it (`ORDER BY sort_key, id`); the sort in `SqlBlockOperations::sibling_keys` absorbs the Turso-IVM "can't ORDER BY in a matview" limitation. **No DB migration.**
3. **Block deserializer drops the unknown field.** `Block`'s `TryFrom`/serde path does not carry `sort_key`, so a legacy row/map that still contains one deserializes cleanly (the extra field is dropped, not an error). Order for that block is recovered from the adapter's own encoding (1 or 2), never from the dropped string.

This is a pure *read-compatibility* decision: new code reads old persisted state correctly because the order authority (Loro fi / Turso column) was always separate from the domain `sort_key` field that ADR 0005 removed.

## Consequences

- No migration script, no schema bump, no rewrite of existing Loro docs or Turso DBs.
- A legacy domain `sort_key` string in old bytes is inert; it cannot drift from the real order because it is never read.
- Forward direction is unaffected: new snapshots simply omit the domain field.

## Verification

`children_order_follows_loro_tree_not_insertion_order` in
`crates/holon-loro-wiring/src/loro_block_query_source.rs` moves a block in the
Loro tree and asserts that `children_ordered` returns the tree order.
`reserved_column_keys_are_stripped_from_properties` in
`crates/holon-loro/src/loro_backend.rs` asserts that a stored `sort_key`
property does not reach the block's properties. No test joins the two: a document with a
stale `sort_key` and a different sibling order.
