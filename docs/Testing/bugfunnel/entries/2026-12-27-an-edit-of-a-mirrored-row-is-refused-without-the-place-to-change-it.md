---
id: 2026-12-27-an-edit-of-a-mirrored-row-is-refused-without-the-place-to-change-it
date: 2026-12-27
gap: ORACLE
secondary: COVERAGE
model: none
status: FIXED
summary: >-
  An edit of data that a connector only reads was refused with "No provider
  registered for entity", which does not say where the person can change it.
---

## Bug

Holon shows rows that come from another program. When the connector only reads
them, an edit, a new row and a delete were refused with "No provider registered
for entity: ...". Nothing was written, but nobody was told where to make the
change. Found by the boot test
`mirrored_entity_keeps_the_connector_as_its_only_write_authority`, red on main in
nearly every gate run (holon-work#456): it still demanded a local writer.

## Root cause

- `go_live` (`crates/holon-app/src/mcp_integrations.rs`) gives a writer only to a
  type that the connector writes. A mirror that is only read has none, which is
  right: a trial with a derived writer offered the operations, and each one
  failed with "no such table: fk_fake_feed_raw".
- The dispatcher took the missing operation of such a mirror for a wiring error,
  because it could not tell it from one of an entity that the connector writes.
- The test looked for the writer directly after the start, but the connector
  comes in the background. With a cold start it was too early nearly each time.

## Missing piece

- "Is there a transition sequence that reaches this state?" The boot test reached
  it; the keystone dispatches only to the entity that the connector writes.
- "If a case had hit this state, would an invariant have gone red?" It did, for
  the wrong reason: the test demanded a writer that cannot work. No test looked
  at the words of the refusal.
- No order of the same events makes the wrong words go away, so `model: none`.

## Remedy

The dispatcher refuses such a write with `EditRefused::ReadOnlyMirror`: "This
comes from <name>. Change it there." The boot test is now a property over drawn
connectors, two starts, writes before and after the connector is live, and
refreshes between the writes. It waits until the connector is live.

Open: an `editable_text` on a mirrored row writes to `block.set_field`
(`crates/holon-frontend/src/editor_view_model.rs`), so its refusal has other
words. No shipped integration shows such a widget.
