---
id: 2026-12-07-target-gc-replay-adds-a-second-message-format
date: 2026-12-07
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  The target GC replay appended `--message-format=json` to a recorded call
  that already held one; cargo exited 101 and the step printed
  `TARGET-GC NOT RUN` after gate1669.
---

## Bug
Gate gate1669 (log `.claude/worktrees/_sw_integ/target/jobs/gate1669.test.20261207T033917Z.log`, lines 2855-2858):
the replay held `--message-format=json --message-format=json`, cargo
refused with "cannot specify two kinds of `message-format` arguments", and
the target GC step did not run. Found in a gate log, outside a test; card #1742.

## Root cause
`replay_argv` in scripts/target-gc.py appended `--message-format=json` to the
recorded args without dropping a recorded one. A recorded call with its own
message format, either `--message-format=X` or `--message-format X`, doubled it.

## Missing piece
`scripts/test-target-gc.py` replayed only recorded calls without a message
format, so no case reached the doubled flag.

## Remedy
`replay_argv` drops every recorded `--message-format` in both forms before it
adds one `--message-format=json`. `check_replay_has_one_message_format` draws
recorded calls with zero to two message formats in both forms and keeps the
gate1669 call and a two-arg call as static examples. A replay failure still
prints `TARGET-GC NOT RUN` and its cause.
