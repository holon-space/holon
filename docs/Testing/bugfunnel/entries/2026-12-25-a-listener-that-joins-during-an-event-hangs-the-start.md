---
id: 2026-12-25-a-listener-that-joins-during-an-event-hangs-the-start
date: 2026-12-25
gap: COVERAGE
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  When a part of Holon starts to listen to a document while another part sends
  a change of it, the Loro library panics, the thread never ends, and a start
  of Holon can hang for ever.
---

## Bug
Seen twice by chance: a start test of Holon was red under load in two lanes
(#1257 and #2366). The log showed a panic in the library, `unwrap_left` on a
`Right`. Card: #2477.

## Root cause
In our copy of the library, at rev `d302b153`
(https://github.com/nightscape/loro/blob/d302b153/crates/loro-internal/src/utils/subscription.rs#L336):

- `retain` takes the listeners of a document out of the shared set while it
  calls them, and leaves only the id of its thread there.
- `insert` expected the listeners at that place and panicked. A listener that
  joins from another thread or from inside a callback finds the thread id.
- The panic then hangs its own thread: `insert` still holds the lock of the set,
  and the drop of the new subscription takes the same lock. The
  thread never ends, so nobody who waits for it hears of the panic.
- A second way to the same end: a listener that panics leaves the thread id in
  the set. The next event of another thread then waits for ever.

## Missing piece
- Litmus COVERAGE: no test let a listener join while an event was being sent.
  The start tests of Holon reach this order only by chance, under load. The
  library's loom tests joined their listeners before the threads started.
- Model UNMODELLED: the fault is the order of two threads, but no `Models:` line
  names the library's set of listeners. `ShareBootWriteback.tla` has the start
  with its rehydration, but no step in which a part starts to listen.
- No spec candidate: the whole hand-over is one lock and one map inside the
  library. Loom runs the real code through the orders of two threads there, so a
  spec would repeat it on a copy of the code.

## Remedy
FIXED in the library at rev `606fd068`; Holon's two workspaces pin it.

- While an event is sent, the set has a place for listeners that join. `insert`
  puts the new listener there and returns at once. It hears each later event.
- A guard puts the listeners back also when one of them panics.

Tests:

- Library, drawn:
  https://github.com/nightscape/loro/blob/606fd068/crates/loro-internal/tests/listener_during_event.rs.
  Threads commit, join and drop, also from inside a callback. Each listener must hear exactly the events from
  its join to its drop.
- Library, loom: `subscribing_while_an_event_is_sent`.
- Holon: `a_listener_that_joins_during_an_event_hears_each_later_write_once` in
  `holon-loro`. It forces the one order that failed, and is red with the old
  library.

## Known limits
- A worker that panics during the start for another reason can still leave a
  start that never gets ready. This needs a change in more than one place and
  is a card of its own.
