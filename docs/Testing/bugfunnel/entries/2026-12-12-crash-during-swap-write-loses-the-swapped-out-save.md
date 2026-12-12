---
id: 2026-12-12-crash-during-swap-write-loses-the-swapped-out-save
date: 2026-12-12
gap: COVERAGE
secondary: null
model: CONFORMANCE
spec: docs/Testing/ModelChecking/ShareFileBase.tla
status: FIXED
summary: >-
  A crash between the swap write of a shared page file and its swap back lost
  the user's save that the swap had moved out, because the port deleted the
  temp file holding it right after reading it.
---

## Bug
- The mount-file write swaps Holon's text in and gets the user's text back
  from the temp path. When the user saved in between, a swap back follows.
- The port deleted the temp file right after it read the swapped-out text,
  before the swap back. A crash between the two left only Holon's text on
  disk, and the next boot took Holon's intent as the file. The user's save was
  lost with no condition shown.
- Found by worker review while mapping the code to `ShareFileBase.tla` in card
  #1634, not by a test.

## Root cause
- `swap_via_temp` (`crates/holon-filesystem/src/fs_port.rs`) removed the temp
  path after the read, so the only durable copy of the swapped-out save was
  memory until the swap back.

## Missing piece
- Coverage: the crate-local harness
  `crates/holon-orgmode/tests/a_registered_mount_file_takes_edits_after_boot.rs`
  had no crash point between the swap and the swap back.
  - Litmus (coverage): no drawn case crashed Holon in that window, so no case
    reached the state.
  - Litmus (oracle): yes, the existing oracle "an outside edit is in the store
    after the step" goes red once the crash point exists.
- Model: `ShareFileBase.tla` keeps `tmpPresent` TRUE until `Commit` or
  `SwapBack`, so the spec was right and the code diverged from it. No check
  compared code steps with the spec until the trace replay
  (`crates/holon-orgmode/tests/share_file_base_trace.rs`), and that replay did not
  observe the temp file on disk (CONFORMANCE).

## Remedy
- The port leaves the swapped-out text at the temp path; the controller
  removes it only at `Commit` or after the swap back (`remove_swap_temp`,
  `crates/holon-filesystem/src/file_sync_controller.rs`).
- The harness draws the crash point `BeforeSwapBack`; it is red on the code
  before the fix ("the outside edit ... is not in the store") and green after.
- The trace replay maps `tmpPresent` from the real temp file, so a port that
  removes it early fails the replay.
