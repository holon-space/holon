---
id: 2026-12-24-a-whole-text-write-mixes-letters-with-another-devices-delete
date: 2026-12-24
gap: COVERAGE
secondary: ORACLE
model: none
status: FIXED
summary: >-
  One device writes a new text into a block while another device deletes or
  rewrites the old one: after the sync, typed words miss letters, deleted
  letters are back, or two values are mixed into one that nobody typed.
---

## Bug

Found by a probe of Loro for the split of a synced file (holon-work #1812), not
by a test. The card is holon-work #1834. Examples, old text, one device's new
text, the other device's edit, merged text:

- `xyz`, `wyz`, deletes `y`: `wz`. The typed `y` is lost.
- `at 10:30 in`, `at 10:45 in`, `at 11:30 in`: `at 11:45 in`. Nobody typed it.
- `丁丂`, `七丂丄`, deletes `丂`: `七丂丄`. The deleted sign is back.
- A rewritten word that was bold or a link loses the mark, or keeps it on a
  part.

## Root cause

A whole-value write (`update_text_field`, `LoroTextCellBacking::apply_replace`)
called `LoroText::update`, which compares letters. A letter that is equal by
chance counts as kept, so it goes away with the old word. Its refined diff also
joins short kept runs into the rewrite, so a letter that did not change is
written new and survives the other device's delete.

## Missing piece

- "Can the generator reach it?" In part. `PeerEdit::Update` can race a write of
  the primary, but `PeerCharEdit`, a peer's letter edit, was never drawn.
- "Would an invariant have gone red?" No: the keystone's reference merges real
  Loro docs with the same write (`multi_peer::update_block`), so both sides had
  the fault.
- No spec models the identity of letters. This is a law of the merge, not an
  order of events, so a property-based test holds it and TLC does not.

## Remedy

- `holon_loro::block_text_write::write_block_text` compares whole words and is
  the one way to write a whole value. The root `clippy.toml` refuses
  `LoroText::update` and `update_by_line`.
- `text_write_keeps_deletes_pbt` (holon-loro) judges both production writers
  with an own model of the words: typed words stay complete and in order,
  deleted ones stay deleted, both devices agree, and marks stay on their word.
- `PeerCharEdit` is drawn in the keystone.
- Visible, and accepted: two devices that change one word at the same time give
  both words, without a blank between them.
