---- MODULE WorkRuntimeNet ----
\* Generated from crates/holon-net/nets/work-runtime.yaml. Do not edit: regenerate.
EXTENDS Naturals, FiniteSets, Sequences, WorkRuntimeEnv
CONSTANTS Subj, FiringRule, Pool_Cpu
\* The file declares pool Cpu with 4 tokens.
VARIABLES Agent, Budget, Card, Cpu, Disk, Host, Job, JobRecord, Process, Stalled, Waiting, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded
vars == <<Agent, Budget, Card, Cpu, Disk, Host, Job, JobRecord, Process, Stalled, Waiting, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

RECURSIVE SumOver(_, _)
SumOver(f, S) == IF S = {} THEN 0 ELSE LET x == CHOOSE y \in S : TRUE IN f[x] + SumOver(f, S \ {x})
Count(b) == Cardinality({x \in Subj : b[x]})
Total(n) == SumOver(n, Subj)
\* <T>_parked[s] holds one record per parked attempt: the rows that moved since its read, and the consumed rows a newer token superseded.
TotalParked(p) == SumOver([x \in Subj |-> Len(p[x])], Subj)
MovedAll(q, rows) == [k \in DOMAIN q |-> [q[k] EXCEPT !.moved = q[k].moved \cup rows]]
SupersededAll(q, rows) == [k \in DOMAIN q |-> [q[k] EXCEPT !.superseded = q[k].superseded \cup rows]]
RemoveAt(q, i) == [k \in 1..(Len(q) - 1) |-> IF k < i THEN q[k] ELSE q[k + 1]]
\* <T>_cur[s] stamps T's current input for s, <T>_key[s] the running attempt's read, a parked record's key its read and <T>_markkey[s] the read of the failure mark; equal stamps are equal read keys.
Rank(v, U) == Cardinality({u \in U : u < v})
Keys(q) == {q[k].key : k \in DOMAIN q}
RekeyAll(q, U) == [k \in DOMAIN q |-> [q[k] EXCEPT !.key = Rank(@, U)]]
\* Tokens of Cpu that running or parked attempts hold.
Lent_Cpu == Count(StartJob_running) + TotalParked(StartJob_parked)

Init ==
  /\ Agent = [x \in Subj |-> FALSE]
  /\ Budget = [x \in Subj |-> FALSE]
  /\ Card = [x \in Subj |-> FALSE]
  /\ Cpu = Pool_Cpu
  /\ Disk = [x \in Subj |-> FALSE]
  /\ Host = [x \in Subj |-> FALSE]
  /\ Job = [x \in Subj |-> FALSE]
  /\ JobRecord = [x \in Subj |-> FALSE]
  /\ Process = [x \in Subj |-> FALSE]
  /\ Stalled = [x \in Subj |-> FALSE]
  /\ Waiting = [x \in Subj |-> 0]
  /\ StartJob_running = [x \in Subj |-> FALSE]
  /\ StartJob_parked = [x \in Subj |-> <<>>]
  /\ StartJob_attempts = [x \in Subj |-> 0]
  /\ StartJob_moved = [x \in Subj |-> {}]
  /\ StartJob_mark = [x \in Subj |-> FALSE]
  /\ StartJob_retry = [x \in Subj |-> FALSE]
  /\ StartJob_unk = [x \in Subj |-> FALSE]
  /\ StartJob_key = [x \in Subj |-> 0]
  /\ StartJob_markkey = [x \in Subj |-> 0]
  /\ StartJob_cur = [x \in Subj |-> 0]
  /\ Handoff_running = [x \in Subj |-> FALSE]
  /\ Handoff_parked = [x \in Subj |-> <<>>]
  /\ Handoff_attempts = [x \in Subj |-> 0]
  /\ Handoff_moved = [x \in Subj |-> {}]
  /\ Handoff_mark = [x \in Subj |-> FALSE]
  /\ Handoff_retry = [x \in Subj |-> FALSE]
  /\ Handoff_unk = [x \in Subj |-> FALSE]
  /\ Handoff_key = [x \in Subj |-> 0]
  /\ Handoff_markkey = [x \in Subj |-> 0]
  /\ Handoff_cur = [x \in Subj |-> 0]
  /\ Handoff_superseded = [x \in Subj |-> {}]

\* Enabled_T(s): the arcs, the open takes that hold a reader, and the executor's own refusals (in flight, retry pending, failed on this input).
Enabled_StartJob(s) == Waiting[s] > 0 /\ Cpu > 0 /\ Budget[s] /\ ~(Job[s]) /\ ~StartJob_running[s] /\ ~StartJob_retry[s] /\ ~StartJob_mark[s]
Enabled_JobEnded(s) == Job[s] /\ Agent[s]
Enabled_AgentTurnEnded(s) == Job[s] /\ Agent[s]
Enabled_Stalled(s) == Agent[s] /\ ~(Stalled[s]) /\ ~(Job[s]) /\ ~(Handoff_running[s] /\ "Stalled" \notin Handoff_superseded[s]) /\ (\A k \in DOMAIN Handoff_parked[s] : "Stalled" \in Handoff_parked[s][k].superseded)
Enabled_Continue(s) == Stalled[s]
Enabled_Handoff(s) == Stalled[s] /\ Card[s] /\ ~Handoff_running[s] /\ ~Handoff_retry[s]
Enabled(t, s) ==
  CASE t = "StartJob" -> Enabled_StartJob(s)
    [] t = "JobEnded" -> Enabled_JobEnded(s)
    [] t = "AgentTurnEnded" -> Enabled_AgentTurnEnded(s)
    [] t = "Stalled" -> Enabled_Stalled(s)
    [] t = "Continue" -> Enabled_Continue(s)
    [] t = "Handoff" -> Enabled_Handoff(s)
AutoTransitions == {"StartJob", "JobEnded", "AgentTurnEnded", "Stalled"}

\* The firing rule. "executor": among the enabled auto producers of one place for one
\* subject only the first in (priority, declaration) order fires. "L0": an auto pair fires
\* only when no auto pair before it in that order is enabled, for any subject.
Preferred(t) ==
  CASE t = "StartJob" -> {}
    [] t = "JobEnded" -> {}
    [] t = "AgentTurnEnded" -> {}
    [] t = "Stalled" -> {}
Earlier(t) ==
  CASE t = "StartJob" -> {}
    [] t = "JobEnded" -> {"StartJob"}
    [] t = "AgentTurnEnded" -> {"StartJob", "JobEnded"}
    [] t = "Stalled" -> {"StartJob", "JobEnded", "AgentTurnEnded"}
MayFire(t, s) ==
  IF FiringRule = "executor"
  THEN \A u \in Preferred(t) : ~Enabled(u, s)
  ELSE \A u \in Earlier(t) : \A k \in Subj : ~Enabled(u, k)
\* Every call into the executor ends quiescent: no auto pair is enabled.
Quiescent == \A t \in AutoTransitions : \A s \in Subj : ~Enabled(t, s)


