---
id: 2026-12-23-advice-rule-edit-loses-later-lesson-edits
date: 2026-12-23
gap: COVERAGE
secondary: ENVIRONMENT
model: UNMODELLED
status: FIXED
summary: >-
  After an edit of the active advice rule under the same name, later edits of a
  lesson do not reach the shown advice.
---

## Bug
- Found by a verifier with its own test on the real engine (holon-work #1186)
- The user changes the active rule, for example its anchor tag, and then the text of a lesson. The old text stays on the screen until the next change of a rule or the next start
- It does not occur after each rule edit: it depends on the order of two tasks

## Root cause
- An edit of the rule drops the view of the rule and builds it again (`reconcile_named_view`, `crates/holon-turso/src/matview_manager.rs`)
- The weaver opened its watch as soon as the rule block changed, so it could open it on the old view. The drop then took the view away under the watch
- Such a watch stays open and gives nothing: no batch, no end, no log line

## Missing piece
- Can the keystone reach the state? No: it mints one advice rule for a run and never edits it
- Would an invariant go red? Not behind the settle of the keystone, which computes the advice again after each step
- Model: no spec named the reconciler or the weaver

## Remedy
- The reconciler gives one value for the active rule. `Building` stands before the first drop, `Ready` after the build, and the weaver opens a watch only for `Ready`
- The DDL lock is held from the list of the dependent views to the build, so no watch comes between them
- `the_running_weaver_follows_edits_of_the_rule_and_of_its_lessons` (`crates/holon-integration-tests/tests/advice_live_mcp_gate.rs`) edits the rule and the lessons on the real engine. Red without the repair, green with it
- `advice_reconciler::tests::drawn` draws the histories of the rules, and fixed cases with a hold force each order
- `AdviceRuleWatch.tla` models the hand-over: `AdviceFollows` is violated in `AdviceRuleWatch_no_dependents.cfg` and `AdviceRuleWatch_no_mutex.cfg`, and holds in `AdviceRuleWatch_holds.cfg`
