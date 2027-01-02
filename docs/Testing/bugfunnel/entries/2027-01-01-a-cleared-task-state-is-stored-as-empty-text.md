---
id: 2027-01-01-a-cleared-task-state-is-stored-as-empty-text
date: 2027-01-01
gap: ORACLE
secondary: COVERAGE
model: none
status: FIXED
summary: >-
  A person who takes the task state off a line left the empty keyword in the
  store, and the next write of the page said its file cannot hold all values.
---

## Bug
- Found by a drawn keystone case (the check of the notices), shrunk to four steps: paste a copy, open the page, set TODO, clear.
- The app shows "The file of <page> cannot hold all values of the page" for a value that is no value.
- A click on the state box, Cmd+Enter, the leader key, the terminal interfaces, a deletion of the keyword in the text, and an agent's `set_field` or `cycle_task_state` all stored the empty keyword. An agent's patch without a state and the usual undo cleared properly.

## Root cause
- The engine turned `set_field task_state ""` into a write of the keyword "" instead of a clear (`crates/holon/src/api/operation_engine.rs`, `classify_task_state`; `state_in_ring` returns the state "").
- The SQL-only `cycle_task_state` and the Loro `set_state` built the same write.
- The stores then held `task_state = ""`; `Block::task_state()` read it as a state, and the renderer found "" in no keyword list and reported a loss.
- A person saw the notice after each clear, with or without a paste: from the next write of the page until a later write of that page without a loss (`crates/holon-file-sync/src/net/ends.rs`, where a write sets the page's losses; `net/rest.rs` tells them).
- Shown without a paste: a page file with one line, set TODO, clear, wait for the save. Main gives "The file of the page “Chores” cannot hold all values of the page. They stay in Holon only." with "Not in the file: task_state" (`crates/holon-integration-tests/tests/org_suite/a_cleared_task_state_leaves_no_notice.rs`).
- The keystone needed the paste: its model checks the file-sync notices only while it holds a pasted copy (`crates/holon-integration-tests/src/pbt/ref_caps/conditions.rs`, `governed_condition_kinds`).

## Missing piece
- Oracle: the undo property over both stores (`crates/holon/src/testing/person_undo.rs`) modelled a click after DONE as the stored "", and the keystone reference modelled a clear as "" too (`ref_caps/toggle.rs`, `ref_caps/blocks.rs`, with a set that accepted "" or none). So no store invariant could see the value.
- Coverage: no test read the notices after a clear; the keystone reached the notice only in rare draws, because it reads the file-sync notices only while it holds a pasted copy. That gap stays: the keystone is not widened here.
- Litmus: the interaction is generated (yes); an invariant on the stored state would have gone red (no: the models agreed with the fault).
- Model: the fault does not depend on the order of events.

## Remedy
- One place clears: `TaskStateWrite::of` (`crates/holon-api/src/types.rs`) makes the empty keyword a clear; the engine, the SQL cycle, the Loro `set_state` and the shape-gate model use it.
- One place reads older data: `read_stored_properties` (`crates/holon-api/src/block.rs`) reads a stored "" as no state at both store entries (`Block::try_from` and the Loro `read_block_noting`). It writes nothing, so two devices of different versions do not rewrite each other.
- The undo property draws the empty keyword for the person and an agent, models a clear as absent, and checks that the page is written without a loss of the state. Both models of the keystone now model a clear as absent.
- Drawn test of the two store entries: `crates/holon-loro/tests/an_empty_stored_state_is_no_state_pbt.rs`. It also takes the older device's document into a device of this version and back, and both keep what the older device stored.
- Fixed case in `crates/holon-integration-tests/hand-authored-regressions/keystone.jsonl`: `a-cleared-task-state-leaves-no-value-and-no-notice`.
- Drawn test of the notice without a paste: `crates/holon-integration-tests/tests/org_suite/a_cleared_task_state_leaves_no_notice.rs` sets one or two states of the default keyword lists on a line of a page file, with and without Loro, clears, waits for the save and reads the notices.
