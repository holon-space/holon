# ADR 0038 — The file sync: a pure core, a net that decides when, records of the last sync

**Status:** Accepted 2026-12-26; holon-space/holon-work #1987.
**Relates to:**
[ADR 0032](0032-petri-net-execution-semantics.md) — the rules of the net; its
§9.5 names the places and transitions of this one.
[ADR 0036](0036-loro-is-the-only-block-write-authority.md) — the store that an
outside edit goes to.
[ADR 0037](0037-shared-page-file-takes-outside-edits.md) — what is special
about the file of a shared page.

## Problem

A page is a file in the vault and a tree of blocks in the store. Both sides
change on their own: a person types in Holon, an editor saves, git switches a
branch, another device sends an edit. Nobody can stop the other side, events
are lost or late, and Holon can stop between any two steps.

The sync must keep these properties:

1. No text of a person goes without a notice or a kept copy, except in the
   accepted limits below.
2. An outside edit reaches the store also while the user types without a pause.
3. A stop at any step leaves a state from which the next start goes on.
4. One rule exists once. The app and the tests run the same code.

## Decision

**FS-core.a — The core decides, the shell carries out.** The crate
`holon-file-sync` opens no file and no store and reads no clock.

- `FileSync` takes an `Event` (a file was touched, a page changed, a time
  came, an effect ended) and says which `Effect`s are due.
- `carry_out` runs one effect against the ports, from its first read to the
  rows that it leaves for the net.
- The shell (`crates/holon-app/src/file_sync/`) is one task that owns the core.
  It passes events in, runs effects and passes their ends back. It decides
  nothing about a page or a file.

**FS-three.a — A decision compares three texts.** `decide` gets facts and gives
a plan. The facts are the text of the file, the blocks of the store and the
text of the last sync (the base). The comparison is per line and per value:

- Only one side differs from the base: that side counts.
- Both sides changed different words of one line: both changes stay.
- Both sides changed the same word: the line of Holon stays, and the text of
  the file goes into a kept copy with a notice.
- A line counts as deleted in the file only when the base has it. A line counts
  as deleted in the store only when the store proves it: the store contains
  the version that the record names, and every document that can hold the line
  is loaded.

`decide` is pure. The same facts give the same plan, whatever the order of
their lists.

**FS-net.a — The guards of the net are the coordination rules.** The net in
`crates/holon-file-sync/src/net/` says when a job runs: what waits for which
look, which save comes first, what holds a page back. No lock, flag or queue
beside the net repeats such a rule. One job at a time changes the vault or
the store, so a job never sees half of another one.

**FS-record.a — A record says what was last in sync.** Each file has one
`FileRecord`: its page, the base text with its stamp, the version of the
store, marks for the lines that wait or that are copies, the refusal, the work
that is still owed and the open write.

- The marking of the net is not saved. A start builds it from the records and
  lists the vault.
- `OpenWrite` is saved before the first step on the disk, with the old text, the
  new text and the slot. The next start reads the disk and the slot and finds
  out how far the write came.
- A record is saved only after the store has saved the change that the record
  follows from. A stop between the two repeats a take-in; it loses none.

**FS-ports.a — Ports say what happened and decide nothing.** The core declares
them; the crate `holon-file-sync-ports` implements them.

| Port | Contract |
| --- | --- |
| `FilePort` | reads a file with its stamp, lists the vault, changes one file, looks at a slot, keeps a copy |
| `StorePort` | gives one snapshot, and applies one change to one document |
| `RecordPort` | loads all records, and saves a set of changes in one commit |
| `FollowPort` | does the work that follows a sync, such as rows and images |
| `Format`, `Merge` | parse, render and merge text; pure |

A store change carries the values that it was decided on. When one of them is
different now, nothing is written and the job decides again.
`StorePort::apply_decided` reads, decides and writes in one piece; this keeps
property 2.

**FS-slot.a — A write trades places with the page.** The new text goes into a
slot, a file in the hidden folder .holon of the vault (beside the page when the page is on another
disk), and the slot and the page change places in one step. A save that came before this step is in the slot afterwards, and a later
one is in the page. The file in the slot stays for a time, because an editor can
still have it open: a new text in the slot is taken in like the text of the
page. A new file gets its name only when nothing is at the path. No write
renames over a page.

**FS-proof.a — Only a proof takes a page away.** A file that is not there can
be renamed, be on its way in a git switch, or lie in a folder that nobody can
read. The page goes only after a listing that knew all files at one moment
and named no file with this page. When all known files go together, their
pages stay.

**FS-notice.a — A notice is a function of kept facts.** The facts are the
records and what the disk holds, so a notice is there again after a restart
and ends with its cause. An answer carries what the user saw. When one of the
two sides changed since, the answer does nothing and the question stands
again.

## Consequences

- A new rule about the order of work is a guard of the net. A new rule about
  the meaning of a text is a case of `decide`. A new file format is a `Format`;
  it brings no sync code.
- The shell and the tests call the same `carry_out`. A test that changes the
  disk or the store between two steps needs only other ports.
- The hidden folder .holon of the vault belongs to the sync: slots, base texts and kept copies lie there.
  No listing names it as vault content, and it is on one device only.
- A disk that cannot exchange two files gets no write of a page. The refusal
  is visible.
- The records are needed for the comparison. Without the base of a file, no
  line counts as deleted.

## Accepted limits

In these cases a text can go, or stand at another place, without a notice that
names it:

- Another program has the page open and saves its old text over an edit from
  Holon. A deliberate save of the old text looks the same.
- Holon writes an edit into the file, and then git goes back to an older
  version. The edit is in the git history only.
- Two programs have the same page open, and the one with the older text saves
  last.
- A file is changed and then deleted, switched or replaced within a moment,
  while the disk hangs, Holon stops or a copy takes its place.
- Copies of one line are cut, pasted and edited in several files while Holon
  moves this line.
- Without Loro, a line that a fault takes out of the database looks like a line
  that the user deleted.
- One device deletes a line of a shared page while another device adds a line
  below it.
- A pasted line can be back on its old page after a git switch, and a deleted
  page comes back when an open program saves its file.

Three more behaviours are intended and visible:

- Both sides add a tag to one line: one list of tags stays, and the other goes
  into a kept copy with a notice.
- A line that is copied with its id into another file becomes a line of its own
  with a new id, after a short wait and without a notice.
- A line that the user deletes in the file while Holon writes the same file can
  come back. A notice asks the user to delete it again.
