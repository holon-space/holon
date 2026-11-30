---- MODULE WorkRuntime ----
\* Properties of the work-runtime net (crates/holon-net/nets/work-runtime.yaml).
\* The behaviour is WorkRuntimeNet, generated from the net file; the outside
\* world is WorkRuntimeEnv. Each property has a witness that TLC must find
\* violated, so that the property is not true of an unreachable state.
EXTENDS WorkRuntimeNet, TLC

\* The most parked attempts per (transition, subject).
CONSTANT MaxParked

Perms == Permutations(Subj)

\* Model bound, not semantics: a fifo row holds at most 2 tokens and at most
\* MaxParked attempts of each transition per subject are parked.
Bound == \A s \in Subj : Waiting[s] <= 2 /\ Len(StartJob_parked[s]) <= MaxParked /\ Len(Handoff_parked[s]) <= MaxParked

\* Quiescent without the CASE dispatch of Enabled, which every outside action
\* evaluates per subject; the cfgs put it in place of Quiescent.
ASSUME AutoTransitions = {"StartJob", "JobEnded", "AgentTurnEnded", "Stalled"}
QuiescentFlat ==
  \A s \in Subj :
    ~Enabled_JobEnded(s) /\ ~Enabled_AgentTurnEnded(s) /\ ~Enabled_StartJob(s) /\ ~Enabled_Stalled(s)

JobsInFlight == Count(StartJob_running) + TotalParked(StartJob_parked)

\* At most `pool` jobs run at once.
AtMostPoolJobs == JobsInFlight <= Pool_Cpu
\* Witness: every slot busy.
NotAllSlotsBusy == JobsInFlight < Pool_Cpu

\* A subject never gets a Job while a StartJob run for it is in flight.
NoJobWhileStarting == \A s \in Subj : ~(Job[s] /\ StartJob_running[s])
\* Witness: a subject holds a Job and another waiting token, which only the
\* inhibitor arc keeps from starting.
NeverJobAndWaiting == \A s \in Subj : ~(Job[s] /\ Waiting[s] > 0)

FailedStart(s) == \E r \in BOOLEAN : Failed_StartJob(s, r)

\* A failed run returns its input to the place it came from, and while the
\* run is open and no retry waits, the failure port gets a token. An
\* occurrence that saw an unknown outcome parks instead.
FailureReturnsInput ==
  [][\A s \in Subj :
       (FailedStart(s) /\ ~StartJob_unk[s])
         => /\ Waiting'[s] = Waiting[s] + 1
            /\ Cpu' = Cpu + 1
            /\ (StartJob_attempts[s] > 0 /\ ~StartJob_retry'[s]) => Stalled'[s]]_vars
\* Witness: a run fails.
NoStartFails == [][\A s \in Subj : ~FailedStart(s)]_vars

\* Every Cpu token is free, held by an attempt, or held by a Job.
SlotsConserved == Cpu + Lent_Cpu + Count(Job) = Pool_Cpu

\* A Job ends by returning its slot.
JobEndReturnsSlot == [][\A s \in Subj : (Job[s] /\ ~Job'[s]) => Cpu' = Cpu + 1]_vars
\* Witness: a Job ends.
NoJobEnds == [][\A s \in Subj : ~(Job[s] /\ ~Job'[s])]_vars

\* Liveness: a waiting job with its budget, a free slot and no Job, which no
\* parked attempt, failure mark or pending retry holds, starts or stops being
\* ready. Only a StartJob firing or an unfair outside action makes it unready.
\* Fairness assumption: weak fairness of every auto firing (the executor fires
\* every enabled auto pair before a call returns) and of every timer (the clock
\* advances). No effect result, probe or user action is fair.
Ready(s) ==
  /\ Waiting[s] > 0 /\ Cpu > 0 /\ Budget[s] /\ ~Job[s]
  /\ StartJob_parked[s] = <<>> /\ ~StartJob_mark[s] /\ ~StartJob_retry[s]
WaitingStarts == \A s \in Subj : Ready(s) ~> (StartJob_running[s] \/ ~Ready(s))
\* Witness: a subject is ready.
NeverReady == \A s \in Subj : ~Ready(s)

\* A definite failure with no retry left holds back a waiting token: the
\* failure mark is set and no attempt runs, waits for a retry or is parked.
Blocked(s) ==
  /\ StartJob_mark[s] /\ ~StartJob_retry[s] /\ StartJob_parked[s] = <<>> /\ ~StartJob_running[s]
  /\ Waiting[s] > 0
\* Liveness: a blocked subject whose stall token a person acts on starts its
\* job or stops being ready. A manual firing clears the subject's failure marks.
\* Or it reaches the bound: at Waiting = 2, Bound stops the manual firing.
BlockedResumes ==
  \A s \in Subj :
    (Blocked(s) /\ Stalled[s]) ~> (StartJob_running[s] \/ ~(Budget[s] /\ Cpu > 0 /\ ~Job[s]) \/ Waiting[s] = 2)
\* Known false: the same at the bound, where Bound stops the manual firing.
BlockedResumesAtBound ==
  \A s \in Subj : (Blocked(s) /\ Stalled[s]) ~> (StartJob_running[s] \/ ~(Budget[s] /\ Cpu > 0 /\ ~Job[s]))
\* Witness: a subject gets blocked with its stall token.
NeverBlocked == \A s \in Subj : ~(Blocked(s) /\ Stalled[s])
\* Witness: a blocked subject does not stay blocked.
StaysBlocked == [][\A s \in Subj : Blocked(s) => Blocked(s)']_vars

\* Liveness runs only steps inside Bound. Fairness is over A /\ Bound': over A
\* alone, an A that Bound cuts stays enabled, and every behaviour that waits at
\* the bound is unfair, so liveness would hold there vacuously.
BoundedNext == Next /\ Bound'
BoundedAutoFairness ==
  \A s \in Subj :
    /\ WF_vars(Start_StartJob(s) /\ Bound') /\ WF_vars(Fire_JobEnded(s) /\ Bound')
    /\ WF_vars(Fire_AgentTurnEnded(s) /\ Bound') /\ WF_vars(Fire_Stalled(s) /\ Bound')
TimerFairness ==
  \A s \in Subj :
    /\ WF_vars(RunTimeout_StartJob(s) /\ Bound') /\ WF_vars(RetryDue_StartJob(s) /\ Bound')
    /\ WF_vars(Abandon_StartJob(s) /\ Bound')
    /\ WF_vars(RunTimeout_Handoff(s) /\ Bound') /\ WF_vars(RetryDue_Handoff(s) /\ Bound')
LiveSpec == Init /\ [][BoundedNext]_vars /\ BoundedAutoFairness /\ TimerFairness
\* A person eventually continues a stalled subject.
PersonSpec == LiveSpec /\ \A s \in Subj : WF_vars(Fire_Continue(s) /\ Bound')

\* Known false: no probe is fair, so a waiting token whose budget is retracted
\* waits forever. Red shows the liveness check is not vacuous.
WaitingRuns == \A s \in Subj : Waiting[s] > 0 ~> StartJob_running[s]
====