\* Firings of the net.
Start_StartJob(s) ==
  /\ Enabled_StartJob(s)
  /\ MayFire("StartJob", s)
  /\ Cpu' = (Cpu - 1)
  /\ StartJob_attempts' = [StartJob_attempts EXCEPT ![s] = @ + 1]
  /\ StartJob_cur' = [StartJob_cur EXCEPT ![s] = LET U == ({StartJob_cur[s]} \cup ((IF StartJob_running[s] THEN {StartJob_key[s]} ELSE {}) \cup (IF StartJob_mark[s] THEN {StartJob_markkey[s]} ELSE {}) \cup Keys(StartJob_parked[s]))) IN Rank(StartJob_cur[s], U)]
  /\ StartJob_key' = [StartJob_key EXCEPT ![s] = LET U == ({StartJob_cur[s]} \cup ((IF StartJob_running[s] THEN {StartJob_key[s]} ELSE {}) \cup (IF StartJob_mark[s] THEN {StartJob_markkey[s]} ELSE {}) \cup Keys(StartJob_parked[s]))) IN Rank(StartJob_cur[s], U)]
  /\ StartJob_markkey' = [StartJob_markkey EXCEPT ![s] = LET U == ({StartJob_cur[s]} \cup ((IF StartJob_running[s] THEN {StartJob_key[s]} ELSE {}) \cup (IF StartJob_mark[s] THEN {StartJob_markkey[s]} ELSE {}) \cup Keys(StartJob_parked[s]))) IN IF StartJob_mark[s] THEN Rank(StartJob_markkey[s], U) ELSE 0]
  /\ StartJob_moved' = [StartJob_moved EXCEPT ![s] = {}]
  /\ StartJob_parked' = [(StartJob_parked) EXCEPT ![s] = RekeyAll(@, ({StartJob_cur[s]} \cup ((IF StartJob_running[s] THEN {StartJob_key[s]} ELSE {}) \cup (IF StartJob_mark[s] THEN {StartJob_markkey[s]} ELSE {}) \cup Keys(StartJob_parked[s]))))]
  /\ StartJob_running' = [StartJob_running EXCEPT ![s] = TRUE]
  /\ StartJob_unk' = [StartJob_unk EXCEPT ![s] = FALSE]
  /\ Waiting' = [Waiting EXCEPT ![s] = @ - 1]
  /\ UNCHANGED <<Agent, Budget, Card, Disk, Host, Job, JobRecord, Process, Stalled, StartJob_mark, StartJob_retry, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

Fire_JobEnded(s) ==
  /\ Enabled_JobEnded(s)
  /\ MayFire("JobEnded", s)
  /\ Card' = [Card EXCEPT ![s] = TRUE]
  /\ Cpu' = (IF Cpu + Lent_Cpu - 0 < Pool_Cpu THEN Cpu + 1 ELSE Cpu)
  /\ Handoff_cur' = [Handoff_cur EXCEPT ![s] = IF @ \in ((IF Handoff_running[s] THEN {Handoff_key[s]} ELSE {}) \cup (IF Handoff_mark[s] THEN {Handoff_markkey[s]} ELSE {}) \cup Keys(Handoff_parked[s])) THEN @ + 1 ELSE @]
  /\ Handoff_moved' = [Handoff_moved EXCEPT ![s] = IF Handoff_running[s] THEN @ \cup {"Card"} ELSE @]
  /\ Handoff_parked' = [Handoff_parked EXCEPT ![s] = MovedAll(Handoff_parked[s], {"Card"})]
  /\ Job' = [Job EXCEPT ![s] = FALSE]
  /\ StartJob_cur' = [StartJob_cur EXCEPT ![s] = IF @ \in ((IF StartJob_running[s] THEN {StartJob_key[s]} ELSE {}) \cup (IF StartJob_mark[s] THEN {StartJob_markkey[s]} ELSE {}) \cup Keys(StartJob_parked[s])) THEN @ + 1 ELSE @]
  /\ StartJob_moved' = [StartJob_moved EXCEPT ![s] = IF StartJob_running[s] THEN @ \cup {"Job"} ELSE @]
  /\ StartJob_parked' = [StartJob_parked EXCEPT ![s] = MovedAll(StartJob_parked[s], {"Job"})]
  /\ UNCHANGED <<Agent, Budget, Disk, Host, JobRecord, Process, Stalled, Waiting, StartJob_running, StartJob_attempts, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, Handoff_running, Handoff_attempts, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_superseded>>

Fire_AgentTurnEnded(s) ==
  /\ Enabled_AgentTurnEnded(s)
  /\ MayFire("AgentTurnEnded", s)
  /\ Job' = [Job EXCEPT ![s] = FALSE]
  /\ StartJob_cur' = [StartJob_cur EXCEPT ![s] = IF @ \in ((IF StartJob_running[s] THEN {StartJob_key[s]} ELSE {}) \cup (IF StartJob_mark[s] THEN {StartJob_markkey[s]} ELSE {}) \cup Keys(StartJob_parked[s])) THEN @ + 1 ELSE @]
  /\ StartJob_moved' = [StartJob_moved EXCEPT ![s] = IF StartJob_running[s] THEN @ \cup {"Job"} ELSE @]
  /\ StartJob_parked' = [StartJob_parked EXCEPT ![s] = MovedAll(StartJob_parked[s], {"Job"})]
  /\ Waiting' = [Waiting EXCEPT ![s] = @ + 1]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, JobRecord, Process, Stalled, StartJob_running, StartJob_attempts, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

Fire_Stalled(s) ==
  /\ Enabled_Stalled(s)
  /\ MayFire("Stalled", s)
  /\ Handoff_cur' = [Handoff_cur EXCEPT ![s] = IF @ \in ((IF Handoff_running[s] THEN {Handoff_key[s]} ELSE {}) \cup (IF Handoff_mark[s] THEN {Handoff_markkey[s]} ELSE {}) \cup Keys(Handoff_parked[s])) THEN @ + 1 ELSE @]
  /\ Handoff_parked' = [Handoff_parked EXCEPT ![s] = SupersededAll(Handoff_parked[s], {"Stalled"})]
  /\ Handoff_superseded' = [Handoff_superseded EXCEPT ![s] = IF Handoff_running[s] THEN @ \cup {"Stalled"} ELSE @]
  /\ Stalled' = [Stalled EXCEPT ![s] = TRUE]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, Job, JobRecord, Process, Waiting, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey>>

Fire_Continue(s) ==
  /\ Enabled_Continue(s)
  /\ Quiescent
  /\ "Continue" \in Manual
  /\ Handoff_cur' = [Handoff_cur EXCEPT ![s] = IF @ \in ((IF Handoff_running[s] THEN {Handoff_key[s]} ELSE {}) \cup (IF Handoff_mark[s] THEN {Handoff_markkey[s]} ELSE {}) \cup Keys(Handoff_parked[s])) THEN @ + 1 ELSE @]
  /\ Handoff_mark' = [Handoff_mark EXCEPT ![s] = IF Handoff_parked[s] # <<>> THEN @ ELSE FALSE]
  /\ Handoff_parked' = [Handoff_parked EXCEPT ![s] = SupersededAll(Handoff_parked[s], {"Stalled"})]
  /\ Handoff_superseded' = [Handoff_superseded EXCEPT ![s] = IF Handoff_running[s] THEN @ \cup {"Stalled"} ELSE @]
  /\ Stalled' = [Stalled EXCEPT ![s] = FALSE]
  /\ StartJob_mark' = [StartJob_mark EXCEPT ![s] = IF StartJob_parked[s] # <<>> THEN @ ELSE FALSE]
  /\ Waiting' = [Waiting EXCEPT ![s] = @ + 1]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, Job, JobRecord, Process, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_attempts, Handoff_moved, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey>>

