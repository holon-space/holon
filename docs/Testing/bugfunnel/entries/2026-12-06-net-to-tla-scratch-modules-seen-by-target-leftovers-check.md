---
id: 2026-12-06-net-to-tla-scratch-modules-seen-by-target-leftovers-check
date: 2026-12-06
gap: ENVIRONMENT
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  The net_to_tla generator PBT wrote its SANY scratch modules under target/tmp,
  so the target-leftovers check of a parallel gate step saw them and the gate
  went red with exit 13.
---

## Bug
Gate gate1649, integrate round 4 (tip 1f4e316c), found by the landing gate
(card #1737). Step [19] extra-nextest ended at 18:29:02Z with exit 13 = target
leftovers only: `target/tmp/net_to_tla-29728-7/{DrawnEnv,DrawnNet,DrawnShape}.tla`.
Step [9] featuremap, which runs the generator PBT through
`docs/Testing/ModelChecking/run.py` `check_generator_pbt`, ran on the other
gate track until 19:37:02Z. The dir was gone a moment later. The same code is
on main.

## Root cause
The sany function in `crates/petri-workflow/tests/net_to_tla.rs` wrote each case into
`CARGO_TARGET_TMPDIR` (= `target/tmp`) and removed the dir only after java
returned. `scripts/check-target-leftovers.sh` lists every file under
`target/*/*` newer than its marker; `target/tmp` is not pruned. A check that
runs while a case is in flight sees the files. A panicking case also left its
dir, because the removal was a plain statement after java.

## Missing piece
Litmus (ENVIRONMENT): the failing path is the gate's step parallelism; a
single cargo run never puts the check beside the test. Litmus (COVERAGE): not
applicable, no product interaction. The rule "tests write scratch files to a
temp dir" was kept by timing, not by the writer.

## Remedy
The sany function writes to `std::env::temp_dir()/net_to_tla-<pid>-<n>` and a `Drop`
guard removes the dir on success and on panic. The java call sets
`java.io.tmpdir` to that dir: SANY extracts its standard modules (Naturals,
Sequences) to `java.io.tmpdir` and deletes them at exit, so with the shared
system temp dir a second SANY that runs in parallel failed with "source file
'Sequences.tla' has apparently been deleted". The leftovers check and the
gate scripts are unchanged. Every TLC start of `docs/Testing/ModelChecking/run.py` gets its
own `java.io.tmpdir` for the same reason (one helper builds the command). Proof: the race run of the test beside the check
in a loop, 5 of 5 green after the change; the base binary made the check fail.
Model: UNMODELLED. The order of step [9] and step [19] decides the bug, but a
spec does not pay off: the interleaving is the gate runner's step scheduling
over one shared directory, not a hand-over inside the product, and the fix
removes the shared directory instead of ordering the writers.
