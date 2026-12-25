---
id: 2026-12-25-messages-advise-to-unshare-while-that-deletes-the-page
date: 2026-12-25
gap: ORACLE
model: none
status: FIXED
summary: >-
  Six messages named unsharing as the next step, and unsharing deletes the
  shared page or block on the device that does it, without undo.
---

## Bug

Found by reading the code (holon-work #2434), not by a test. A person edits the
line of a shared block in its file. The notice in the condition list says
"unshare instead of editing". A person who does it loses the block.

## Root cause

- The messages were written as if ending a share kept the content.
- The same advice stood in the notice about a peer that joined with the ticket,
  the pairing refusal, the refusal of a share without a kind record, the refusal
  of a delete without a recorded role, and the refusal of an internal id.

## Missing piece

- "Is there a sequence that reaches this state?" Yes for the notice: a share and
  an edit of the share's file.
- "Would an invariant have gone red?" No: no test read the words of these
  messages for what their advice does. One test demanded the advice.
- Model: the defect is a text, no hand-over and no order of events.

## Remedy

- The notice says where to edit and that the change is still in the file. The
  five others say what stopped and warn before unsharing, with one shared
  sentence, `UNSHARING_DELETES`.
- `an_edit_of_a_shared_blocks_place_says_what_to_do` reads the notice after an
  edit of the file. The tests named `*_warns_before_unsharing` read the others.

## Not repaired here

- Unsharing still deletes the page on the device of its owner. Card: holon-work
  #2126.
