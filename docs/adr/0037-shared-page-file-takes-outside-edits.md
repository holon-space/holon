# ADR 0037 — The org file of a shared page takes outside edits

**Status:** Accepted 2026-12-01 (Martin: SINK1634 = c), rules completed
2026-12-03 (HOLD1634 = a, F2-1634 = a) and 2026-12-10 (COMMIT1634 = a,
SWAPBACK2-1634 = a, ADOPTBASE1634 = a, BOOTBASE1634, CUTMOVE1634).
Implementation: holon-space/holon-work #1634. Amended 2026-12-26 — the file of
a shared page follows the rules of every page file (D2-D9); see
[ADR 0038](0038-file-sync-core.md).
**Deciders:** Martin
**Relates to:**
[Model.md](../Architecture/Model.md) invariant 11 — how the share write-back
works today.
[ADR 0028](0028-sharing-policy-overlay.md) — the share and its capabilities.
[ADR 0036](0036-loro-is-the-only-block-write-authority.md) — an ingested edit
is a normal block operation on the Loro authority.
[ADR 0038](0038-file-sync-core.md) — the file sync.

## Problem

A shared page lives in its own shared Loro document, and Holon renders it into
a file in the vault. A file that Holon only writes loses the edits of a person:
the next write renders the shared document over them, and nothing shows that
the edit was not read.

A compare of the file followed by a rename over it has a second hole: a save
between the two steps is written over.

## Decision

**D1 — The file of a writable shared page is a replica.** An outside edit is
read into the shared document through the normal operation path and reaches
every peer. Convergence between devices still travels only through Loro/P2P,
never through the file (Model.md invariant 11).

**D2 — The base is the one of the file record.** A shared page has a
`FileRecord` like every page (ADR 0038 FS-record.a), with its base text in
`<vault>/.holon/bases/`. Records and base texts are on one device and are never
synced. An outside edit is the difference between the base and the text of the
file, applied as block operations by id. Without a base the file is taken in
too, and then no line counts as deleted.

**D3 — Write by exchange.** Holon's text goes into a slot, and the slot and the
page file change places in one step (ADR 0038 FS-slot.a). The text in the slot
is what was in the page file at that instant. A disk that refuses the exchange
gets no write, and a notice says so. No compare-then-rename path exists.

**D4 — The text that came off is taken in from the slot.** When it is not the
text that the write expected, a person saved after the read: the text is taken
in against the text that Holon expected there. It does not go back over the
page, because a second exchange could meet a second save.

**D5 — A save while a write is open is an edit.** It is taken in against the
text of the open write or the text before it; the slot says whether the write
landed. It never holds the file.

**D6 is removed.** No file is held. A line whose id belongs to another document
is a move or a copy like between two normal pages, and a file without a base is
taken in, so no case is left in which the user must choose first.

**D7 — The container title of a block share is not shared content.** The store
makes that title from the mount and refuses a change of it. The text of the file
that changes it is refused as a whole, with a notice.

**D8 — After a crash the slot decides.** The open write is saved before the
first step on the disk. The next start reads the page file and the slot: when
the slot holds the text that came off, the write landed, and another text in the
page file is an edit of the user. The sync of the other pages goes on in every
case.

**D9 — The model.** The rules above are the ones of every page file, and their
specs know no share: `FileCrash.tla` (a stop between a decision and its
effect), `FileSlot.tla` (the open write and the slots) and `FileMove.tla`
(lines that go from one page file to another), in
`docs/Testing/ModelChecking/`. No spec models a peer beside the file.

## Consequences

- The user can edit a shared page in any editor; the edit reaches peers.
- An edit of the file goes to all peers without a question.
- A shared page needs no rule of its own in the core of the file sync. Its
  document is a matter of the store port: no commit covers two documents.
- A disk without an exchange of two files cannot hold a writable page file: the
  write stops with a notice, so no save is lost.

## Open

- Read-only shares (the refusal of an outside edit, the file mode): card
  #1703.
- A move of a line between a normal page and a shared page works in the files.
  Inside Holon it is refused.