Start_Handoff(s) ==
  /\ Enabled_Handoff(s)
  /\ Quiescent
  /\ "Handoff" \in Manual
  /\ Handoff_attempts' = [Handoff_attempts EXCEPT ![s] = @ + 1]
  /\ Handoff_cur' = [Handoff_cur EXCEPT ![s] = LET U == ({Handoff_cur[s]} \cup ((IF Handoff_running[s] THEN {Handoff_key[s]} ELSE {}) \cup (IF Handoff_mark[s] THEN {Handoff_markkey[s]} ELSE {}) \cup Keys(Handoff_parked[s]))) IN Rank(Handoff_cur[s], U)]
  /\ Handoff_key' = [Handoff_key EXCEPT ![s] = LET U == ({Handoff_cur[s]} \cup ((IF Handoff_running[s] THEN {Handoff_key[s]} ELSE {}) \cup (IF Handoff_mark[s] THEN {Handoff_markkey[s]} ELSE {}) \cup Keys(Handoff_parked[s]))) IN Rank(Handoff_cur[s], U)]
  /\ Handoff_mark' = [Handoff_mark EXCEPT ![s] = IF Handoff_parked[s] # <<>> THEN @ ELSE FALSE]
  /\ Handoff_markkey' = [Handoff_markkey EXCEPT ![s] = LET U == ({Handoff_cur[s]} \cup ((IF Handoff_running[s] THEN {Handoff_key[s]} ELSE {}) \cup (IF Handoff_mark[s] THEN {Handoff_markkey[s]} ELSE {}) \cup Keys(Handoff_parked[s]))) IN IF Handoff_mark[s] THEN Rank(Handoff_markkey[s], U) ELSE 0]
  /\ Handoff_moved' = [Handoff_moved EXCEPT ![s] = {}]
  /\ Handoff_parked' = [(Handoff_parked) EXCEPT ![s] = RekeyAll(@, ({Handoff_cur[s]} \cup ((IF Handoff_running[s] THEN {Handoff_key[s]} ELSE {}) \cup (IF Handoff_mark[s] THEN {Handoff_markkey[s]} ELSE {}) \cup Keys(Handoff_parked[s]))))]
  /\ Handoff_running' = [Handoff_running EXCEPT ![s] = TRUE]
  /\ Handoff_superseded' = [Handoff_superseded EXCEPT ![s] = {}]
  /\ Handoff_unk' = [Handoff_unk EXCEPT ![s] = FALSE]
  /\ Stalled' = [Stalled EXCEPT ![s] = FALSE]
  /\ StartJob_mark' = [StartJob_mark EXCEPT ![s] = IF StartJob_parked[s] # <<>> THEN @ ELSE FALSE]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, Job, JobRecord, Process, Waiting, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_retry>>

\* What the outside world does; WorkRuntimeEnv says which of it may happen.
Done_StartJob(s) ==
  /\ StartJob_running[s]
  /\ Quiescent
  /\ "ok" \in Outcomes["StartJob"]
  /\ Job' = IF StartJob_moved[s] = {} THEN [Job EXCEPT ![s] = TRUE] ELSE Job
  /\ StartJob_attempts' = [StartJob_attempts EXCEPT ![s] = 0]
  /\ StartJob_cur' = IF StartJob_moved[s] = {} THEN [StartJob_cur EXCEPT ![s] = IF @ \in ((IF StartJob_running[s] THEN {StartJob_key[s]} ELSE {}) \cup (IF StartJob_mark[s] THEN {StartJob_markkey[s]} ELSE {}) \cup Keys(StartJob_parked[s])) THEN @ + 1 ELSE @] ELSE StartJob_cur
  /\ StartJob_mark' \in {[StartJob_mark EXCEPT ![s] = b] : b \in IF StartJob_moved[s] = {} THEN {FALSE} ELSE IF StartJob_markkey[s] = StartJob_key[s] THEN {StartJob_mark[s]} ELSE {FALSE, StartJob_mark[s]}}
  /\ StartJob_moved' = [StartJob_moved EXCEPT ![s] = {}]
  /\ StartJob_parked' = IF StartJob_moved[s] = {} THEN [StartJob_parked EXCEPT ![s] = MovedAll(StartJob_parked[s], {"Job"})] ELSE StartJob_parked
  /\ StartJob_retry' = [StartJob_retry EXCEPT ![s] = FALSE]
  /\ StartJob_running' = [StartJob_running EXCEPT ![s] = FALSE]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, JobRecord, Process, Stalled, Waiting, StartJob_unk, StartJob_key, StartJob_markkey, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

Failed_StartJob(s, retryable) ==
  /\ StartJob_running[s]
  /\ Quiescent
  /\ retryable \in (IF "failed" \in Outcomes["StartJob"] THEN {FALSE} ELSE {}) \cup (IF "failed_retryable" \in Outcomes["StartJob"] THEN {TRUE} ELSE {})
  /\ Cpu' = IF StartJob_unk[s] THEN Cpu ELSE IF StartJob_attempts[s] > 0 /\ ~(retryable /\ StartJob_attempts[s] < 2) THEN (Cpu + 1) ELSE (Cpu + 1)
  /\ Handoff_cur' = IF StartJob_unk[s] THEN Handoff_cur ELSE IF StartJob_attempts[s] > 0 /\ ~(retryable /\ StartJob_attempts[s] < 2) THEN [Handoff_cur EXCEPT ![s] = IF @ \in ((IF Handoff_running[s] THEN {Handoff_key[s]} ELSE {}) \cup (IF Handoff_mark[s] THEN {Handoff_markkey[s]} ELSE {}) \cup Keys(Handoff_parked[s])) THEN @ + 1 ELSE @] ELSE Handoff_cur
  /\ Handoff_parked' = IF StartJob_unk[s] THEN Handoff_parked ELSE IF StartJob_attempts[s] > 0 /\ ~(retryable /\ StartJob_attempts[s] < 2) THEN [Handoff_parked EXCEPT ![s] = SupersededAll(Handoff_parked[s], {"Stalled"})] ELSE Handoff_parked
  /\ Handoff_superseded' = IF StartJob_unk[s] THEN Handoff_superseded ELSE IF StartJob_attempts[s] > 0 /\ ~(retryable /\ StartJob_attempts[s] < 2) THEN [Handoff_superseded EXCEPT ![s] = IF Handoff_running[s] THEN @ \cup {"Stalled"} ELSE @] ELSE Handoff_superseded
  /\ Stalled' = IF StartJob_unk[s] THEN Stalled ELSE IF StartJob_attempts[s] > 0 /\ ~(retryable /\ StartJob_attempts[s] < 2) THEN [Stalled EXCEPT ![s] = TRUE] ELSE Stalled
  /\ StartJob_attempts' = IF StartJob_unk[s] THEN StartJob_attempts ELSE [StartJob_attempts EXCEPT ![s] = IF StartJob_attempts[s] > 0 /\ (retryable /\ StartJob_attempts[s] < 2) THEN @ ELSE 0]
  /\ StartJob_mark' = IF StartJob_unk[s] THEN [StartJob_mark EXCEPT ![s] = TRUE] ELSE [StartJob_mark EXCEPT ![s] = TRUE]
  /\ StartJob_markkey' = IF StartJob_unk[s] THEN [StartJob_markkey EXCEPT ![s] = StartJob_key[s]] ELSE [StartJob_markkey EXCEPT ![s] = StartJob_key[s]]
  /\ StartJob_moved' = IF StartJob_unk[s] THEN [StartJob_moved EXCEPT ![s] = {}] ELSE [StartJob_moved EXCEPT ![s] = {}]
  /\ StartJob_parked' = IF StartJob_unk[s] THEN [StartJob_parked EXCEPT ![s] = Append(@, [moved |-> StartJob_moved[s], key |-> StartJob_key[s]])] ELSE StartJob_parked
  /\ StartJob_retry' = IF StartJob_unk[s] THEN StartJob_retry ELSE [StartJob_retry EXCEPT ![s] = StartJob_attempts[s] > 0 /\ (retryable /\ StartJob_attempts[s] < 2)]
  /\ StartJob_running' = IF StartJob_unk[s] THEN [StartJob_running EXCEPT ![s] = FALSE] ELSE [StartJob_running EXCEPT ![s] = FALSE]
  /\ Waiting' = IF StartJob_unk[s] THEN Waiting ELSE IF StartJob_attempts[s] > 0 /\ ~(retryable /\ StartJob_attempts[s] < 2) THEN [Waiting EXCEPT ![s] = @ + 1] ELSE [Waiting EXCEPT ![s] = @ + 1]
  /\ UNCHANGED <<Agent, Budget, Card, Disk, Host, Job, JobRecord, Process, StartJob_unk, StartJob_key, StartJob_cur, Handoff_running, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey>>

