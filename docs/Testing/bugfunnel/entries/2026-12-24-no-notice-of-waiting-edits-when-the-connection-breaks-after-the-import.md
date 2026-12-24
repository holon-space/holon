---
id: 2026-12-24-no-notice-of-waiting-edits-when-the-connection-breaks-after-the-import
date: 2026-12-24
gap: COVERAGE
model: UNMODELLED
status: FIXED
summary: >-
  A sync round imports edits that wait for missing history, then its connection
  breaks or its time limit ends it, and nobody is told that the edits wait.
---

## Bug
The notice that edits wait was raised and ended by the result of the whole sync
round. A round imports first and ends its connection after that. When the peer's
close overtook the end of its stream, when the peer never closed, or when the
connect timeout dropped the round, the result was another error or none at all.
The notice then did not appear, or it stayed although the edits could be seen. A
round that ended late could also raise it after another round had brought the
history. Found by a run of the property test that was red now and then (#1188).

## Root cause
The callers of the round (`crates/holon-loro/src/iroh_advertiser.rs`,
`crates/holon-loro/src/loro_share_backend.rs`) told the user after the round,
not at the import.

## Missing piece
- Coverage: every test peer ended its connection cleanly, so the import and the
  end of the round always had the same result.
- Oracle: present. The property compares the standing notice with a set oracle
  after each round.
- Model: no `Models:` line names the end of a sync round. A spec does not pay
  off: the notice now changes under the write lock of the import, so no order of
  events is left to check.

## Litmus answers
- Is there a transition sequence in the current catalog and wiring that reaches
  this state? No: no transition breaks or stalls a connection after the import.
- If a test had reached this state, would an invariant have gone red? Yes.

## Remedy
- The account of waiting edits (`crates/holon-loro/src/waiting_edits.rs`) raises
  and ends the notice inside the import.
- `crates/holon-loro/tests/waiting_peer_edits.rs` draws how each round ends:
  clean, cut, after another round, or stalled.
