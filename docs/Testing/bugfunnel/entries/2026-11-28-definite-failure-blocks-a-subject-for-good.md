---
id: 2026-11-28-definite-failure-blocks-a-subject-for-good
date: 2026-11-28
gap: ORACLE
secondary: null
status: FIXED
summary: >-
  After a definite StartJob failure in the work-runtime net, the subject never
  ran again: Continue and Handoff added waiting tokens that the failure mark
  kept refusing.
---
## Bug

Found by model checking, not by a test: the TLA+ spec generated from
`crates/holon-net/nets/work-runtime.yaml` showed that once a subject is
blocked it stays blocked in every behaviour of the one-subject full world
(docs/Testing/ModelChecking/WorkRuntimeSpike.md, section Findings). A replay
on the executor agreed: after the failure, three `Continue` firings, a Budget
write and a 3 h tick started no run.

## Root cause

A definite failure returns the input and sets a failure mark keyed by what
the run read (`crates/petri-workflow/src/exec.rs`, `fail` and `set_mark`).
Every waiting token has the same content, so the returned token at the head
of the fifo row and every new one have the failed run's key, and `decide`
refuses StartJob with `FailedOnThisInput`. Nothing but a done record or a due
retry removed a mark, and a net has no arc that reaches it.

## Missing piece

Litmus answers:
- Coverage: the executor PBTs can draw a definite failure followed by a
  manual firing on the same subject (the differential driver fires manual
  transitions after effect results).
- Oracle: no property said what a manual firing does to a mark, so a case in
  that state passed; the rule itself did not exist.

## Remedy

Ruled: a manual firing on a subject clears that subject's failure marks,
except the mark of a parked attempt and except on an ask's answer
(docs/Architecture/NetFileFormat.md, Transitions). The executor and the
reference model implement it; `crates/holon-net/tests/exec_manual_clear.rs`
is the property test, red on the old executor. The work-runtime spec carries
the clear in its manual actions, and `BlockedResumes` in
docs/Testing/ModelChecking/WorkRuntime.tla checks that a blocked subject
resumes once a person continues it. The keystone PBT does not drive the
work-runtime net, so it cannot reproduce this.
