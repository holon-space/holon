---
id: 2026-12-25-one-all-day-series-with-an-end-date-stops-the-whole-calendar
date: 2026-12-25
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  A calendar by URL that holds one all-day series with an end date shows no
  entry at all.
---

## Bug
Found by reading the code, not by a person. Card: #2280.

An all-day series ends with a date (`UNTIL=20261205`), as the standard demands.
One such series stopped the read of the whole calendar, also when the series
ended years ago. A series that ends before its start did the same. An all-day
series that ends with `T235959Z` was read, but showed one day too many in a
calendar zone east of UTC.

## Root cause
`expand` in `crates/holon-mcp-client/src/ics.rs` gave the text of the rule to
the `rrule` crate unchanged. The crate reads an `UNTIL` without `Z` in the zone
of the machine, and then refuses each end that is not in UTC when the start has
a named zone. It also refuses an end before the start. `decode` ends at the
first error.

## Missing piece
- Litmus COVERAGE: no test of `ics.rs` had an `UNTIL`. The recurrence tests used
  `COUNT` or no end.
- Model: none. The decoder is a function of one text; no order of events and no
  hand-over is involved.

## Remedy
FIXED. Holon takes `UNTIL` out of the rule and works out the last moment itself:
the end of the written date for an all-day series, else the written moment in
the zone of the series. An end before the start gives no entry and no error.

Tests: `ics_series` in `crates/holon-mcp-client/tests/` draws calendars and
compares the rows with an oracle that counts day by day, also in six zones of
the machine.

## Known limits
- Another entry that the decoder does not understand still stops the whole
  calendar.
- An all-day series that has a written end date and goes over a clock change
  still gets a wrong end date on that day.
