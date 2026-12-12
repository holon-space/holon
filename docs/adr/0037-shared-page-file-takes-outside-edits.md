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

**D4 — Swap back.** If the swapped-out text equals the text the render read,
the write commits: Base := Intent, and the Intent is cleared. Otherwise the
user saved after the read: the component swaps the user's text back, keeps
the old Base, clears the Intent, and ingests the save against the old Base.
If the user saves again during the swap back, the older save goes back on
disk for the normal ingest, and the newer save goes to a kept copy in
`<vault>/.holon/kept/` with a visible condition that names the file and the
copy.

**D5 — A save while a write is open waits.** A watcher event that arrives
while an Intent is open waits for the commit, then diffs against the new
Base. It never holds the file.

**D6 — Holds, each with exits.** The component holds a file (reads nothing
in, writes nothing, raises `share-file-held`) only:
- at boot, when the file has no Base. A file whose bytes equal the current
  render (byte-equal, the same render function as the write) is adopted as
  its Base instead;
- when the file declares a block id that belongs to another document.

The exits: discard my file edit; keep a copy in `<vault>/.holon/kept/`; and,
for a foreign id, publish it here as a new block with a fresh id. No block
moves across documents; when the source no longer holds the block, the
condition says that links to the old block break. There is no size limit and
no mass-change rule.

**D7 — The container title of a block share is not shared content.** An edit
of it is refused with a warning, and the title line is rendered again. The
rest of the same save is ingested.

**D8 — A crash picks the base per block.** A boot that finds an open Intent
compares each block that the Intent changed: equal to its Intent text, the
write landed; equal to its Base text, it did not. A block that Holon changed
and the user then edited is read against the old Base, with a
`crash-write-ambiguous` condition that names the file and the block. A mount
file in that state is held.

**D9 — The model.** `ShareFileBase.tla` checks D2-D6 with the invariants
`NoUserEditLost` (every user edit is in the document, the file, the temp
file, a kept copy, or discarded by the user's choice), `NoOwnWriteIngested`
(Holon's own render is never read in as a user edit), `NoIngestWithoutBase`,
and `HoldOnlyAtBoot` (a hold starts only at boot or for a foreign id). The
compare-then-rename write violates `NoUserEditLost`, and a hold of a runtime
save violates `HoldOnlyAtBoot`; `run.py` keeps both as expected-red
configurations.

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