Unknown_StartJob(s) ==
  /\ StartJob_running[s]
  /\ Quiescent
  /\ "unknown" \in Outcomes["StartJob"]
  /\ StartJob_mark' = [StartJob_mark EXCEPT ![s] = IF FALSE THEN @ ELSE TRUE]
  /\ StartJob_markkey' = [StartJob_markkey EXCEPT ![s] = IF FALSE THEN @ ELSE StartJob_key[s]]
  /\ StartJob_moved' = [StartJob_moved EXCEPT ![s] = IF FALSE THEN @ ELSE {}]
  /\ StartJob_parked' = [StartJob_parked EXCEPT ![s] = IF FALSE THEN @ ELSE Append(@, [moved |-> StartJob_moved[s], key |-> StartJob_key[s]])]
  /\ StartJob_running' = [StartJob_running EXCEPT ![s] = FALSE]
  /\ StartJob_unk' = [StartJob_unk EXCEPT ![s] = TRUE]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, Job, JobRecord, Process, Stalled, Waiting, StartJob_attempts, StartJob_retry, StartJob_key, StartJob_cur, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

Abandon_StartJob(s) ==
  /\ StartJob_running[s]
  /\ "abandon" \in Timers
  /\ StartJob_attempts[s] = 0
  /\ StartJob_mark' = [StartJob_mark EXCEPT ![s] = IF FALSE THEN @ ELSE TRUE]
  /\ StartJob_markkey' = [StartJob_markkey EXCEPT ![s] = IF FALSE THEN @ ELSE StartJob_key[s]]
  /\ StartJob_moved' = [StartJob_moved EXCEPT ![s] = IF FALSE THEN @ ELSE {}]
  /\ StartJob_parked' = [StartJob_parked EXCEPT ![s] = IF FALSE THEN @ ELSE Append(@, [moved |-> StartJob_moved[s], key |-> StartJob_key[s]])]
  /\ StartJob_running' = [StartJob_running EXCEPT ![s] = FALSE]
  /\ StartJob_unk' = [StartJob_unk EXCEPT ![s] = TRUE]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, Job, JobRecord, Process, Stalled, Waiting, StartJob_attempts, StartJob_retry, StartJob_key, StartJob_cur, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

RunTimeout_StartJob(s) ==
  /\ StartJob_attempts[s] > 0
  /\ "run" \in Timers
  /\ Handoff_cur' = [Handoff_cur EXCEPT ![s] = IF @ \in ((IF Handoff_running[s] THEN {Handoff_key[s]} ELSE {}) \cup (IF Handoff_mark[s] THEN {Handoff_markkey[s]} ELSE {}) \cup Keys(Handoff_parked[s])) THEN @ + 1 ELSE @]
  /\ Handoff_parked' = [Handoff_parked EXCEPT ![s] = SupersededAll(Handoff_parked[s], {"Stalled"})]
  /\ Handoff_superseded' = [Handoff_superseded EXCEPT ![s] = IF Handoff_running[s] THEN @ \cup {"Stalled"} ELSE @]
  /\ Stalled' = [Stalled EXCEPT ![s] = TRUE]
  /\ StartJob_attempts' = [StartJob_attempts EXCEPT ![s] = 0]
  /\ StartJob_retry' = [StartJob_retry EXCEPT ![s] = FALSE]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, Job, JobRecord, Process, Waiting, StartJob_running, StartJob_parked, StartJob_moved, StartJob_mark, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey>>

RetryDue_StartJob(s) ==
  /\ StartJob_retry[s]
  /\ "retry" \in Timers
  /\ StartJob_mark' = [StartJob_mark EXCEPT ![s] = FALSE]
  /\ StartJob_retry' = [StartJob_retry EXCEPT ![s] = FALSE]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, Job, JobRecord, Process, Stalled, Waiting, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

ResolveRetry_StartJob(s, k) ==
  /\ ~StartJob_running[s]
  /\ Quiescent
  /\ "retry" \in Resolutions
  /\ StartJob_key' = [StartJob_key EXCEPT ![s] = StartJob_parked[s][k].key]
  /\ StartJob_moved' = [StartJob_moved EXCEPT ![s] = StartJob_parked[s][k].moved]
  /\ StartJob_parked' = [(StartJob_parked) EXCEPT ![s] = RemoveAt(@, k)]
  /\ StartJob_running' = [StartJob_running EXCEPT ![s] = TRUE]
  /\ StartJob_unk' = [StartJob_unk EXCEPT ![s] = TRUE]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, Job, JobRecord, Process, Stalled, Waiting, StartJob_attempts, StartJob_mark, StartJob_retry, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

ResolveVerify_StartJob(s, k) ==
  /\ Quiescent
  /\ "verify" \in Resolutions
  /\ Job' = IF StartJob_parked[s][k].moved = {} THEN [Job EXCEPT ![s] = TRUE] ELSE Job
  /\ StartJob_attempts' = [StartJob_attempts EXCEPT ![s] = 0]
  /\ StartJob_cur' = IF StartJob_parked[s][k].moved = {} THEN [StartJob_cur EXCEPT ![s] = IF @ \in ((IF StartJob_running[s] THEN {StartJob_key[s]} ELSE {}) \cup (IF StartJob_mark[s] THEN {StartJob_markkey[s]} ELSE {}) \cup Keys(StartJob_parked[s])) THEN @ + 1 ELSE @] ELSE StartJob_cur
  /\ StartJob_mark' \in {[StartJob_mark EXCEPT ![s] = b] : b \in IF StartJob_parked[s][k].moved = {} THEN {FALSE} ELSE IF StartJob_markkey[s] = StartJob_parked[s][k].key THEN {StartJob_mark[s]} ELSE {FALSE, StartJob_mark[s]}}
  /\ StartJob_moved' = IF StartJob_running[s] THEN IF StartJob_parked[s][k].moved = {} THEN [StartJob_moved EXCEPT ![s] = IF StartJob_running[s] THEN @ \cup {"Job"} ELSE @] ELSE StartJob_moved ELSE [StartJob_moved EXCEPT ![s] = {}]
  /\ StartJob_parked' = [(IF StartJob_parked[s][k].moved = {} THEN [StartJob_parked EXCEPT ![s] = MovedAll(StartJob_parked[s], {"Job"})] ELSE StartJob_parked) EXCEPT ![s] = RemoveAt(@, k)]
  /\ StartJob_retry' = [StartJob_retry EXCEPT ![s] = FALSE]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, JobRecord, Process, Stalled, Waiting, StartJob_running, StartJob_unk, StartJob_key, StartJob_markkey, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

