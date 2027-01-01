---
id: 2026-12-30-lines-of-a-page-without-its-mark-stand-in-two-files
date: 2026-12-30
gap: COVERAGE
secondary: null
model: UNMODELLED
spec: docs/Testing/ModelChecking/FileWaitBack.tla
status: FIXED
summary: >-
  A page that lost its mark goes below a line of another page and comes straight
  back to the root. Its lines then stand in both files, and no notice says so.
---

## Bug
- In Holon each line stands once, on the disk twice. An edit in the other file is not taken in
- When the person then deletes the own file of the page, the lines go from both files and from Holon
- Found as a red that came and went in the app test `a_page_without_its_mark_goes_down_and_up`: 17 of 44 runs on the Mac. Card: #2756

## Root cause
- `decide/write.rs` kept each line below a block without a page mark, because it could not say where the line lives (`NotReachable`). The take-in had no answer for such a line either
- Behind it a wait that never ended. The write of the other file waits for the own file of the page. It held the hash of the last sync also while the own file was gone. A new file with the same text has the same hash, so nothing asked for the other file again

## Missing piece
- Litmus COVERAGE: the app test drew one pause length, and the world of the core tests called a root block without a mark a page, which the app does not do. So no core test could reach the state
- Litmus ORACLE: with the state drawn, "each line is in one file" goes red
- Model: UNMODELLED, no spec named the function that keeps the line; none had a file of another page that goes and comes back with the same text

## Remedy
- One decision says on which page such a line lives (`decide/moved.rs`, `with_unmarked_pages`), for the write and for the take-in. A word that both sides changed goes to a kept copy, and the notice names the page and the line
- A wait for a file that is gone holds "nothing" (`decide/write.rs`, `net/places.rs`)
- `tests/world/files/unmarked.rs` draws the pauses, edits on both sides, stops, lost messages and refused files
- `FileWaitBack.tla` finds it: `OneCopy` is violated in `FileWaitBack_m2s0noGoneCounts.cfg`. The net has its own look at the file there, which can be older than the disk: without the look of the job `FewWrites` is violated, with an old look over a newer one `SeesTheDisk`
- Known limit: a wait that an older version saved with the old hash, beside a file that is back before the start, ends with the next write of that file. Until then the lines stand in both files
