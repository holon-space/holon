---- MODULE WorkRuntimeEnv ----
\* The outside world of the work-runtime net: what an effect may report, which
\* places the probes write, which manual transitions the user fires, which
\* timers run and how the user resolves a parked attempt. It extends
\* WorkRuntimeShape, the names generated from the net file, and WorkRuntimeNet,
\* the behaviour generated from it, extends this module.
\*
\* World "full": everything the executor allows. World "pool": a smaller world
\* in which three jobs share the pool within TLC's reach; the user never hands
\* off, a probe never retracts and a parked attempt is only dropped.
EXTENDS WorkRuntimeShape
CONSTANT World

\* What an effect may report: "ok" is Done, "failed" a definite and
\* "failed_retryable" a retryable failure, "unknown" an outcome the receiver
\* decides. An effect may also never report: no result action is fair, so a
\* behaviour without one is allowed.
EffectOutcomes ==
  [run_job       |-> {"ok", "failed", "failed_retryable", "unknown"},
   write_handoff |-> IF World = "full" THEN {"ok", "failed", "failed_retryable", "unknown"} ELSE {}]
Outcomes == [t \in DOMAIN EffectOf |-> EffectOutcomes[EffectOf[t]]]

\* The probe places a transition reads, and Budget, which no probe fills: a
\* caller writes it.
ProbedInputs == ProbePlaces \cap InputPlaces
Written == IF World = "full" THEN ProbedInputs \cup {"Budget"} ELSE (ProbedInputs \ {"Card"}) \cup {"Budget"}
Retracted == IF World = "full" THEN ProbedInputs \cup {"Budget"} ELSE {}

Manual == IF World = "full" THEN {"Continue", "Handoff"} ELSE {"Continue"}

\* A timer may expire at any time: "run", "abandon" and "retry".
Timers == IF World = "full" THEN {"run", "abandon", "retry"} ELSE {"run", "retry"}

Resolutions == IF World = "full" THEN {"verify", "retry", "drop"} ELSE {"drop"}
====
