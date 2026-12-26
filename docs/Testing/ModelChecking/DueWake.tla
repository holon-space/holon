------------------------------ MODULE DueWake ------------------------------
(***************************************************************************)
(* The owner of a shell waits in Shell::due until it has something to do: *)
(* an effect that nobody took, the executor's next due time, or firings    *)
(* that a call which ran out of rounds left enabled. A writer              *)
(* on another thread changes the executor under its lock and then signals *)
(* a change counter. The owner subscribes to the counter, reads, and       *)
(* sleeps until a signal or its read due time.                             *)
(*                                                                         *)
(* Design selects the owner and the writers:                               *)
(*   "subscribefirst" - subscribe, then read, then sleep; every change     *)
(*                      signals                                            *)
(*   "readfirst"      - planted bug: read, then subscribe, then sleep      *)
(*   "poll"           - planted bug: the owner also wakes on each tick     *)
(*   "early"          - planted bug: any wake returns, nothing re-read     *)
(*   "nowakecomplete" - planted bug: a change by complete does not signal  *)
(*   "nowakefailed"   - planted bug: a call that fails does not signal     *)
(*   "silentfailed"   - planted bug: next_due does not tell of the firings *)
(*                      a failed call left                                 *)
(*                                                                         *)
(* AlsoPassed: the owner hands in its own time `also` and it has passed   *)
(* already at each call (else the owner hands in none).                    *)
(*                                                                         *)
(* Left out: an `also` in the future (one more read of the same kind as    *)
(* the due time), more than one writer, effect contents, the executor's timer kinds (one *)
(* due time stands for the earliest of them).                              *)
(***************************************************************************)
EXTENDS Naturals

CONSTANTS Design, MaxT, MaxWrites, MaxDrops, AlsoPassed

ASSUME /\ Design \in {"subscribefirst", "readfirst", "poll", "early", "nowakecomplete",
                    "nowakefailed", "silentfailed"}
       /\ MaxT \in Nat \ {0}
       /\ MaxWrites \in Nat
       /\ MaxDrops \in Nat
       /\ AlsoPassed \in BOOLEAN

NoTime == MaxT + 1  \* no timer waits
Times == 0..NoTime

VARIABLES
    now,       \* the clock
    due,       \* Executor::next_due, NoTime for None
    queued,    \* the shell holds an effect that nobody took
    unrest,    \* a call ran out of rounds and no call quiesced since
    version,   \* the change counter the writers signal
    sub,       \* the counter value the owner subscribed at
    odue,      \* the due time the owner read
    pc,        \* the owner: "idle", "sub", "read", "subafter", "sleep", "ret"
    wpc,       \* the writer: "free", or "changed" between its change and its signal
    wkind,     \* the call that made the last change: "write", "complete" or "failed"
    writes,    \* changes made so far
    drops,     \* due futures the owner dropped
    causeless, \* the owner woke with no signal and no due time reached
    early,     \* due returned with nothing to do
    afterWake, \* the owner woke in this call of due
    also,      \* the owner's own time of this call, NoTime for none
    sleptPastAlso, \* the owner slept with its `also` passed
    alsoOnly,  \* witness: due returned with only a passed `also` as its cause
    wokeByWrite, wokeByTimer, writeInGap, dropped, rewait  \* witnesses

vars == <<now, due, queued, unrest, version, sub, odue, pc, wpc, wkind, writes, drops, afterWake, also,
          causeless, early, wokeByWrite, wokeByTimer, writeInGap, dropped, rewait>>
ghosts == <<sleptPastAlso, alsoOnly, causeless, early, wokeByWrite, wokeByTimer, writeInGap, dropped, rewait>>

Init ==
    /\ now = 0
    /\ due \in Times
    /\ queued = FALSE
    /\ unrest = FALSE
    /\ version = 0
    /\ sub = 0
    /\ odue = NoTime
    /\ pc = "idle"
    /\ wpc = "free"
    /\ wkind = "write"
    /\ writes = 0
    /\ drops = 0
    /\ afterWake = FALSE
    /\ also = NoTime
    /\ sleptPastAlso = FALSE
    /\ alsoOnly = FALSE
    /\ causeless = FALSE
    /\ early = FALSE
    /\ wokeByWrite = FALSE
    /\ wokeByTimer = FALSE
    /\ writeInGap = FALSE
    /\ dropped = FALSE
    /\ rewait = FALSE

Work == queued \/ unrest \/ now >= due \/ now >= also
\* What the read of the owner sees of it.
Seen == queued \/ (unrest /\ Design # "silentfailed") \/ now >= due \/ now >= also
Signalled == version > sub
TimerUp == now >= odue

\* The start of the loop in Shell::due: on a call, and again after a wake.
Begin == IF Design = "readfirst" THEN "read" ELSE "sub"

\* Models: crates/holon-net-shell/src/lib.rs:Shell::due (a new call).
Call ==
    /\ pc = "idle"
    /\ pc' = Begin
    /\ afterWake' = FALSE
    /\ also' = IF AlsoPassed THEN now ELSE NoTime
    /\ UNCHANGED <<now, due, queued, unrest, version, sub, odue, wpc, wkind, writes, drops, ghosts>>

\* Models: crates/holon-net-shell/src/lib.rs:Shell::due (the subscription,
\* before the read in "subscribefirst").
Subscribe ==
    /\ pc = "sub"
    /\ sub' = version
    /\ pc' = "read"
    /\ UNCHANGED <<now, due, queued, unrest, version, odue, wpc, wkind, writes, drops, afterWake, also, ghosts>>

\* Models: crates/holon-net-shell/src/lib.rs:Shell::due (the read of
\* Executor::next_due and of the queued effects under the lock).
Read ==
    /\ pc = "read"
    /\ odue' = IF also < due THEN also ELSE due
    /\ IF Seen
         THEN /\ pc' = "ret"
              /\ alsoOnly' = (alsoOnly \/ ~(queued \/ unrest \/ now >= due))
              /\ UNCHANGED <<rewait, sleptPastAlso>>
         ELSE /\ pc' = IF Design = "readfirst" THEN "subafter" ELSE "sleep"
              /\ rewait' = (rewait \/ afterWake)
              /\ sleptPastAlso' = (sleptPastAlso \/ now >= also)
              /\ UNCHANGED alsoOnly
    /\ UNCHANGED <<now, due, queued, unrest, version, sub, wpc, wkind, writes, drops, afterWake, also,
                   causeless, early, wokeByWrite, wokeByTimer, writeInGap, dropped>>

\* Modelling choice: the subscription after the read of "readfirst".
SubscribeAfter ==
    /\ pc = "subafter"
    /\ sub' = version
    /\ pc' = "sleep"
    /\ UNCHANGED <<now, due, queued, unrest, version, odue, wpc, wkind, writes, drops, afterWake, also, ghosts>>

\* Models: crates/holon-net-shell/src/lib.rs:Shell::due (the select of the
\* change signal and one sleep until the read due time).
Wake ==
    /\ pc = "sleep"
    /\ Signalled \/ TimerUp \/ Design = "poll"
    /\ causeless' = (causeless \/ ~(Signalled \/ TimerUp))
    /\ wokeByWrite' = (wokeByWrite \/ Signalled)
    /\ wokeByTimer' = (wokeByTimer \/ TimerUp)
    /\ IF Design = "early"
         THEN /\ pc' = "ret"
              /\ early' = (early \/ ~Work)
         ELSE /\ pc' = Begin
              /\ UNCHANGED early
    /\ afterWake' = TRUE
    /\ UNCHANGED <<now, due, queued, unrest, version, sub, odue, wpc, wkind, writes, drops, also,
                   writeInGap, dropped, rewait, sleptPastAlso, alsoOnly>>

\* Models: crates/holon-netd/src/host.rs:HostedNet::drive (after due
\* returns: Shell::step takes the queued effects and runs the timers; the
\* executor's next due time is then later than now, or none). A step that
\* runs out of rounds too ends the owner with the error: not modelled.
Handle ==
    /\ pc = "ret"
    /\ queued' = FALSE
    /\ unrest' = FALSE
    /\ IF now >= due
         THEN due' \in {t \in Times : t > now}
         ELSE UNCHANGED due
    /\ pc' = "idle"
    /\ UNCHANGED <<now, version, sub, odue, wpc, wkind, writes, drops, afterWake, also, ghosts>>

\* Models: crates/holon-netd/src/host.rs:HostedNet::drive (its select!
\* drops the due future between the wake and the return, or while it sleeps, and
\* calls due again later).
Drop ==
    /\ pc \in {"sleep", "ret"}
    /\ drops < MaxDrops
    /\ drops' = drops + 1
    /\ dropped' = TRUE
    /\ pc' = "idle"
    /\ UNCHANGED <<now, due, queued, unrest, version, sub, odue, wpc, wkind, writes, afterWake, also,
                   causeless, early, wokeByWrite, wokeByTimer, writeInGap, rewait,
                   sleptPastAlso, alsoOnly>>

\* Models: crates/holon-net-shell/src/lib.rs:Shell::write, apply, fire,
\* complete, step on another thread: the change under the executor lock
\* (an effect queued, an earlier due time, or a call that ran out of rounds
\* and left firings enabled). A call that succeeds has quiesced.
Change ==
    /\ wpc = "free"
    /\ writes < MaxWrites
    /\ writes' = writes + 1
    /\ wpc' = "changed"
    /\ writeInGap' = (writeInGap \/ pc \in {"sub", "read", "subafter"})
    /\ \/ /\ queued' = TRUE
          /\ unrest' = FALSE
          /\ UNCHANGED due
          /\ wkind' \in {"write", "complete"}
       \/ /\ \E t \in now..MaxT : t < due /\ due' = t
          /\ unrest' = FALSE
          /\ UNCHANGED queued
          /\ wkind' = "write"
       \/ /\ unrest' = TRUE
          /\ UNCHANGED <<due, queued>>
          /\ wkind' = "failed"
    /\ UNCHANGED <<now, version, sub, odue, pc, drops, afterWake, also,
                   causeless, early, wokeByWrite, wokeByTimer, dropped, rewait,
                   sleptPastAlso, alsoOnly>>

\* Models: crates/holon-net-shell/src/lib.rs:Shell::call (the signal
\* when the call ends, however it ends, outside the executor lock).
Signal ==
    /\ wpc = "changed"
    /\ wpc' = "free"
    /\ version' = IF \/ Design = "nowakecomplete" /\ wkind = "complete"
                     \/ Design = "nowakefailed" /\ wkind = "failed"
                    THEN version ELSE version + 1
    /\ UNCHANGED <<now, due, queued, unrest, sub, odue, pc, wkind, writes, drops, afterWake, also, ghosts>>

\* Modelling choice: the clock of the tokio runtime.
Tick ==
    /\ now < MaxT
    /\ now' = now + 1
    /\ UNCHANGED <<due, queued, unrest, version, sub, odue, pc, wpc, wkind, writes, drops, afterWake, also, ghosts>>

Next == Call \/ Subscribe \/ Read \/ SubscribeAfter \/ Wake \/ Handle
        \/ Drop \/ Change \/ Signal \/ Tick

Spec ==
    /\ Init /\ [][Next]_vars
    /\ WF_vars(Call) /\ WF_vars(Subscribe) /\ WF_vars(Read) /\ WF_vars(SubscribeAfter)
    /\ WF_vars(Wake) /\ WF_vars(Handle) /\ WF_vars(Signal) /\ WF_vars(Tick)

\* A queued effect, a reached due time or a firing left never waits for ever.
DueServed == /\ [](queued ~> ~queued)
             /\ [](unrest ~> ~unrest)
             /\ [](now >= due ~> now < due)

\* The safety form: a sleeping owner with work to do has a wake on the way.
NoMissedWake ==
    (pc = "sleep" /\ Work) => (Signalled \/ TimerUp \/ wpc = "changed")

\* No wake without a cause: a signal or the read due time.
NoWakeWithoutCause == ~causeless

\* due never returns with nothing to do.
NeverEarly == ~early

\* An `also` that has passed ends the wait at once.
PassedAlsoEndsAtOnce == ~sleptPastAlso

\* Witnesses: each must be violated.
NeverReturnOnAlsoOnly == ~alsoOnly
NeverWokenByWrite == ~wokeByWrite
NeverWokenByTimer == ~wokeByTimer
NeverWriteInGap == ~writeInGap
NeverDropped == ~dropped
NeverWokenByUnrest == ~(pc = "read" /\ afterWake /\ unrest /\ ~queued /\ now < due)
NeverRewaitAfterWake == ~rewait
=============================================================================
