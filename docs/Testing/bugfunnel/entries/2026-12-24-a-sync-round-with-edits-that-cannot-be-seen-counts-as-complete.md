---
id: 2026-12-24-a-sync-round-with-edits-that-cannot-be-seen-counts-as-complete
date: 2026-12-24
gap: COVERAGE
secondary: ORACLE
model: UNMODELLED
status: FIXED
summary: >-
  A sync round counts as complete although some edits of the peer cannot be
  seen, because they build on history that did not arrive, and nobody is told.
---

## Bug
Loro accepts an update that builds on history the document lacks. It keeps
those edits in memory and reports them as pending in the import status. The
import of a peer's update dropped that status. Found by an agent that read the
code (#1188).

- Direct sync: the version of the peer was recorded as held, so a later
  compaction could trim history on a false claim.
- Log way: the cursor went past the envelope, so the session did not read it
  again. A restart lost the edits until a new session read the log from its
  start.

## Root cause
`LoroDocument::apply_update_with_origin` and `WriteTxn::import`
(`crates/holon-loro/src/loro_document.rs`) returned `Result<()>`.

## Missing piece
- Coverage: every peer in the tests exports for the version that the receiver
  sent, and every envelope came in the order of the log. No generator drew an
  update without its history.
- Oracle: no test compared the recorded version of a peer, or the cursor, with
  the edits that can be seen.
- Model: no `Models:` line names the import of a peer's update. A spec does not
  pay off: the oracle is one set, and the property test draws the orders,
  repetitions and restarts on the real code.

## Litmus answers
- Is there a transition sequence in the current catalog and wiring that reaches
  this state? No: no transition delivers an update without its history.
- If a test had reached this state, would an invariant have gone red? No.

## Remedy
- Every import returns an `ImportOutcome` that names the edits that wait
  (`crates/holon-loro/src/waiting_edits.rs`), with a limit in bytes.
- `crates/holon-sharing/tests/waiting_edits_pbt.rs` and
  `crates/holon-loro/tests/waiting_peer_edits.rs` draw orders, repetitions,
  restarts and faulty rounds against a set oracle.
