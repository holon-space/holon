---
id: 2026-12-25-messages-advise-to-unshare-while-that-deletes-the-page
date: 2026-12-25
gap: ORACLE
model: none
status: FIXED
summary: >-
  Messages named ending a share as the next step ("unshare", "stop sharing"),
  and that deletes the shared page or block on the device that does it, without
  undo.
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
- Two more said it with the words "stop sharing": the notice about a share
  inside a share (`NestedShareLoaded`) and the refusal to share a page that
  holds a share (`NestedShareRefusal::ContainsShare`). A search for the word
  "unshare" does not find them.
- One gave the same loss without a word for ending a share: the notice about a
  share in two places (`DuplicateMount`) said to delete the other places as
  blocks. The delete of one place ends the share for all of them.

## Missing piece

- "Is there a sequence that reaches this state?" Yes for the notice: a share and
  an edit of the share's file.
- "Would an invariant have gone red?" No: no test read the words of these
  messages for what their advice does. One test demanded the advice.
- Model: the defect is a text, no hand-over and no order of events.

## Remedy

- The notice says where to edit and that the change is still in the file. The
  others say what stopped and warn before unsharing, with one shared sentence,
  `UNSHARING_DELETES_GUEST_COPY`. An owner's page stays after `unshare`, so the
  sentence says who keeps the page. A mount without a recorded side keeps its
  lines too, so `mount_role` names the unshare and has no warning.
- The desktop window cuts a notice after 320 characters. So the warning is a
  line of its own in `NestedShareLoaded` and `DuplicateMount`, and it stands
  before the reason or the list in the pairing refusal and in `mount_role`.
- `an_edit_of_a_shared_block_in_its_file_arrives` expects that such an edit
  arrives without a notice. The tests named `*_warns_before_unsharing` and the module
  `ending_a_share_is_warned_of` read the notices.

## Search by meaning

Words: unshare, stop sharing, leave, revoke, end the share, remove from the
share, and delete, remove, drop, forget or discard a share, mount, peer or
device. Read by hand: each message, operation description and frontend text.

- Warn with `UNSHARING_DELETES_GUEST_COPY`: `BearerTicketEnrollment`, `NestedShareLoaded`,
  `DuplicateMount`, `PairingRefused::ReceiverHoldsMounts`, `NestedShareRefusal::ContainsShare`,
  the refusals in `accept_shared_subtree` and `unshare`.
- Say "delete" themselves, so the person knows what goes: `ShareExitRefused` and
  the refusal in `refuse_removing_shares`.
- Tell what happened, no next step: `LeftSharedPage`, `DeletedSharedPage`,
  `NestedShareRefusal::InsideShare`, the texts of an irreversible delete, the
  errors inside the teardown and the revoke of a peer.
- The description of the operation `unshare` names what it deletes for a
  guest: the mount, the rows and the snapshot. It is no advice.
- Frontends: the share dialog shows `BEARER_CAPABILITY_WARNING`. It says that
  who gets the ticket can read and write "until the share is dropped". It is a
  statement about access and no advice, so it has no warning.
- About an account and not a share: the revoke advice in `oauth_bootstrap`.

## Not repaired here

- The loss of the page on the device of its owner by `unshare`. Repaired with
  holon-work #2126, see `2026-12-26-the-owner-of-a-shared-page-loses-it-on-unshare`.
- The delete of one of two places of a share still ends the share. Card:
  holon-work #2444.
