---
id: 2026-12-23-the-database-shutdown-answers-before-the-file-is-closed
date: 2026-12-23
gap: ENVIRONMENT
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  `DbHandle::shutdown` answered while the actor still held its connections, so
  an open of the same file in the same process could get the database that was
  still open instead of the file.
---

## Bug
`a_database_with_a_view_this_binary_cannot_load_keeps_its_rows_and_drops_its_views`
was red in about 1 of 8 runs of the crate on Linux: after a shutdown, a change
of the file and a second open, all four views were still there. Task #2161.

## Root cause
The `Shutdown` arm of `TursoBackend::process_actor_command`
(`crates/holon-turso/src/turso.rs`) sent the answer, and only then did
`run_actor` end and drop its connections. The engine keeps a registry of open
databases by path and hands a second open the one that a connection still
holds. An actor that is held at its end shows it in each run: the second open
returns the same database object.

A close that panicked was a clean stop for the caller too, because the answer
was already out.

## Missing piece
Litmus COVERAGE: the interaction, a shutdown and then an open of the same file,
is in many tests. Litmus ENVIRONMENT: a thread switch between the answer and the
drop is rare on the Mac, and no test forced it.

## Remedy
`run_actor` drops both connections and then answers; a close that panics is an
error of `shutdown`. `crates/holon-turso/tests/actor_end.rs` holds the actor at
its end. The cases are in `matview_version_skew_boot.rs`, `actor_shutdown.rs`
and `crates/holon-app/tests/session_close_frees_the_store.rs`.

A spec does not pay off here: one sender and one receiver, and the forced case
draws the only order that matters.

Open: the container of a session that is shut down outlives the session and
holds the `TursoBackend`, so a second session in the same process can still get
the earlier database object. The desktop frontends boot one session per process.
