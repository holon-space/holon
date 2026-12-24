---
id: 2026-12-24-a-read-is-counted-in-the-window-in-which-its-span-ends
date: 2026-12-24
gap: FALSE-ALARM
secondary: null
model: none
status: FIXED
summary: >-
  The test counter put a SQL statement into the window in which its span ended,
  not into the window that issued it. A read from before the window was counted
  in it, and a read of the window could be missing, so tests of the read count
  went red by chance.
---

## Bug
`clock_ticks_inside_a_window_are_not_counted_as_its_reads` was red in 861 of
1,500 runs on main when it ran alone on a machine with a load of about 77:
`left: 2, right: 1`. Found by an agent that repeated the test for another lane.
Card: #2241.

`a_harness_poll_is_not_charged_to_the_window_while_a_production_repeat_is` was
red under load in the other direction: 0 reads instead of 1, and 74 instead of 75.

No product defect: the product issues the reads that it should.

## Root cause
The SQL actor keeps a handle on the span of its caller with each command
(`ActorSender::envelope`, `crates/holon-turso/src/actor_watch.rs`) and drops it
after it answered. The span ends when its last handle drops, so it can end after
the caller went on. `SpanCollector`
(`crates/holon-integration-tests/src/test_tracing.rs`) filed each span at its
end:

- The read that the clock scheduler makes at its start, before the window, ended
  inside the window and was counted there. It is no tick, so it has no
  `periodic_task` mark.
- The window's own last read ended after the count and was not counted.

## Missing piece
No test held a span open over the edge of a window. The tests of the counter
relied on the actor to drop its handle first.

## Remedy
The counter files a SQL statement, and the harness probe above it, in the window
that issued it, when its span starts. One that is still open counts too. No wait
and no higher limit.
`crates/holon-integration-tests/tests/span_capture_suite/statement_window_membership.rs`
forces both orders with a held span and draws statements of each kind and cause,
before and inside the window, each held for a drawn number of steps.