ResolveDrop_StartJob(s, k) ==
  /\ Quiescent
  /\ "drop" \in Resolutions
  /\ Handoff_cur' = [Handoff_cur EXCEPT ![s] = IF @ \in ((IF Handoff_running[s] THEN {Handoff_key[s]} ELSE {}) \cup (IF Handoff_mark[s] THEN {Handoff_markkey[s]} ELSE {}) \cup Keys(Handoff_parked[s])) /\ ((IF StartJob_attempts[s] > 0 THEN {"Stalled"} ELSE {})) # {} THEN @ + 1 ELSE @]
  /\ Handoff_parked' = [Handoff_parked EXCEPT ![s] = SupersededAll(Handoff_parked[s], (IF StartJob_attempts[s] > 0 THEN {"Stalled"} ELSE {}))]
  /\ Handoff_superseded' = [Handoff_superseded EXCEPT ![s] = IF Handoff_running[s] THEN @ \cup (IF StartJob_attempts[s] > 0 THEN {"Stalled"} ELSE {}) ELSE @]
  /\ Stalled' = IF StartJob_attempts[s] > 0 THEN [Stalled EXCEPT ![s] = TRUE] ELSE Stalled
  /\ StartJob_attempts' = [StartJob_attempts EXCEPT ![s] = 0]
  /\ StartJob_parked' = [(StartJob_parked) EXCEPT ![s] = RemoveAt(@, k)]
  /\ StartJob_retry' = [StartJob_retry EXCEPT ![s] = FALSE]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, Job, JobRecord, Process, Waiting, StartJob_running, StartJob_moved, StartJob_mark, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey>>

Done_Handoff(s) ==
  /\ Handoff_running[s]
  /\ Quiescent
  /\ "ok" \in Outcomes["Handoff"]
  /\ Handoff_attempts' = [Handoff_attempts EXCEPT ![s] = 0]
  /\ Handoff_cur' = IF Handoff_moved[s] = {} THEN [Handoff_cur EXCEPT ![s] = IF @ \in ((IF Handoff_running[s] THEN {Handoff_key[s]} ELSE {}) \cup (IF Handoff_mark[s] THEN {Handoff_markkey[s]} ELSE {}) \cup Keys(Handoff_parked[s])) THEN @ + 1 ELSE @] ELSE [Handoff_cur EXCEPT ![s] = IF @ \in ((IF Handoff_running[s] THEN {Handoff_key[s]} ELSE {}) \cup (IF Handoff_mark[s] THEN {Handoff_markkey[s]} ELSE {}) \cup Keys(Handoff_parked[s])) THEN @ + 1 ELSE @]
  /\ Handoff_mark' \in {[Handoff_mark EXCEPT ![s] = b] : b \in IF Handoff_moved[s] = {} THEN {FALSE} ELSE IF Handoff_markkey[s] = Handoff_key[s] THEN {Handoff_mark[s]} ELSE {FALSE, Handoff_mark[s]}}
  /\ Handoff_moved' = [Handoff_moved EXCEPT ![s] = {}]
  /\ Handoff_parked' = IF Handoff_moved[s] = {} THEN [Handoff_parked EXCEPT ![s] = SupersededAll(Handoff_parked[s], {"Stalled"})] ELSE [Handoff_parked EXCEPT ![s] = SupersededAll(Handoff_parked[s], {"Stalled"})]
  /\ Handoff_retry' = [Handoff_retry EXCEPT ![s] = FALSE]
  /\ Handoff_running' = [Handoff_running EXCEPT ![s] = FALSE]
  /\ Handoff_superseded' = [Handoff_superseded EXCEPT ![s] = {}]
  /\ Waiting' = IF Handoff_moved[s] = {} THEN [Waiting EXCEPT ![s] = @ + 1] ELSE Waiting
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, Job, JobRecord, Process, Stalled, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_unk, Handoff_key, Handoff_markkey>>

Failed_Handoff(s, retryable) ==
  /\ Handoff_running[s]
  /\ Quiescent
  /\ retryable \in (IF "failed" \in Outcomes["Handoff"] THEN {FALSE} ELSE {}) \cup (IF "failed_retryable" \in Outcomes["Handoff"] THEN {TRUE} ELSE {})
  /\ Handoff_attempts' = IF Handoff_unk[s] THEN Handoff_attempts ELSE [Handoff_attempts EXCEPT ![s] = IF Handoff_attempts[s] > 0 /\ (retryable /\ Handoff_attempts[s] < 3) THEN @ ELSE 0]
  /\ Handoff_mark' = IF Handoff_unk[s] THEN [Handoff_mark EXCEPT ![s] = TRUE] ELSE [Handoff_mark EXCEPT ![s] = TRUE]
  /\ Handoff_markkey' = IF Handoff_unk[s] THEN [Handoff_markkey EXCEPT ![s] = Handoff_key[s]] ELSE [Handoff_markkey EXCEPT ![s] = Handoff_key[s]]
  /\ Handoff_moved' = IF Handoff_unk[s] THEN [Handoff_moved EXCEPT ![s] = {}] ELSE [Handoff_moved EXCEPT ![s] = {}]
  /\ Handoff_parked' = IF Handoff_unk[s] THEN [Handoff_parked EXCEPT ![s] = Append(@, [moved |-> Handoff_moved[s], superseded |-> Handoff_superseded[s], key |-> Handoff_key[s]])] ELSE Handoff_parked
  /\ Handoff_retry' = IF Handoff_unk[s] THEN Handoff_retry ELSE [Handoff_retry EXCEPT ![s] = Handoff_attempts[s] > 0 /\ (retryable /\ Handoff_attempts[s] < 3)]
  /\ Handoff_running' = IF Handoff_unk[s] THEN [Handoff_running EXCEPT ![s] = FALSE] ELSE [Handoff_running EXCEPT ![s] = FALSE]
  /\ Handoff_superseded' = IF Handoff_unk[s] THEN [Handoff_superseded EXCEPT ![s] = {}] ELSE [Handoff_superseded EXCEPT ![s] = {}]
  /\ Stalled' = IF Handoff_unk[s] THEN Stalled ELSE IF Handoff_attempts[s] > 0 /\ ~(retryable /\ Handoff_attempts[s] < 3) THEN IF "Stalled" \in Handoff_superseded[s] THEN Stalled ELSE [Stalled EXCEPT ![s] = TRUE] ELSE IF "Stalled" \in Handoff_superseded[s] THEN Stalled ELSE [Stalled EXCEPT ![s] = TRUE]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, Job, JobRecord, Process, Waiting, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_unk, Handoff_key, Handoff_cur>>

