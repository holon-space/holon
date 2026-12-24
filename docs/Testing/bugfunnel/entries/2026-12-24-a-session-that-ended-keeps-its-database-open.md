---
id: 2026-12-24-a-session-that-ended-keeps-its-database-open
date: 2026-12-24
gap: ENVIRONMENT
secondary: ORACLE
model: none
status: FIXED
summary: >-
  After a session was shut down and dropped, its database stayed open in the
  process, so a restart in the same process got the old database object and did
  not read the file.
---

## Bug
Found by a probe of an agent in task #2161, not by a test: a row that another
process wrote between the stop and the next start was not seen, and a second
start over an emptied WAL panicked. Both test rigs restart in one process, so
their restart cases checked less than they said. The desktop programs start one
session per process. A mobile process can start again after a failed boot.
Task #2189.

## Root cause
Nine services kept a strong pointer to the container that caches them, in a
field or in a stored closure, for example `MoveGuard`
(`crates/holon-app/src/move_guard.rs`), `DispatchingTypedRowSink`
(`crates/holon/src/core/typed_row_sink.rs`) and `DevicePairing`
(`crates/holon-loro/src/device_pairing_op.rs`). The circle kept the container,
its `TursoBackend` and the database. The engine gives a second open of a path
the object that is still open.

## Missing piece
Litmus COVERAGE: the interaction, a stop and a start on the same files, is in
the keystone. Litmus ENVIRONMENT: a real restart is a new process that reads
the file, and the rigs gave the old object. Litmus ORACLE: no check looked at
the owners of the database after the end of a session.

`model: none`: the circle is there in every order of the events.

## Remedy
Each service takes the parts that it needs. A part that is built later is a
`LateRef` (`crates/holon/src/di/late_service.rs`), whose failed use is an error
that names the service.

`SessionDatabase` (`crates/holon/src/di/session_database.rs`) counts the owners
after the end. The rigs fail when one is left after 10 s, and the programs log
an error at the quit. A mobile boot refuses to start while a failed boot still
has the database open.

Tests: `restart_reads_file` in `crates/holon-integration-tests`, where another
process writes between the sessions of both rigs, after a stop and after a
crash; `session_close_frees_the_store` and `quit_saves_before_it_looks_for_owners`
in `crates/holon-app`; `running_session_slot_pbt` in `frontends/gpui`.
