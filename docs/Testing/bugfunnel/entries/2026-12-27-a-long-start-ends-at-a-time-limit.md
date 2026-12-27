---
id: 2026-12-27-a-long-start-ends-at-a-time-limit
date: 2026-12-27
gap: ENVIRONMENT
secondary: COVERAGE
model: none
status: FIXED
summary: >-
  When a new version builds the views of a big database again, the desktop app
  ended itself after 180 seconds, and the next start began that view again.
---

## Bug

The desktop app gave its whole boot 180 seconds. A new version that changes the
text of a big view builds that view again at the first start. On a big database
this takes longer than the limit, so the app ended with "Bootstrap timed out".
The view under way was lost, so the next start had the same work and ended the
same way. Found by measurement with made databases, not by a user.

## Root cause

`main` in `frontends/gpui/src/main.rs` put the boot into `tokio::time::timeout`.
One statement can run for minutes without a sign of progress, so a limit cannot
tell work from standstill. The other frontends wait for their boot without a
limit.

Three more limits in the start had the same fault:

- `DbHandle::execute_ddl_with_deps`, `acquire_view_lease` and
  `ensure_pinned_view` gave a statement 120 seconds from the moment it was sent.
  The queue in front of it and its own build counted as a missing table.
- `handle_ddl` in the database actor gave each schema statement 30 seconds.
- `LateRef::get` in `crates/holon/src/di/late_service.rs` gave the build of a
  service 120 seconds. The build of the engine makes every view.

## Missing piece

- "Is there a transition sequence that reaches this state?" No. The limit stood
  in the `main` of one program, and the tests boot small databases.
- "If a case had hit this state, would an invariant have gone red?" Yes, the
  start failed with an error.
- One wait against one clock is no hand-over, so `model: none`.

## Remedy

`finish_boot` in `crates/holon-app/src/boot_wait.rs` waits for the boot without
a limit. A thread of its own says in the log every 30 seconds that the start
still runs and which database command runs since when. The test
`a_start_ends_with_its_boot_and_the_log_says_that_it_runs` holds a boot in three
ways (a wait, a blocked thread, a busy database) longer than its short interval.

The limits below the frontend follow the same rule:

- The wait for a missing table (`Timings::ddl_dependency_wait`) counts only the
  time in which the database actor had no command. Its error names the tables
  that are missing. The test is `crates/holon-turso/tests/ddl_dependency_wait.rs`.
- A schema statement has no limit. The watch over the actor reports it by name
  and age while it runs. The test is
  `a_view_build_past_the_bound_is_disclosed_and_named_with_its_age`.
- The wait for a late service has no limit. The log says every 30 seconds which
  operation waits for which service, and the end of the container ends the wait.
