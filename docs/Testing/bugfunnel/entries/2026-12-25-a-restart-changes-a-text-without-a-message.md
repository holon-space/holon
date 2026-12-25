---
id: 2026-12-25-a-restart-changes-a-text-without-a-message
date: 2026-12-25
gap: COVERAGE
secondary: ORACLE
model: UNMODELLED
status: FIXED
summary: >-
  A device that has a paired device can show a text with its characters in another order after a restart, with no message, and it stays different from the other device after every later sync.
---

## Bug
Found by the property written for holon-space/holon-work#1000 (a paired device
refuses edits after a history trim), run on the code before its repair.

- Smallest case: devices A and B are paired. A types two characters, B types one, they sync twice. B restarts, types one character and restarts: "aababase" is "aaabbase". Nothing is refused and nothing is reported.
- 5,000 drawn cases of 2 to 4 devices: the text changed at a restart in 62, 21 of them with two devices. In 50 of the 62 every cut was at a version that all devices hold.
- After two more full exchanges the restarted device still has the wrong text in all 62. The other devices are right in 60; in the other 2 a sync is refused and more than one device is wrong.
- A device that was paired once and works alone since then: 31 of 5,000 cases.
- In 12 of the 5,000 cases Loro panics in the import on the cut device and the process aborts (line 338 of the pending changes in the oplog of the Loro dependency, then `poisoned LoroMutex`). Smallest case: sync, one edit of one op on A, restart of A, one edit on B, sync.

## Root cause
- `LoroDocument::export_for_save(SaveExport::CompactSnapshotBelow)` (`crates/holon-loro/src/loro_document.rs`) cut the history at the heads of the floor (what every known device holds) plus this device's own heads.
- A load replays the ops after the cut on the state at the cut. An op that was made beside the cut has its base in the part that is gone, so Loro places it elsewhere in the text.
- With an own head above the floor, the cut was also above what the other device holds, so its next edit was refused, or made Loro panic.

## Missing piece
- COVERAGE: `every_edit_reaches_every_peer_with_history_compaction` (`crates/holon-loro/tests/compacted_peer_receives_concurrent_edits.rs`) draws restarts between syncs, but its edits are keys of a map. No drawn edit changed a text.
- ORACLE: nothing compared a document before a save with the document that the saved file loads as.

## Litmus answers
- Is there a transition sequence in the current catalog and wiring that reaches this state? No: the edits of that test write no text, and the keystone two-instance slice has no restart of one side.
- If a case had hit this state, would any invariant have gone red? No: the test looks for keys, not for the text.

## Model
UNMODELLED: no `Models:` line names the trim. The fault is in where Loro places
an op after a load, which a spec would have to take as given; the property runs
the real merge.

## Remedy
- The cut is the newest op that every known device holds and that every later op builds on. Without one the full history is saved.
- The bytes are loaded into a fresh document before they are written. A start outside the floor or beside a later op, or other content, saves the full history; other content is also an ERROR in the log.
- Property `every_edit_is_taken_after_any_trim` (`crates/holon-loro/tests/trim_keeps_history_peers_need_pbt.rs`) draws text edits, exchanges, trims, kills and restarts, and compares the text at each save, each restart and after the last sync.
- Not repaired: a device whose saved history is cut too far already. A text that changed already stays as it is.