Unknown_Handoff(s) ==
  /\ Handoff_running[s]
  /\ Quiescent
  /\ "unknown" \in Outcomes["Handoff"]
  /\ Handoff_attempts' = [Handoff_attempts EXCEPT ![s] = IF (Handoff_attempts[s] > 0 /\ Handoff_attempts[s] < 3) THEN @ + 1 ELSE @]
  /\ Handoff_mark' = [Handoff_mark EXCEPT ![s] = IF (Handoff_attempts[s] > 0 /\ Handoff_attempts[s] < 3) THEN @ ELSE TRUE]
  /\ Handoff_markkey' = [Handoff_markkey EXCEPT ![s] = IF (Handoff_attempts[s] > 0 /\ Handoff_attempts[s] < 3) THEN @ ELSE Handoff_key[s]]
  /\ Handoff_moved' = [Handoff_moved EXCEPT ![s] = IF (Handoff_attempts[s] > 0 /\ Handoff_attempts[s] < 3) THEN @ ELSE {}]
  /\ Handoff_parked' = [Handoff_parked EXCEPT ![s] = IF (Handoff_attempts[s] > 0 /\ Handoff_attempts[s] < 3) THEN @ ELSE Append(@, [moved |-> Handoff_moved[s], superseded |-> Handoff_superseded[s], key |-> Handoff_key[s]])]
  /\ Handoff_running' = [Handoff_running EXCEPT ![s] = (Handoff_attempts[s] > 0 /\ Handoff_attempts[s] < 3)]
  /\ Handoff_superseded' = [Handoff_superseded EXCEPT ![s] = IF (Handoff_attempts[s] > 0 /\ Handoff_attempts[s] < 3) THEN @ ELSE {}]
  /\ Handoff_unk' = [Handoff_unk EXCEPT ![s] = TRUE]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, Job, JobRecord, Process, Stalled, Waiting, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_retry, Handoff_key, Handoff_cur>>

RunTimeout_Handoff(s) ==
  /\ Handoff_attempts[s] > 0
  /\ "run" \in Timers
  /\ Handoff_attempts' = [Handoff_attempts EXCEPT ![s] = 0]
  /\ Handoff_retry' = [Handoff_retry EXCEPT ![s] = FALSE]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, Job, JobRecord, Process, Stalled, Waiting, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_parked, Handoff_moved, Handoff_mark, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

RetryDue_Handoff(s) ==
  /\ Handoff_retry[s]
  /\ "retry" \in Timers
  /\ Handoff_mark' = [Handoff_mark EXCEPT ![s] = FALSE]
  /\ Handoff_retry' = [Handoff_retry EXCEPT ![s] = FALSE]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, Job, JobRecord, Process, Stalled, Waiting, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

ResolveRetry_Handoff(s, k) ==
  /\ ~Handoff_running[s]
  /\ Quiescent
  /\ "retry" \in Resolutions
  /\ Handoff_key' = [Handoff_key EXCEPT ![s] = Handoff_parked[s][k].key]
  /\ Handoff_moved' = [Handoff_moved EXCEPT ![s] = Handoff_parked[s][k].moved]
  /\ Handoff_parked' = [(Handoff_parked) EXCEPT ![s] = RemoveAt(@, k)]
  /\ Handoff_running' = [Handoff_running EXCEPT ![s] = TRUE]
  /\ Handoff_superseded' = [Handoff_superseded EXCEPT ![s] = Handoff_parked[s][k].superseded]
  /\ Handoff_unk' = [Handoff_unk EXCEPT ![s] = TRUE]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, Job, JobRecord, Process, Stalled, Waiting, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_attempts, Handoff_mark, Handoff_retry, Handoff_markkey, Handoff_cur>>

ResolveVerify_Handoff(s, k) ==
  /\ Quiescent
  /\ "verify" \in Resolutions
  /\ Handoff_attempts' = [Handoff_attempts EXCEPT ![s] = 0]
  /\ Handoff_cur' = IF Handoff_parked[s][k].moved = {} THEN [Handoff_cur EXCEPT ![s] = IF @ \in ((IF Handoff_running[s] THEN {Handoff_key[s]} ELSE {}) \cup (IF Handoff_mark[s] THEN {Handoff_markkey[s]} ELSE {}) \cup Keys(Handoff_parked[s])) THEN @ + 1 ELSE @] ELSE [Handoff_cur EXCEPT ![s] = IF @ \in ((IF Handoff_running[s] THEN {Handoff_key[s]} ELSE {}) \cup (IF Handoff_mark[s] THEN {Handoff_markkey[s]} ELSE {}) \cup Keys(Handoff_parked[s])) THEN @ + 1 ELSE @]
  /\ Handoff_mark' \in {[Handoff_mark EXCEPT ![s] = b] : b \in IF Handoff_parked[s][k].moved = {} THEN {FALSE} ELSE IF Handoff_markkey[s] = Handoff_parked[s][k].key THEN {Handoff_mark[s]} ELSE {FALSE, Handoff_mark[s]}}
  /\ Handoff_moved' = IF Handoff_running[s] THEN Handoff_moved ELSE [Handoff_moved EXCEPT ![s] = {}]
  /\ Handoff_parked' = [(IF Handoff_parked[s][k].moved = {} THEN [Handoff_parked EXCEPT ![s] = SupersededAll(Handoff_parked[s], {"Stalled"})] ELSE [Handoff_parked EXCEPT ![s] = SupersededAll(Handoff_parked[s], {"Stalled"})]) EXCEPT ![s] = RemoveAt(@, k)]
  /\ Handoff_retry' = [Handoff_retry EXCEPT ![s] = FALSE]
  /\ Handoff_superseded' = IF Handoff_running[s] THEN IF Handoff_parked[s][k].moved = {} THEN [Handoff_superseded EXCEPT ![s] = IF Handoff_running[s] THEN @ \cup {"Stalled"} ELSE @] ELSE [Handoff_superseded EXCEPT ![s] = IF Handoff_running[s] THEN @ \cup {"Stalled"} ELSE @] ELSE [Handoff_superseded EXCEPT ![s] = {}]
  /\ Waiting' = IF Handoff_parked[s][k].moved = {} THEN [Waiting EXCEPT ![s] = @ + 1] ELSE Waiting
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, Job, JobRecord, Process, Stalled, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_unk, Handoff_key, Handoff_markkey>>

ResolveDrop_Handoff(s, k) ==
  /\ Quiescent
  /\ "drop" \in Resolutions
  /\ Handoff_attempts' = [Handoff_attempts EXCEPT ![s] = 0]
  /\ Handoff_cur' = [Handoff_cur EXCEPT ![s] = IF @ \in ((IF Handoff_running[s] THEN {Handoff_key[s]} ELSE {}) \cup (IF Handoff_mark[s] THEN {Handoff_markkey[s]} ELSE {}) \cup Keys(Handoff_parked[s])) THEN @ + 1 ELSE @]
  /\ Handoff_parked' = [([Handoff_parked EXCEPT ![s] = SupersededAll(Handoff_parked[s], {"Stalled"})]) EXCEPT ![s] = RemoveAt(@, k)]
  /\ Handoff_retry' = [Handoff_retry EXCEPT ![s] = FALSE]
  /\ Handoff_superseded' = [Handoff_superseded EXCEPT ![s] = IF Handoff_running[s] THEN @ \cup {"Stalled"} ELSE @]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, Job, JobRecord, Process, Stalled, Waiting, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_moved, Handoff_mark, Handoff_unk, Handoff_key, Handoff_markkey>>

