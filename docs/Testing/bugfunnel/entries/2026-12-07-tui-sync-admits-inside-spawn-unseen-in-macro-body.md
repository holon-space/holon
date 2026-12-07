---
id: 2026-12-07-tui-sync-admits-inside-spawn-unseen-in-macro-body
date: 2026-12-07
gap: ORACLE
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  The TUI's Ctrl+R sync admitted its operation inside a spawned task, so it took
  its place in the write order when the task ran, and the admission-site check
  did not report it because the handler body sits inside a macro.
---

## Bug
Found by code audit: the blit shell had the same Ctrl+R defect and was fixed;
the TUI's copy of the handler was not, and `scripts/check-admission-sites.sh`
was green over it.

## Root cause
`frontends/tui/src/app_main.rs` (`app_handle_input_event`) called
`operation_engine.execute_operation(…, "sync", …)` inside `tokio::spawn(async
move { … })`. The whole handler body is the argument of `throws_with_return!`,
so tree-sitter parses it as an unparsed token tree: neither the spawn nor the
admitting call is a `call_expression`. The check's spawn scan matched only
`call_expression` nodes; its inventory scan already counted the token-sequence
form `<entry> ( … )`, so the site was counted as an entry site but never
followed into its spawn.

Litmus answers: ORACLE — the check reads the file and the site is in its
inventory, but no rule flags an admitting call inside a spawn when both are
tokens of a macro body. COVERAGE does not apply: a static scan draws no input;
every production file is in its scope.

## Missing piece
A token-tree arm in the check's admit-inside-spawn rule: an admitting name
followed by its argument token tree, inside a macro body, inside a spawn or
defer call (parsed or as tokens).

## Remedy
- The check matches both forms and runs a planted control on every run:
  `scripts/admission-sites-fixtures/admit_in_spawn.rs` holds each form; the
  check fails unless it reports exactly the lines marked `// REPORTED`.
- The TUI handler admits before the spawn and spawns the returned future, as
  the blit shell does.
- Model: no spec anchors the frontends' gesture handlers. A spec does not pay
  off: the rule is syntactic (admit, then spawn), and the static check covers
  every production site.
- Keystone: the TUI's input handler does not run in the keystone's wiring; the
  write-order rule's oracle is the static check.
