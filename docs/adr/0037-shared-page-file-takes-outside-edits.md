# ADR 0037 — The org file of a shared page takes outside edits

**Status:** Accepted 2026-12-01 (Martin: SINK1634 = c), rules completed
2026-12-03 (HOLD1634 = a, F2-1634 = a) and 2026-12-10 (COMMIT1634 = a,
SWAPBACK2-1634 = a, ADOPTBASE1634 = a, BOOTBASE1634, CUTMOVE1634).
Implementation: holon-space/holon-work #1634.
**Deciders:** Martin
**Relates to:**
[Model.md](../Architecture/Model.md) invariant 11 — how the share write-back
works today.
[ADR 0028](0028-sharing-policy-overlay.md) — the share and its capabilities.
[ADR 0036](0036-loro-is-the-only-block-write-authority.md) — an ingested edit
is a normal block operation on the Loro authority.
Spec: `docs/Testing/ModelChecking/ShareFileBase.tla`.

## Problem

A shared page lives in its own shared Loro document, and Holon renders it into
an org file under the vault. The file was a sink: the file-sync controller
skipped its ingest and logged a warning. A user who edited the file in an
editor lost the edit at the next Holon write, which rendered the shared
document over it. Nothing showed the user that the edit was not read.

The write itself had a second hole (F1, found by a TLA+ spike): Holon compared
the file with its last write, then renamed a temp file over it. A save between
the compare and the rename was written over.

## Decision

**D1 — The file of a writable shared page is a replica.** An outside edit is
read into the shared document through the normal operation path and reaches
every peer. Convergence between devices still travels only through Loro/P2P,
never through the file (Model.md invariant 11).

**D2 — A persisted Base per file.** The org-file component keeps the bytes it
last wrote to each file as its Base, and the bytes it is about to write as
its Intent, in `<vault>/.holon/bases/`. These files are device-local and never
synced. An outside edit is the delta Base → disk text, applied as id-keyed
block operations. No ingest runs without a Base.

**D3 — Write by swap.** The component writes a mount file by exchanging a
temp file with it in one step: `renamex_np` with `RENAME_SWAP` on macOS,
`renameat2` with `RENAME_EXCHANGE` on Linux and Android. The swapped-out text
is what was on disk at the instant of the write. Where the OS or the file
system refuses the exchange, the component raises the visible
`mount-swap-refused` condition and does not write the file. No
compare-then-rename path exists for a mount file.

The component takes the swapped-out text only from a regular file at the temp
path, opened without following a link, that has one name or is the page file
it read before the exchange. It reads that text through the handle it opened
at the temp path after the exchange, so a save by rename is not missed. The
`file` row keeps the identity of the page file (`exchange_inode`) from before
the exchange until the write ends, so a boot and a hold exit use the same
rule after a stop.

**D4 — Swap back.** If the swapped-out text equals the text the render read,
the write commits: Base := Intent, and the Intent is cleared. Otherwise the
user saved after the read: the component swaps the user's text back, keeps
the old Base, clears the Intent, and ingests the save against the old Base.
If the user saves again during the swap back, the older save goes back on
disk for the normal ingest, and the newer save goes to a kept copy in
`<vault>/.holon/kept/` with a visible condition that names the file and the
copy. The component writes the page again only when the temp path is empty.

When the swap back, the kept copy or the removal of the temp file fails, the
write stays open: its Intent, the `file` row and the temp file stay, and a
visible condition names the temp file. The component ends the write at the
next write or read of the page and at the next boot, always with one rule. A
text at the temp path that the component does not know goes back on the page
while the page still holds Holon's text and the `file` row records the
exchange. If the file there is not the recorded page file, it can be a save by
rename or a file of another program: before it goes back, Holon's text goes to
a kept copy with a visible condition. Beside a newer text, or with no recorded
exchange, the text at the temp path goes to a kept copy. Then the component
stores the text that it knows at the page as the Base, clears the row, and
clears the Intent, in this order. A file at the temp path that the rule of D3
does not accept stays there until the user moves it. "Publish it here" stores
no Intent, because the shared document does not hold its new blocks yet: a
row with an identity and no Intent is its open write.

**D5 — A save while a write is open waits.** A watcher event that arrives
while an Intent is open waits for the commit, then diffs against the new
Base. It never holds the file.