Write_Agent(s) ==
  /\ Quiescent
  /\ "Agent" \in Written
  /\ Agent' = [Agent EXCEPT ![s] = TRUE]
  /\ UNCHANGED <<Budget, Card, Cpu, Disk, Host, Job, JobRecord, Process, Stalled, Waiting, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

Retract_Agent(s) ==
  /\ Quiescent
  /\ "Agent" \in Retracted
  /\ Agent[s]
  /\ Agent' = [Agent EXCEPT ![s] = FALSE]
  /\ UNCHANGED <<Budget, Card, Cpu, Disk, Host, Job, JobRecord, Process, Stalled, Waiting, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

Write_Budget(s) ==
  /\ Quiescent
  /\ "Budget" \in Written
  /\ Budget' = [Budget EXCEPT ![s] = TRUE]
  /\ StartJob_cur' = [StartJob_cur EXCEPT ![s] = IF @ \in ((IF StartJob_running[s] THEN {StartJob_key[s]} ELSE {}) \cup (IF StartJob_mark[s] THEN {StartJob_markkey[s]} ELSE {}) \cup Keys(StartJob_parked[s])) THEN @ + 1 ELSE @]
  /\ StartJob_moved' = [StartJob_moved EXCEPT ![s] = IF StartJob_running[s] THEN @ \cup {"Budget"} ELSE @]
  /\ StartJob_parked' = [StartJob_parked EXCEPT ![s] = MovedAll(StartJob_parked[s], {"Budget"})]
  /\ UNCHANGED <<Agent, Card, Cpu, Disk, Host, Job, JobRecord, Process, Stalled, Waiting, StartJob_running, StartJob_attempts, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

Retract_Budget(s) ==
  /\ Quiescent
  /\ "Budget" \in Retracted
  /\ Budget[s]
  /\ Budget' = [Budget EXCEPT ![s] = FALSE]
  /\ StartJob_cur' = [StartJob_cur EXCEPT ![s] = IF @ \in ((IF StartJob_running[s] THEN {StartJob_key[s]} ELSE {}) \cup (IF StartJob_mark[s] THEN {StartJob_markkey[s]} ELSE {}) \cup Keys(StartJob_parked[s])) THEN @ + 1 ELSE @]
  /\ StartJob_moved' = [StartJob_moved EXCEPT ![s] = IF StartJob_running[s] THEN @ \cup {"Budget"} ELSE @]
  /\ StartJob_parked' = [StartJob_parked EXCEPT ![s] = MovedAll(StartJob_parked[s], {"Budget"})]
  /\ UNCHANGED <<Agent, Card, Cpu, Disk, Host, Job, JobRecord, Process, Stalled, Waiting, StartJob_running, StartJob_attempts, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

Write_Card(s) ==
  /\ Quiescent
  /\ "Card" \in Written
  /\ Card' = [Card EXCEPT ![s] = TRUE]
  /\ Handoff_cur' = [Handoff_cur EXCEPT ![s] = IF @ \in ((IF Handoff_running[s] THEN {Handoff_key[s]} ELSE {}) \cup (IF Handoff_mark[s] THEN {Handoff_markkey[s]} ELSE {}) \cup Keys(Handoff_parked[s])) THEN @ + 1 ELSE @]
  /\ Handoff_moved' = [Handoff_moved EXCEPT ![s] = IF Handoff_running[s] THEN @ \cup {"Card"} ELSE @]
  /\ Handoff_parked' = [Handoff_parked EXCEPT ![s] = MovedAll(Handoff_parked[s], {"Card"})]
  /\ UNCHANGED <<Agent, Budget, Cpu, Disk, Host, Job, JobRecord, Process, Stalled, Waiting, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_attempts, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_superseded>>

Retract_Card(s) ==
  /\ Quiescent
  /\ "Card" \in Retracted
  /\ Card[s]
  /\ Card' = [Card EXCEPT ![s] = FALSE]
  /\ Handoff_cur' = [Handoff_cur EXCEPT ![s] = IF @ \in ((IF Handoff_running[s] THEN {Handoff_key[s]} ELSE {}) \cup (IF Handoff_mark[s] THEN {Handoff_markkey[s]} ELSE {}) \cup Keys(Handoff_parked[s])) THEN @ + 1 ELSE @]
  /\ Handoff_moved' = [Handoff_moved EXCEPT ![s] = IF Handoff_running[s] THEN @ \cup {"Card"} ELSE @]
  /\ Handoff_parked' = [Handoff_parked EXCEPT ![s] = MovedAll(Handoff_parked[s], {"Card"})]
  /\ UNCHANGED <<Agent, Budget, Cpu, Disk, Host, Job, JobRecord, Process, Stalled, Waiting, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_attempts, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_superseded>>

Write_Disk(s) ==
  /\ Quiescent
  /\ "Disk" \in Written
  /\ Disk' = [Disk EXCEPT ![s] = TRUE]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Host, Job, JobRecord, Process, Stalled, Waiting, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

Retract_Disk(s) ==
  /\ Quiescent
  /\ "Disk" \in Retracted
  /\ Disk[s]
  /\ Disk' = [Disk EXCEPT ![s] = FALSE]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Host, Job, JobRecord, Process, Stalled, Waiting, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

Write_Host(s) ==
  /\ Quiescent
  /\ "Host" \in Written
  /\ Host' = [Host EXCEPT ![s] = TRUE]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Job, JobRecord, Process, Stalled, Waiting, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

Retract_Host(s) ==
  /\ Quiescent
  /\ "Host" \in Retracted
  /\ Host[s]
  /\ Host' = [Host EXCEPT ![s] = FALSE]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Job, JobRecord, Process, Stalled, Waiting, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

Write_Job(s) ==
  /\ Quiescent
  /\ "Job" \in Written
  /\ Job' = [Job EXCEPT ![s] = TRUE]
  /\ StartJob_cur' = [StartJob_cur EXCEPT ![s] = IF @ \in ((IF StartJob_running[s] THEN {StartJob_key[s]} ELSE {}) \cup (IF StartJob_mark[s] THEN {StartJob_markkey[s]} ELSE {}) \cup Keys(StartJob_parked[s])) THEN @ + 1 ELSE @]
  /\ StartJob_moved' = [StartJob_moved EXCEPT ![s] = IF StartJob_running[s] THEN @ \cup {"Job"} ELSE @]
  /\ StartJob_parked' = [StartJob_parked EXCEPT ![s] = MovedAll(StartJob_parked[s], {"Job"})]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, JobRecord, Process, Stalled, Waiting, StartJob_running, StartJob_attempts, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

