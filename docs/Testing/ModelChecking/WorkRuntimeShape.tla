---- MODULE WorkRuntimeShape ----
\* Generated from crates/holon-net/nets/work-runtime.yaml. Do not edit: regenerate.
\* The places a probe puts its facts into.
ProbePlaces == {"Agent", "Card", "Disk", "Host", "JobRecord", "Process"}
\* The places an arc consumes, reads or inhibits.
InputPlaces == {"Agent", "Budget", "Card", "Cpu", "Job", "Stalled", "Waiting"}
\* The effect each effectful transition runs.
EffectOf == [StartJob |-> "run_job", Handoff |-> "write_handoff"]
====
