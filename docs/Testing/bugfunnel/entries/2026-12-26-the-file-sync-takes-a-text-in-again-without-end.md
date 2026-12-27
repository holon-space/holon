---
id: 2026-12-26-the-file-sync-takes-a-text-in-again-without-end
date: 2026-12-26
gap: COVERAGE
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  The new file sync takes the same text in again and again, so Holon never comes to rest and writes its records without a pause.
---

## Bug

Found by an agent that read the trace of a run, before the new file sync
landed. Two ways lead to it:

1. A person copies the file of a page and types in the copy. Holon refuses the
   copy, because the page has a file already. The page changes in Holon. Then
   the copy is saved with a text that is no page.
2. A page is saved two times while the store does not answer. The page changes
   in Holon. A third save ends in the middle of a letter.

No text goes. Holon uses the processor and the disk without end.

Rules of the new file sync that it broke (holon-work #1987): R6 (what is owed ends) and R7 (one bad file does not keep the others from rest).

## Root cause

- Way 1: a refused file keeps the list of the rows that it waits for. A change
  of the first file ended this wait, and the refused text stayed the same. So
  the wait was "ended" for ever. `lines_are_refused`
  (`crates/holon-file-sync/src/net/places.rs`) stops this, but it left out a file without a last
  sync.
- Way 2: `crates/holon-file-sync/src/net/ends.rs` asked for the earlier text, and the job decided
  on the later text at the same path. Only a decision on the earlier text ended
  the request.

## Missing piece

- Could a test generate it? No. No case saved an unreadable text into a file that waited already.
- Would an invariant have flagged it? Yes. "Holon comes to rest" and "no job starts again without news" are red for it.

## Model

An order bug. No `Models:` line names `places.rs` or `ends.rs`. A spec does not
pay off here: the fault is in the test that says if a wait ended, not in the
order of the steps.

## Remedy

- Done: a refused text without a last sync does not end its own wait.
- Done: an earlier text is not asked for beside a later one at the same path.
- Way 1 is found by `files_a_refused_copy_rests_when_its_page_changes`
  (`crates/holon-file-sync/tests/world/files/endless.rs`).
- Way 2 is found by `a_page_rests_when_its_last_text_is_cut_or_garbled` and
  `a_page_rests_when_a_cut_text_follows_many_steps`
  (`crates/holon-file-sync/tests/world/endless.rs`).