**D6 — Holds, each with exits.** The component holds a file (reads nothing
in, writes nothing, raises `share-file-held`) only:
- at boot, when the file has no Base. A file whose bytes equal the current
  render (byte-equal, the same render function as the write) is adopted as
  its Base instead;
- at boot, when the user edited a block that an open write changed (D8);
- at boot, when the temp path of an open write holds a file that D3 does not
  accept (D8);
- when the file declares a block id that belongs to another document.

The exits: discard my file edit; keep a copy in `<vault>/.holon/kept/`; and,
for a foreign id, publish it here as a new block with a fresh id. When the
page is no longer in Holon, its file has the only copy of the text, and
discard is refused. No block
moves across documents; when the source no longer holds the block, the
condition says that links to the old block break. There is no size limit and
no mass-change rule.

One read of the held file gives the kept text, the page id and the text that
the write of the exit starts from. The exit writes that file only. A save
after that read stops the write: the file keeps the save and stays held. The
temp file and the Intent go only after the write landed, or after their text
is kept.

While a file is held, no other path writes, moves or removes it, and none
makes a second file for its page. A new title moves the file when the hold has
ended. The condition shows exactly while an exit is possible: it goes when the
user deletes the file or takes the edit back.

**D7 — The container title of a block share is not shared content.** An edit
of it is refused with a warning, and the title line is rendered again. The
rest of the same save is ingested.

**D8 — A crash picks the base per block.** A boot that finds an open Intent
compares each block that the Intent changed: equal to its Intent text, the
write landed; equal to its Base text, it did not. A block that Holon changed
and the user then edited is read against the old Base, with a
`crash-write-ambiguous` condition that names the file and the block. A mount
file in that state is held: an edit of a shared page goes to all peers, so
Holon does not guess. The hold is for a boot only. A session knows which text
its own write left at the page.

One case looks the same as a write that did not land: the user took back
exactly what the write changed, for example deleted the block that it added.
Holon then keeps its version: the user sees it in Holon, not in the file.

The boot reads the temp path before it ends the Intent, with the rule of D4.
It removes a temp file only when its text is the Base, the Intent, the text of
the page, or in a kept copy. When the copy fails, the file is held. A file at
the temp path that the rule of D3 does not accept stays where it is. The file
sync starts and holds only that page, with a condition that names the path: one
refused file must not stop the sync of the other pages
(`another_file_at_the_slot_stops_only_its_page` in
`crates/holon-orgmode/tests/a_registered_mount_file_takes_edits_after_boot.rs`).

**D9 — The model.** `ShareFileBase.tla` checks D2-D6 with the invariants
`NoUserEditLost` (every user edit is in the document, the file, the temp
file, a kept copy, or discarded by the user's choice), `NoPlantedTextRead`
(no text of a file with a second name that another program put at the temp
path gets into the document, the page or a kept copy), `NoSilentReplacement`
(a file that the component did not record replaces the text of the page only
when that text is in a kept copy), `OldPageNeverRefused` (the component always
accepts the page file that it moved to the temp path),
`NoOwnWriteIngested` (Holon's own render is not read in as a user edit),
`NoIngestWithoutBase`, and `HoldOnlyAtBoot` (a hold starts only at boot or for a foreign id).
The model has no deletes and one version of each block. After a stop in a hold
exit the next boot can read a discarded edit, or a line that a peer deleted,
in again. The compare-then-rename write and an exit that reads the file a second time for
its write violate `NoUserEditLost`, and a hold of a runtime save violates
`HoldOnlyAtBoot`. `NoStoreEditLost` states that an ingest takes no edit out
of the document; an ingest that replaces the store text with the file text
violates it. `run.py` keeps them as expected-red configurations.

## Consequences

- The user can edit a shared page in any editor; the edit reaches peers.
- The vault grows a device-local `<vault>/.holon/` tree (`<vault>/.holon/bases/`, `<vault>/.holon/kept/`) that the
  scan never ingests and that no peer receives.
- A file system without an atomic exchange cannot hold a writable mount file:
  the write stops with a visible condition instead of risking a lost save.
- A hold blocks writes of that file until the user picks an exit; peer edits
  wait in the shared document.

## Open

- Read-only shares (the refusal of an outside edit, the file mode): card
  #1703.
- A move of a block across documents, which would turn "publish as a new
  block" of a cut into a move: card #1798.
