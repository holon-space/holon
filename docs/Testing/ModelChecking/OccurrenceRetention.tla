------------------------- MODULE OccurrenceRetention -------------------------
(***************************************************************************)
(* The executor drops what it keeps of an occurrence once the occurrence   *)
(* is closed: its settle is terminal (done, failed) and no attempt of it   *)
(* is running or open. The attempt entry goes for every id kind; the       *)
(* occurrence entry goes for a minted id only, because a minted number is  *)
(* never minted again and an absent caller id looks like a new one.        *)
(*                                                                         *)
(* Design selects the drop:                                                *)
(*   "rule"        - the rule above                                        *)
(*   "dropopen"    - planted bug (twin DropWithOpenAttempt): a terminal    *)
(*                   settle closes the occurrence while an attempt is open *)
(*   "dropcaller"  - planted bug: a closed caller id is dropped too        *)
(*   "closeatresolve" - planted bug: resolve closes the occurrence while   *)
(*                   an attempt of it is open                              *)
(*   "forgeminted" - the rule, but fire takes any id, minted ones included *)
(*                   (the base before the caller-id type of fire)          *)
(*                                                                         *)
(* Left out: values and outputs, work ids (kept like caller ids), pure     *)
(* firings (no attempt), held readers, the answer chain of settled, undo.  *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS Design, MaxMinted, MaxAttempts

ASSUME /\ Design \in {"rule", "dropopen", "dropcaller", "closeatresolve", "forgeminted"}
       /\ MaxMinted \in Nat \ {0}
       /\ MaxAttempts \in Nat \ {0}

Caller == 0  \* the one caller id; minted numbers start at 1
Minted == 1..MaxMinted
Ids == {Caller} \cup Minted
Slots == 1..MaxAttempts
Terminal == {"done", "failed"}

VARIABLES
    settle,    \* per id: "none" (never fired), "running", "unknown" (parked), "done", "failed"
    seen,      \* per id and attempt: "none", "running", "open", "unknown", "done", "failed"
    keptOcc,   \* the ids the occurrences map holds
    keptAtt,   \* the ids the attempts map holds
    counter,   \* next_minted: the last minted number
    starts,    \* per id: how often a firing started with it
    resolved,  \* the ids a resolve settled
    lost,      \* a result of an open attempt found no entry (UnknownAttempt)
    lateSettled,  \* witness: a late result came for a settled occurrence
    lateResolved  \* witness: a late result came after a resolve

vars == <<settle, seen, keptOcc, keptAtt, counter, starts, resolved, lost,
          lateSettled, lateResolved>>

Init ==
    /\ settle = [o \in Ids |-> "none"]
    /\ seen = [o \in Ids |-> [k \in Slots |-> "none"]]
    /\ keptOcc = {}
    /\ keptAtt = {}
    /\ counter = 0
    /\ starts = [o \in Ids |-> 0]
    /\ resolved = {}
    /\ lost = FALSE
    /\ lateSettled = FALSE
    /\ lateResolved = FALSE

Started(o) == starts[o] > 0

\* Models: crates/petri-workflow/src/exec.rs:outcome (over all attempts).
Outcome(s) ==
    LET used == {k \in Slots : s[k] # "none"}
    IN  IF \E k \in used : s[k] = "done" THEN "done"
        ELSE IF \E k \in used : s[k] = "running" THEN "running"
        ELSE IF \A k \in used : s[k] = "failed" THEN "failed"
        ELSE "unknown"

Closed(st, s, byResolve) ==
    /\ st \in Terminal
    /\ \A k \in Slots : s[k] # "running"
    /\ \/ Design = "dropopen"
       \/ Design = "closeatresolve" /\ byResolve
       \/ \A k \in Slots : s[k] # "open"

RuleClosed(o) ==
    /\ settle[o] \in Terminal
    /\ \A k \in Slots : seen[o][k] \notin {"running", "open"}

\* Models: crates/petri-workflow/src/exec.rs:settle (the one funnel of a
\* terminal settle) and the close in observe after a late result. The new
\* settle and attempts of o are st and s.
Settle(o, st, s, byResolve) ==
    /\ settle' = [settle EXCEPT ![o] = st]
    /\ seen' = [seen EXCEPT ![o] = s]
    /\ IF Closed(st, s, byResolve)
         THEN /\ keptAtt' = keptAtt \ {o}
              /\ keptOcc' = IF o \in Minted \/ Design = "dropcaller"
                              THEN keptOcc \ {o} ELSE keptOcc
         ELSE UNCHANGED <<keptAtt, keptOcc>>

Finish(o, st, s) == Settle(o, st, s, FALSE)

Start(o) ==
    /\ settle' = [settle EXCEPT ![o] = "running"]
    /\ seen' = [seen EXCEPT ![o] = [k \in Slots |-> IF k = 1 THEN "running" ELSE "none"]]
    /\ keptOcc' = keptOcc \cup {o}
    /\ keptAtt' = keptAtt \cup {o}
    /\ starts' = [starts EXCEPT ![o] = @ + 1]
    /\ UNCHANGED <<resolved, lost, lateSettled, lateResolved>>

\* Models: crates/petri-workflow/src/exec.rs:fire (its duplicate check on the
\* occurrences map) and start.
FireCaller ==
    /\ Caller \notin keptOcc
    /\ starts[Caller] < 2  \* state bound: a second run already breaks NoSecondRun
    /\ Start(Caller)
    /\ UNCHANGED counter

\* Models: crates/petri-workflow/src/exec.rs:fire with a minted id, which the
\* base accepts: a dropped number, or a number the counter has not reached.
FireForged(m) ==
    /\ Design = "forgeminted"
    /\ m \notin keptOcc
    /\ starts[m] < 2  \* state bound, as in FireCaller
    /\ Start(m)
    /\ UNCHANGED counter

\* Models: crates/petri-workflow/src/exec.rs:mint and start (an Auto firing,
\* each retry of a failed job included).
Mint ==
    /\ counter < MaxMinted
    /\ counter' = counter + 1
    /\ Start(counter + 1)

\* Models: crates/petri-workflow/src/exec.rs:observe with the attempt live
\* (complete of a running attempt, or the abandon in timers) and
\* continuation, which may issue the next attempt of the same occurrence.
\* r is what the attempt showed: "done", "failed", "unknown", or "open"
\* for an abandon.
Live(o, k, r) ==
    LET s1 == [seen[o] EXCEPT ![k] = r]
        next == k + 1
        settled == settle[o] \in Terminal
    IN  \/ /\ settled
           /\ Finish(o, settle[o], s1)
        \/ /\ ~settled
           /\ r \in {"unknown", "open"}
           /\ next \in Slots
           /\ seen[o][next] = "none"
           /\ Finish(o, settle[o], [s1 EXCEPT ![next] = "running"])
        \/ /\ ~settled
           /\ LET out == Outcome(s1)
              IN  CASE out = "running" -> Finish(o, settle[o], s1)
                    [] out = "unknown" -> Finish(o, "unknown", s1)
                    [] OTHER           -> Finish(o, out, s1)

\* Models: crates/petri-workflow/src/exec.rs:complete of an attempt that is
\* not in flight: it looks the attempt up among the kept attempts that are
\* open, else UnknownAttempt; then observe with no live attempt. A late
\* Unknown keeps the attempt open.
Late(o, k) ==
    /\ seen[o][k] = "open"
    /\ lateSettled' = (lateSettled \/ settle[o] \in Terminal)
    /\ lateResolved' = (lateResolved \/ o \in resolved)
    /\ UNCHANGED <<counter, starts, resolved>>
    /\ IF o \notin keptAtt
         THEN /\ lost' = TRUE
              /\ seen' = [seen EXCEPT ![o][k] = "failed"]
              /\ UNCHANGED <<settle, keptOcc, keptAtt>>
         ELSE /\ UNCHANGED lost
              /\ \E r \in {"done", "failed", "open"} :
                   LET s1 == [seen[o] EXCEPT ![k] = r]
                       out == Outcome(s1)
                   IN  IF settle[o] \in Terminal \/ out \in {"running", "unknown"}
                         THEN Finish(o, settle[o], s1)
                         ELSE Finish(o, out, s1)

\* Models: crates/petri-workflow/src/exec.rs:resolve of a parked occurrence:
\* Verify records, Drop fails, Retry issues the next attempt. It changes the
\* settle and not the attempts: an open attempt stays open.
Resolve(o) ==
    /\ settle[o] = "unknown"
    /\ resolved' = resolved \cup {o}
    /\ UNCHANGED <<counter, starts, lost, lateSettled, lateResolved>>
    /\ \/ Settle(o, "done", seen[o], TRUE)
       \/ Settle(o, "failed", seen[o], TRUE)
       \/ \E k \in Slots :
            /\ seen[o][k] = "none"
            /\ \A j \in Slots : j < k => seen[o][j] # "none"
            /\ Finish(o, "running", [seen[o] EXCEPT ![k] = "running"])

Next ==
    \/ FireCaller
    \/ \E m \in Minted : FireForged(m)
    \/ Mint
    \/ \E o \in Ids, k \in Slots :
         /\ o \in keptAtt
         /\ seen[o][k] = "running"
         /\ \E r \in {"done", "failed", "unknown", "open"} : Live(o, k, r)
         /\ UNCHANGED <<counter, starts, resolved, lost, lateSettled, lateResolved>>
    \/ \E o \in Ids, k \in Slots : Late(o, k)
    \/ \E o \in Ids : Resolve(o)

Spec == Init /\ [][Next]_vars

\* The kept sets equal the rule, computed from the full history.
KeptEqualsRule ==
    /\ keptOcc = {o \in Ids : Started(o) /\ ~(RuleClosed(o) /\ o \in Minted)}
    /\ keptAtt = {o \in Ids : Started(o) /\ ~RuleClosed(o)}

\* A result of an open attempt always finds its entry.
ResultFindsEntry == ~lost

\* A dropped id never runs again.
NoSecondRun == \A o \in Ids : starts[o] <= 1

\* Witnesses: each must be violated, so the properties above do not hold
\* for an empty reason.
NeverLateAfterSettle == ~lateSettled
NeverLateAfterResolve == ~lateResolved
NeverMintedDropped == \A o \in Minted : Started(o) => o \in keptOcc
NeverKeptByOpen ==
    ~\E o \in Ids : settle[o] \in Terminal /\ o \in keptAtt
                    /\ \E k \in Slots : seen[o][k] = "open"
=============================================================================
