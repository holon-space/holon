---
id: 2026-12-24-a-refused-typed-text-is-gone-without-its-letters-shown
date: 2026-12-24
gap: COVERAGE
secondary: null
model: SPEC-COVERAGE
spec: docs/Testing/ModelChecking/Keystroke.tla
status: FIXED
summary: >-
  When the store refuses the write of a typed text, the editor counts the
  letters as saved, no later write sends them, and the person is not told which
  text is missing.
---

## Bug
A person types in a block and the store refuses the write or fails. The editor
goes on as if the letters were saved. Leaving the block sends nothing. A split,
join or undo behind the text runs without it. When the store does not answer at
all, nobody is told. Found by reading the write path of a typed key. Card: #2231.

## Root cause
- `EditorViewModel::apply_local_edit` takes its new text as the baseline before
  the store has answered, so the refused letters are never sent again.
- Each key was sent on its own, and an operation behind it did not look at the
  answer of the text before it.
- A key that sends the whole text hides the fault, because the next key brings
  the refused letters too. Then only the last refused text of a block is lost.
  With keys that send only their own letters, each refused key is lost.

Red before the fix, on the tree that sends only the changed letters and has no
queue: `typed_letters_reach_the_store_once_or_the_person_is_told`, 54 of 79 fixed
cases. The case was not run on a tree that sends the whole text.

## Missing piece
- Litmus COVERAGE: no test had a store that refuses, fails, panics or stays
  silent at a typed key. Not generatable, so the primary gap.
- Litmus ORACLE: once the case is drawn, "each typed letter is stored one time
  or the person is told" goes red.
- Model: SPEC-COVERAGE. At the time of the find `Keystroke.tla` had no refused
  write and no text that waits in the session, so it could not reach the state.
  Now it has the action `Refuse` and the property `NoSilentLoss`: each typed key
  is in the store, or its editor still shows it, or a notice named it.

## Remedy
- `crates/holon-frontend/src/typed_writes.rs`: a queue in the session keeps one
  typed write per block on the way, keeps a refused text, and lets operations
  wait for the text before them. A text that stays refused is shown whole.
- `crates/holon-frontend/tests/typed_writes_session.rs` drives real editors
  against a store that accepts, refuses, fails before or after the write, panics
  before or after it, or stays silent.
- The spec finds it: `NoSilentLoss` holds in `Keystroke_queue_refuse.cfg` and
  is violated when one rule of the queue is off: `Keystroke_queue_refusedrops.cfg`
  (a refused text is dropped), `Keystroke_queue_leavekeeps.cfg` (a leave does not
  send the kept text), `Keystroke_queue_losssilent.cfg` (no notice names a text
  that is given up).
- The code is compared with the spec by
  `every_editor_run_is_a_behaviour_of_the_keystroke_spec` in
  `crates/holon-frontend/tests/keystroke_conformance.rs`, which draws refusals
  and has fixed cases for them.
- Not modelled: an uncertain answer (an error after the write may have
  happened), the limit for a late answer, and the close of the app. The first
  two are covered by `typed_letters_reach_the_store_once_or_the_person_is_told`.
- Known limit: with an outside write that carries a new write_seq,
  `NoSilentLoss` is violated (`Keystroke_queue_refusefresh.cfg`). By reading, no
  code path makes such a write today.
