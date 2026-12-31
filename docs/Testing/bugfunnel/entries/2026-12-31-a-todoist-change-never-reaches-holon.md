---
id: 2026-12-31-a-todoist-change-never-reaches-holon
date: 2026-12-31
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  A task changed in the Todoist app never reached Holon: an MCP connection
  read a list again only when the list declared its own `sync.interval`.
---

## Bug

A change made in the Todoist app came into Holon only after a restart. The
shipped `todoist.yaml` reads its two lists with `list_tool` and declares no
`interval`.

## Root cause

- The MCP connect took only entities with an own `sync.interval` for its timers.
  The `rest` connect also took the default of 300 s. The two rules lived in two
  loops in `crates/holon-mcp-client/src/mcp_integration.rs`.
- A list tool gets no change notices, so nothing read the Todoist lists again.
  The warning about stale caches was given only for a connection with
  subscriptions, so it was silent here too.

## Missing piece

Would the keystone have made the case? No: it has no MCP connection that runs
on a clock. Would an invariant have gone red? No test drove a connection
through its timers; the mock tests call `sync_all` by hand.

## Remedy

- One function, `read_times`, gives the read time of each entity for both
  transports: its own interval, else none when the server sends it notices,
  else the default.
- `crates/holon-mcp-mock/tests/read_again.rs` drives the real connect against
  an in-process server on a paused clock, with drawn lists, drawn changes and
  the shipped `todoist.yaml`. On the old rule it is red on the Todoist case.
- Not covered: a server that says it can subscribe and sends no notice. An own
  `interval` in the file is the way out.