Retract_Job(s) ==
  /\ Quiescent
  /\ "Job" \in Retracted
  /\ Job[s]
  /\ Job' = [Job EXCEPT ![s] = FALSE]
  /\ StartJob_cur' = [StartJob_cur EXCEPT ![s] = IF @ \in ((IF StartJob_running[s] THEN {StartJob_key[s]} ELSE {}) \cup (IF StartJob_mark[s] THEN {StartJob_markkey[s]} ELSE {}) \cup Keys(StartJob_parked[s])) THEN @ + 1 ELSE @]
  /\ StartJob_moved' = [StartJob_moved EXCEPT ![s] = IF StartJob_running[s] THEN @ \cup {"Job"} ELSE @]
  /\ StartJob_parked' = [StartJob_parked EXCEPT ![s] = MovedAll(StartJob_parked[s], {"Job"})]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, JobRecord, Process, Stalled, Waiting, StartJob_running, StartJob_attempts, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

Write_JobRecord(s) ==
  /\ Quiescent
  /\ "JobRecord" \in Written
  /\ JobRecord' = [JobRecord EXCEPT ![s] = TRUE]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, Job, Process, Stalled, Waiting, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

Retract_JobRecord(s) ==
  /\ Quiescent
  /\ "JobRecord" \in Retracted
  /\ JobRecord[s]
  /\ JobRecord' = [JobRecord EXCEPT ![s] = FALSE]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, Job, Process, Stalled, Waiting, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

Write_Process(s) ==
  /\ Quiescent
  /\ "Process" \in Written
  /\ Process' = [Process EXCEPT ![s] = TRUE]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, Job, JobRecord, Stalled, Waiting, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

Retract_Process(s) ==
  /\ Quiescent
  /\ "Process" \in Retracted
  /\ Process[s]
  /\ Process' = [Process EXCEPT ![s] = FALSE]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, Job, JobRecord, Stalled, Waiting, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

Write_Stalled(s) ==
  /\ Quiescent
  /\ "Stalled" \in Written
  /\ Handoff_cur' = [Handoff_cur EXCEPT ![s] = IF @ \in ((IF Handoff_running[s] THEN {Handoff_key[s]} ELSE {}) \cup (IF Handoff_mark[s] THEN {Handoff_markkey[s]} ELSE {}) \cup Keys(Handoff_parked[s])) THEN @ + 1 ELSE @]
  /\ Handoff_parked' = [Handoff_parked EXCEPT ![s] = SupersededAll(Handoff_parked[s], {"Stalled"})]
  /\ Handoff_superseded' = [Handoff_superseded EXCEPT ![s] = IF Handoff_running[s] THEN @ \cup {"Stalled"} ELSE @]
  /\ Stalled' = [Stalled EXCEPT ![s] = TRUE]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, Job, JobRecord, Process, Waiting, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey>>

Retract_Stalled(s) ==
  /\ Quiescent
  /\ "Stalled" \in Retracted
  /\ Stalled[s]
  /\ Handoff_cur' = [Handoff_cur EXCEPT ![s] = IF @ \in ((IF Handoff_running[s] THEN {Handoff_key[s]} ELSE {}) \cup (IF Handoff_mark[s] THEN {Handoff_markkey[s]} ELSE {}) \cup Keys(Handoff_parked[s])) THEN @ + 1 ELSE @]
  /\ Handoff_parked' = [Handoff_parked EXCEPT ![s] = SupersededAll(Handoff_parked[s], {"Stalled"})]
  /\ Handoff_superseded' = [Handoff_superseded EXCEPT ![s] = IF Handoff_running[s] THEN @ \cup {"Stalled"} ELSE @]
  /\ Stalled' = [Stalled EXCEPT ![s] = FALSE]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, Job, JobRecord, Process, Waiting, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey>>

Write_Waiting(s) ==
  /\ Quiescent
  /\ "Waiting" \in Written
  /\ Waiting' = [Waiting EXCEPT ![s] = @ + 1]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, Job, JobRecord, Process, Stalled, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

Retract_Waiting(s) ==
  /\ Quiescent
  /\ "Waiting" \in Retracted
  /\ Waiting[s] > 0
  /\ Waiting' = [Waiting EXCEPT ![s] = @ - 1]
  /\ UNCHANGED <<Agent, Budget, Card, Cpu, Disk, Host, Job, JobRecord, Process, Stalled, StartJob_running, StartJob_parked, StartJob_attempts, StartJob_moved, StartJob_mark, StartJob_retry, StartJob_unk, StartJob_key, StartJob_markkey, StartJob_cur, Handoff_running, Handoff_parked, Handoff_attempts, Handoff_moved, Handoff_mark, Handoff_retry, Handoff_unk, Handoff_key, Handoff_markkey, Handoff_cur, Handoff_superseded>>

AutoNext == \E s \in Subj :
  \/ Start_StartJob(s)
  \/ Fire_JobEnded(s)
  \/ Fire_AgentTurnEnded(s)
  \/ Fire_Stalled(s)
ManualNext == \E s \in Subj :
  \/ Fire_Continue(s)
  \/ Start_Handoff(s)
TimerNext == \E s \in Subj :
  \/ Abandon_StartJob(s)
  \/ RunTimeout_StartJob(s)
  \/ RetryDue_StartJob(s)
  \/ RunTimeout_Handoff(s)
  \/ RetryDue_Handoff(s)
CallNext == \E s \in Subj :
  \/ Done_StartJob(s)
  \/ \E r \in {FALSE, TRUE} : Failed_StartJob(s, r)
  \/ Unknown_StartJob(s)
  \/ \E k \in DOMAIN StartJob_parked[s] : ResolveRetry_StartJob(s, k)
  \/ \E k \in DOMAIN StartJob_parked[s] : ResolveVerify_StartJob(s, k)
  \/ \E k \in DOMAIN StartJob_parked[s] : ResolveDrop_StartJob(s, k)
  \/ Done_Handoff(s)
  \/ \E r \in {FALSE, TRUE} : Failed_Handoff(s, r)
  \/ Unknown_Handoff(s)
  \/ \E k \in DOMAIN Handoff_parked[s] : ResolveRetry_Handoff(s, k)
  \/ \E k \in DOMAIN Handoff_parked[s] : ResolveVerify_Handoff(s, k)
  \/ \E k \in DOMAIN Handoff_parked[s] : ResolveDrop_Handoff(s, k)
  \/ Write_Agent(s)
  \/ Retract_Agent(s)
  \/ Write_Budget(s)
  \/ Retract_Budget(s)
  \/ Write_Card(s)
  \/ Retract_Card(s)
  \/ Write_Disk(s)
  \/ Retract_Disk(s)
  \/ Write_Host(s)
  \/ Retract_Host(s)
  \/ Write_Job(s)
  \/ Retract_Job(s)
  \/ Write_JobRecord(s)
  \/ Retract_JobRecord(s)
  \/ Write_Process(s)
  \/ Retract_Process(s)
  \/ Write_Stalled(s)
  \/ Retract_Stalled(s)
  \/ Write_Waiting(s)
  \/ Retract_Waiting(s)
\* The executor fires auto transitions; the user fires manual ones.
NetNext == AutoNext \/ ManualNext
EnvNext == TimerNext \/ CallNext
Next == NetNext \/ EnvNext
Spec == Init /\ [][Next]_vars
\* The executor fires every enabled auto pair before it returns.
AutoFairness == \A s \in Subj : WF_vars(Start_StartJob(s)) /\ WF_vars(Fire_JobEnded(s)) /\ WF_vars(Fire_AgentTurnEnded(s)) /\ WF_vars(Fire_Stalled(s))
====
