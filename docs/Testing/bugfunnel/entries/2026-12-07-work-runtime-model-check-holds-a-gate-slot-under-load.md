---
id: 2026-12-07-work-runtime-model-check-holds-a-gate-slot-under-load
date: 2026-12-07
gap: FALSE-ALARM
secondary: ENVIRONMENT
model: none
status: FIXED
summary: >-
  The landing gate's model-checking step ran the full work-runtime models,
  whose TLC run time grows with the machine load, and held a build slot far
  beyond its time budget with no defect behind it.
---

## Bug
In gate1649 the `model_checking` step of `just cargo-free-checks` held a
build slot far beyond its time budget and blocked every job behind it. Every verdict was the expected one. Found by the landing gate, not by a
person; no product defect is behind it.

## Root cause
`run.py --if-touched` checked the full work-runtime models on the gate:
`WorkRuntime_l0` (476,528 distinct states), `WorkRuntime_l0live` and
`WorkRuntime_l0person` (445,538 each;
`docs/Testing/ModelChecking/evidence/work-runtime-spike/c1734.tlc.20261207T040337Z.log.zst`:5-7). TLC has no wait to fix; its run time is
CPU work, so it grows with the load. One 476,528-state run took 67.2 to
100.7 s at a 1-minute load of 14.57 to 17.76
(`docs/Testing/ModelChecking/evidence/work-runtime-spike/c1734.tlc.20261207T014329Z.log.zst`:5-7) and 2147.5 s under a fixed
load of 40 busy loops, at a 1-minute load of 238.79
(`docs/Testing/ModelChecking/evidence/work-runtime-spike/c1734.tlc.20261207T024414Z.log.zst`:5-6).

## Missing piece
- No product defect: the gate checked models larger than its time budget.
- Litmus ENVIRONMENT: the same check passes on a quiet machine and only the
  load makes it long.

## Remedy
Fixed: the gate checks smaller models (`WorkRuntime_l0`: 2 subjects, 2 slots,
21,496 states; `WorkRuntime_l0live`: world `pool`, 2 subjects, 1 slot, 11,793
states; `docs/Testing/ModelChecking/evidence/work-runtime-spike/c1734.tlc.20261207T040840Z.log.zst`:5-6) with every witness, known-defect, mutant and teeth row kept. The full
models (`WorkRuntime_l0sched`, `WorkRuntime_l0livesched`,
`WorkRuntime_l0person`) run only with `run.py --scheduled`, a flow job on the
steward's schedule
(docs/Testing/ModelChecking/WorkRuntimeSpike.md, "Gate and scheduled models").
