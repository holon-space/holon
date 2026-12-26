----------------------------- MODULE PairedSync -----------------------------
(***************************************************************************)
(* An owner and the devices paired with it keep exchanging the edits of    *)
(* their main document. Each device runs one PairedSync net; a round is a  *)
(* two-way version-vector exchange that one device dials and the other     *)
(* serves, both through the one endpoint of the device.                    *)
(*                                                                         *)
(* Design = "good" is the contract. Every other value plants one fault:    *)
(*   "echo"       - Round reads the document version: an import raises it  *)
(*   "swapround"  - Round is not inhibited by Swapping                     *)
(*   "swapserve"  - a device serves rounds while its store is swapped      *)
(*   "stopleak"   - a stop does not wait for the round in flight           *)
(*   "noledger"   - pairing and rounds pass no ledger of the peer          *)
(*   "reachedonly"- the ledger knows a peer only after its first round     *)
(*   "lateenroll" - the owner hands out its store before it lists the peer *)
(*   "latelist"   - the receiver opens its new store before it lists the   *)
(*                  owner                                                  *)
(*   "quietfail"  - an unreachable peer is recorded as synced              *)
(*   "nostart"    - a fresh process counts its peers as synced             *)
(*   "noresume"   - Round does not read Resume                             *)
(*   "clearearly" - the start of a round clears the failure mark           *)
(*   "owndial"    - a served round leaves the failure mark of its dialer   *)
(*   "servedsync" - a served round also counts as the own round of the     *)
(*                  device that served, before the answer has arrived      *)
(*   "pingpong"   - a device that served a round dials back                *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS Design, Devices, Owner,
          MaxEdits,
          MaxEvents   \* resumes, outages, stops, kills and refusals together

ASSUME /\ Design \in {"good", "echo", "swapround", "swapserve", "stopleak",
                      "noledger", "reachedonly", "lateenroll", "latelist", "quietfail",
                      "nostart", "noresume", "clearearly", "owndial",
                      "servedsync", "pingpong"}
       /\ Owner \in Devices
       /\ MaxEdits \in Nat
       /\ MaxEvents \in Nat

VARIABLES
    \* On disk, survive a restart.
    have,       \* have[d][e]: the number of e's edits in d's document
    cut,        \* cut[d]: the version up to which d has cut its history
    ledger,     \* ledger[d][p]: [on, v], the version d knows p to have
    list,       \* list[d]: the peers in d's device list (the place Enrolled)
    swap,       \* swap[d]: "unpaired", "swapping" (the marker is set), "done"
    staged,     \* staged[d]: the owner's document that the swap puts in place
    \* In the process, empty after a restart.
    phase,      \* phase[d]: "running", "stopping", "stopped"
    pending,    \* pending[d]: an edit waits for the debounced adapter
    seq,        \* seq[d]: the register LocalCommit
    resume,     \* resume[d]: the register Resume
    synced,     \* synced[d][p]: the register Synced, [on, seq, resume]
    flight,     \* flight[d][p]: the round d dials to p
    mark,       \* mark[d][p]: the failure mark of (Round, p) at d
    last,       \* last[d][p]: history variable, d's last round with p, dialled or
                \* served, found p unreachable
    \* The environment.
    up,         \* the devices reach each other
    budget      \* the environment steps already used

disk == <<have, cut, ledger, list, swap, staged>>
net == <<pending, seq, resume, synced, flight, mark, last>>
vars == <<disk, phase, net, up, budget>>

Zero == [e \in Devices |-> 0]
Leq(v, w) == \A e \in Devices : v[e] <= w[e]
Min(x, y) == IF x <= y THEN x ELSE y
Max(x, y) == IF x >= y THEN x ELSE y
Join(v, w) == [e \in Devices |-> Max(v[e], w[e])]

NoSync == [on |-> Design = "nostart", seq |-> 0, resume |-> 0]
NoFlight == [at |-> "idle", seq |-> 0, resume |-> 0, doc |-> Zero]
NoMark == [kind |-> "none", seq |-> 0, resume |-> 0]
NoRow == [on |-> FALSE, v |-> Zero]

PerPeer(x) == [d \in Devices |-> [p \in Devices |-> x]]

Init ==
    /\ have = [d \in Devices |-> Zero]
    /\ cut = [d \in Devices |-> Zero]
    /\ ledger = PerPeer(NoRow)
    /\ list = [d \in Devices |-> {}]
    /\ swap = [d \in Devices |-> IF d = Owner THEN "done" ELSE "unpaired"]
    /\ staged = [d \in Devices |-> Zero]
    /\ phase = [d \in Devices |-> "running"]
    /\ pending = [d \in Devices |-> FALSE]
    /\ seq = [d \in Devices |-> 0]
    /\ resume = [d \in Devices |-> 0]
    /\ synced = PerPeer(NoSync)
    /\ flight = PerPeer(NoFlight)
    /\ mark = PerPeer(NoMark)
    /\ last = PerPeer(FALSE)
    /\ up = TRUE
    /\ budget = [edits |-> 0, events |-> 0]

Use(field, max) ==
    /\ budget[field] < max
    /\ budget' = [budget EXCEPT ![field] = @ + 1]

-----------------------------------------------------------------------------
(* Pairing *)

\* The row of a new peer: version zero, so that it holds back every cut.
NewRow == IF Design \in {"noledger", "reachedonly"} THEN NoRow
          ELSE [on |-> TRUE, v |-> Zero]

\* Models: crates/holon-loro-wiring/src/paired_sync_net.rs:enroll
\* A list record, its ledger row and
\* the token in Enrolled are one step.
Enroll(d, p) ==
    /\ phase[d] = "running"
    /\ Owner \in {d, p} /\ d # p
    /\ p \notin list[d]
    /\ d # Owner => swap[d] # "unpaired"
    /\ list' = [list EXCEPT ![d] = @ \cup {p}]
    /\ ledger' = [ledger EXCEPT ![d][p] = NewRow]
    /\ UNCHANGED <<have, cut, swap, staged, phase, net, up, budget>>

\* Models: crates/holon-loro-wiring/src/paired_sync_net.rs:swap_begun
\* The receiver puts Swapping and
\* gets the owner's document of this moment.
SwapBegin(d) ==
    /\ swap[d] = "unpaired"
    /\ phase[d] = "running" /\ phase[Owner] = "running" /\ up
    /\ Design = "lateenroll" \/ d \in list[Owner]
    /\ swap' = [swap EXCEPT ![d] = "swapping"]
    /\ staged' = [staged EXCEPT ![d] = have[Owner]]
    /\ UNCHANGED <<have, cut, ledger, list, phase, net, up, budget>>

\* Models: crates/holon-loro-wiring/src/paired_sync_net.rs:swap_ended
\* The staged store replaces the
\* document; after a restart the re-import does it, because the marker is set.
SwapEnd(d) ==
    /\ swap[d] = "swapping"
    /\ phase[d] = "running"
    /\ Design = "latelist" \/ Owner \in list[d]
    /\ swap' = [swap EXCEPT ![d] = "done"]
    /\ have' = [have EXCEPT ![d] = staged[d]]
    /\ staged' = [staged EXCEPT ![d] = Zero]
    /\ UNCHANGED <<cut, ledger, list, phase, net, up, budget>>

-----------------------------------------------------------------------------
(* Inputs of the net *)

\* Modelling choice: the person; saved at once, reported later.
Edit(d) ==
    /\ phase[d] = "running" /\ swap[d] = "done"
    /\ Use("edits", MaxEdits)
    /\ have' = [have EXCEPT ![d][d] = @ + 1]
    /\ pending' = [pending EXCEPT ![d] = TRUE]
    /\ UNCHANGED <<cut, ledger, list, swap, staged, phase, seq, resume,
                   synced, flight, mark, last, up>>

\* Models: crates/holon-loro-wiring/src/paired_sync_net.rs:follow_local_commits
\* The debounced local-commit adapter.
LocalCommit(d) ==
    /\ phase[d] = "running"
    /\ pending[d]
    /\ pending' = [pending EXCEPT ![d] = FALSE]
    /\ seq' = [seq EXCEPT ![d] = @ + 1]
    /\ UNCHANGED <<disk, phase, resume, synced, flight, mark, last, up, budget>>

\* Models: crates/holon-loro-wiring/src/paired_sync_net.rs:resumed
\* The app comes to the front.
Resume(d) ==
    /\ phase[d] = "running"
    /\ Use("events", MaxEvents)
    /\ resume' = [resume EXCEPT ![d] = @ + 1]
    /\ UNCHANGED <<disk, phase, pending, seq, synced, flight, mark, last, up>>

-----------------------------------------------------------------------------
(* The transition Round *)

\* The input of (Round, p) is newer than the last round and has no mark.
Bind(d, p) ==
    /\ p \in list[d]
    /\ \/ ~synced[d][p].on
       \/ synced[d][p].seq < seq[d]
       \/ (Design # "noresume" /\ synced[d][p].resume < resume[d])
    /\ ~(/\ mark[d][p].kind # "none"
         /\ mark[d][p].seq = seq[d]
         /\ (Design = "noresume" \/ mark[d][p].resume = resume[d]))

\* Models: crates/holon-loro-wiring/src/paired_sync_net.rs:net
\* Round fires; the effect takes the
\* document of this moment.
RoundStart(d, p) ==
    /\ phase[d] = "running"
    /\ Design = "swapround" \/ swap[d] = "done"
    /\ flight[d][p].at = "idle"
    /\ Bind(d, p)
    /\ flight' = [flight EXCEPT ![d][p] = [at |-> "sent", seq |-> seq[d],
                                           resume |-> resume[d], doc |-> have[d]]]
    /\ mark' = IF Design = "clearearly" THEN [mark EXCEPT ![d][p] = NoMark] ELSE mark
    /\ UNCHANGED <<disk, phase, pending, seq, resume, synced, last, up, budget>>

Serves(p, d) ==
    /\ up
    /\ phase[p] = "running"
    /\ d \in list[p]
    /\ swap[p] = "done" \/ (Design = "swapserve" /\ swap[p] = "swapping")

\* What d learns about p's version from a round.
Learn(d, p, v) ==
    ledger' = IF Design = "noledger" THEN ledger
              ELSE [ledger EXCEPT ![d][p] = [on |-> TRUE, v |-> Join(@.v, v)]]

\* An import writes no input of the net.
Import(d, v) ==
    /\ have' = [have EXCEPT ![d] = Join(@, v)]
    /\ seq' = IF Design = "echo" /\ ~Leq(v, have[d])
                THEN [seq EXCEPT ![d] = @ + 1] ELSE seq

\* Models: crates/holon-loro-wiring/src/paired_sync_net.rs:serve
\* p imports what d sent and answers
\* with its own document; p does not yet know that the answer arrives. So p
\* clears its mark for d but puts no Synced: an input whose round failed fires
\* again.
Serve(d, p) ==
    /\ flight[d][p].at = "sent"
    /\ Serves(p, d)
    /\ Import(p, flight[d][p].doc)
    /\ Learn(p, d, flight[d][p].doc)
    /\ flight' = [flight EXCEPT ![d][p].at = "reply", ![d][p].doc = have'[p]]
    /\ mark' = IF Design = "owndial" THEN mark ELSE [mark EXCEPT ![p][d] = NoMark]
    /\ last' = [last EXCEPT ![p][d] = FALSE]
    /\ synced' = CASE Design = "pingpong" -> [synced EXCEPT ![p][d] = NoSync]
                   [] Design = "servedsync" ->
                        [synced EXCEPT ![p][d] = [on |-> TRUE, seq |-> seq[p],
                                                  resume |-> resume[p]]]
                   [] OTHER -> synced
    /\ UNCHANGED <<cut, list, swap, staged, phase, pending, resume, up, budget>>

\* Models: crates/holon-loro-wiring/src/paired_sync_net.rs:round
\* The dialer imports the answer and
\* puts the fact Synced with the inputs that the round took.
RoundOk(d, p) ==
    /\ flight[d][p].at = "reply"
    /\ Import(d, flight[d][p].doc)
    /\ Learn(d, p, flight[d][p].doc)
    /\ synced' = [synced EXCEPT ![d][p] = [on |-> TRUE, seq |-> flight[d][p].seq,
                                           resume |-> flight[d][p].resume]]
    /\ flight' = [flight EXCEPT ![d][p] = NoFlight]
    /\ mark' = [mark EXCEPT ![d][p] = NoMark]
    /\ last' = [last EXCEPT ![d][p] = FALSE]
    /\ UNCHANGED <<cut, list, swap, staged, phase, pending, resume, up, budget>>

Fails(d, p, kind) ==
    /\ flight' = [flight EXCEPT ![d][p] = NoFlight]
    /\ last' = [last EXCEPT ![d][p] = kind = "unreachable"]
    /\ IF Design = "quietfail" /\ kind = "unreachable"
         THEN /\ synced' = [synced EXCEPT ![d][p] =
                              [on |-> TRUE, seq |-> flight[d][p].seq,
                               resume |-> flight[d][p].resume]]
              /\ mark' = [mark EXCEPT ![d][p] = NoMark]
         ELSE /\ mark' = [mark EXCEPT ![d][p] =
                            [kind |-> kind, seq |-> flight[d][p].seq,
                             resume |-> flight[d][p].resume]]
              /\ UNCHANGED synced

\* Models: crates/holon-loro-wiring/src/paired_sync_net.rs:round
\* The peer or its answer is lost.
RoundUnreachable(d, p) ==
    /\ flight[d][p].at # "idle"
    /\ ~Serves(p, d)
    /\ Fails(d, p, "unreachable")
    /\ UNCHANGED <<disk, phase, pending, seq, resume, up, budget>>

\* Models: crates/holon-loro-wiring/src/paired_sync_net.rs:round
\* The store of the peer refuses.
RoundRefused(d, p) ==
    /\ flight[d][p].at = "sent"
    /\ Serves(p, d)
    /\ Use("events", MaxEvents)
    /\ Fails(d, p, "refused")
    /\ UNCHANGED <<disk, phase, pending, seq, resume, up>>

-----------------------------------------------------------------------------
(* History *)

\* The newest version that d and every peer in its ledger have.
CutPoint(d) ==
    LET rows == {p \in Devices : ledger[d][p].on}
    IN [e \in Devices |->
          CHOOSE n \in 0..have[d][e] :
            /\ \A p \in rows : n <= ledger[d][p].v[e]
            /\ \/ n = have[d][e]
               \/ \E p \in rows : n = ledger[d][p].v[e]]

\* Modelling choice: the compaction of the main document, at any moment.
Cut(d) ==
    /\ phase[d] = "running" /\ swap[d] = "done"
    /\ Leq(cut[d], CutPoint(d))
    /\ cut[d] # CutPoint(d)
    /\ cut' = [cut EXCEPT ![d] = CutPoint(d)]
    /\ UNCHANGED <<have, ledger, list, swap, staged, phase, net, up, budget>>

-----------------------------------------------------------------------------
(* Lifecycle and environment *)

InFlight(d) == {p \in Devices : flight[d][p].at # "idle"}

\* Models: crates/holon-loro-wiring/src/paired_sync_net.rs:stop
\* From here no round starts and none
\* is served.
Stop(d) ==
    /\ phase[d] = "running"
    /\ Use("events", MaxEvents)
    /\ phase' = [phase EXCEPT ![d] = "stopping"]
    /\ UNCHANGED <<disk, net, up>>

\* The process memory of d is gone; `flight` and `mark` are given.
Forget(d) ==
    /\ pending' = [pending EXCEPT ![d] = FALSE]
    /\ seq' = [seq EXCEPT ![d] = 0]
    /\ resume' = [resume EXCEPT ![d] = 0]
    /\ synced' = [synced EXCEPT ![d] = [p \in Devices |-> NoSync]]
    /\ mark' = [mark EXCEPT ![d] = [p \in Devices |-> NoMark]]
    /\ last' = [last EXCEPT ![d] = [p \in Devices |-> FALSE]]

\* Models: crates/holon-loro-wiring/src/paired_sync_net.rs:drive
\* The stop returns after its rounds.
Stopped(d) ==
    /\ phase[d] = "stopping"
    /\ Design = "stopleak" \/ InFlight(d) = {}
    /\ phase' = [phase EXCEPT ![d] = "stopped"]
    /\ Forget(d)
    /\ UNCHANGED <<disk, flight, up, budget>>

\* Modelling choice: the system ends the process at any moment.
Kill(d) ==
    /\ phase[d] = "running"
    /\ Use("events", MaxEvents)
    /\ phase' = [phase EXCEPT ![d] = "stopped"]
    /\ flight' = [flight EXCEPT ![d] = [p \in Devices |-> NoFlight]]
    /\ Forget(d)
    /\ UNCHANGED <<disk, up>>

\* Models: crates/holon-loro-wiring/src/paired_sync_net.rs:start
\* Boot puts Enrolled from the list
\* and Swapping from the marker.
Restart(d) ==
    /\ phase[d] = "stopped"
    /\ phase' = [phase EXCEPT ![d] = "running"]
    /\ UNCHANGED <<disk, net, up, budget>>

\* Modelling choice: the environment; a bounded number of outages.
Partition ==
    /\ up
    /\ Use("events", MaxEvents)
    /\ up' = FALSE
    /\ UNCHANGED <<disk, phase, net>>

\* Modelling choice: the environment; an outage always ends.
Reconnect ==
    /\ ~up
    /\ up' = TRUE
    /\ UNCHANGED <<disk, phase, net, budget>>

Next ==
    \/ \E d \in Devices :
         \/ SwapBegin(d) \/ SwapEnd(d) \/ Edit(d) \/ LocalCommit(d) \/ Resume(d)
         \/ Cut(d) \/ Stop(d) \/ Stopped(d) \/ Kill(d) \/ Restart(d)
    \/ \E d, p \in Devices :
         \/ Enroll(d, p) \/ RoundStart(d, p) \/ Serve(d, p) \/ RoundOk(d, p)
         \/ RoundUnreachable(d, p) \/ RoundRefused(d, p)
    \/ Partition \/ Reconnect

RoundStep(d, p) ==
    Serve(d, p) \/ RoundOk(d, p) \/ RoundUnreachable(d, p) \/ RoundRefused(d, p)

Spec ==
    /\ Init /\ [][Next]_vars
    /\ WF_vars(Reconnect)
    /\ \A d \in Devices :
         /\ WF_vars(SwapEnd(d)) /\ WF_vars(LocalCommit(d))
         /\ WF_vars(Stopped(d)) /\ WF_vars(Restart(d))
    /\ \A d, p \in Devices :
         /\ WF_vars(RoundStart(d, p)) /\ WF_vars(RoundStep(d, p))

-----------------------------------------------------------------------------
(* Properties *)

Pairs == {q \in Devices \X Devices : q[1] # q[2]}

NoRoundWhileSwapping ==
    \A q \in Pairs : swap[q[1]] = "swapping" => flight[q[1]][q[2]].at = "idle"

StoppedRunsNoRound ==
    \A d \in Devices : phase[d] = "stopped" => InFlight(d) = {}

\* Another device's edit that arrives at d gives d no reason for a round. The
\* repeat of a failed round, whose mark the same step clears, has its own input.
ImportStartsNoRound ==
    [][\A q \in Pairs :
         (\E e \in Devices \ {q[1]} : have'[q[1]][e] # have[q[1]][e])
           => (Bind(q[1], q[2])' => \/ Bind(q[1], q[2])
                                    \/ mark[q[1]][q[2]].kind # "none")]_vars

\* Rounds do not cause each other for ever.
RoundsEnd == <>[](\A d \in Devices : InFlight(d) = {})

\* The document p has, or gets when its swap ends.
Holds(p) == IF swap[p] = "swapping" THEN staged[p] ELSE have[p]

\* The ledger never says more than the peer has.
LedgerTrue ==
    \A q \in Pairs : ledger[q[1]][q[2]].on => Leq(ledger[q[1]][q[2]].v, Holds(q[2]))

\* History is never cut past what an enrolled device has, also one that no
\* round has reached. A device without the owner's store gets it uncut later.
CutWithinDevices ==
    \A q \in Pairs :
      (q[2] \in list[q[1]] /\ swap[q[2]] # "unpaired")
        => Leq(cut[q[1]], Holds(q[2]))

\* PeerUnreachable(d, p) is shown exactly while the last round between
\* them that d took part in failed so, whoever dialled it.
Unreachable(d, p) == mark[d][p].kind = "unreachable"
UnreachableTracksRound ==
    \A q \in Pairs :
      Unreachable(q[1], q[2]) <=> last[q[1]][q[2]]

BothEnrolled(d, p) == p \in list[d] /\ d \in list[p]
Lags(d, p) == have[p][d] < have[d][d]
Shown(d, p) == mark[d][p].kind # "none"

\* An edit that p lacks and that no step of d is about to send is shown.
LagShown ==
    \A q \in Pairs : LET d == q[1] p == q[2] IN
      (/\ BothEnrolled(d, p) /\ phase[d] = "running" /\ swap[d] = "done"
       /\ ~pending[d] /\ flight[d][p].at = "idle" /\ ~Bind(d, p)
       /\ Lags(d, p))
        => Shown(d, p)

\* In the end each device has the edits of the other, or its user sees why not.
ConvergesOrShown ==
    \A q \in Pairs :
      <>[](BothEnrolled(q[1], q[2]) => (~Lags(q[1], q[2]) \/ Shown(q[1], q[2])))

\* Each input ends in a round for it, good or failed.
Answered(d, p) ==
    \/ phase[d] # "running" \/ swap[d] # "done" \/ p \notin list[d]
    \/ synced[d][p] = [on |-> TRUE, seq |-> seq[d], resume |-> resume[d]]
    \/ (Shown(d, p) /\ mark[d][p].seq = seq[d] /\ mark[d][p].resume = resume[d])
InputAnswered == \A q \in Pairs : []<>Answered(q[1], q[2])

-----------------------------------------------------------------------------
(* Witnesses: each action, and each case a property speaks about, occurs. *)

One(A(_)) == \E d \in Devices : A(d)
Two(A(_, _)) == \E d, p \in Devices : A(d, p)

NeverEnroll == [][~Two(Enroll)]_vars
NeverSwapBegin == [][~One(SwapBegin)]_vars
NeverSwapEnd == [][~One(SwapEnd)]_vars
NeverEdit == [][~One(Edit)]_vars
NeverLocalCommit == [][~One(LocalCommit)]_vars
NeverResume == [][~One(Resume)]_vars
NeverRoundStart == [][~Two(RoundStart)]_vars
NeverServe == [][~Two(Serve)]_vars
NeverRoundOk == [][~Two(RoundOk)]_vars
NeverRoundUnreachable == [][~Two(RoundUnreachable)]_vars
NeverRoundRefused == [][~Two(RoundRefused)]_vars
NeverCut == [][~One(Cut)]_vars
NeverStop == [][~One(Stop)]_vars
NeverStopped == [][~One(Stopped)]_vars
NeverKill == [][~One(Kill)]_vars
NeverRestart == [][~One(Restart)]_vars
NeverPartition == [][~Partition]_vars
NeverReconnect == [][~Reconnect]_vars

\* Both devices have an edit of the other.
NeverBothWays ==
    ~\E q \in Pairs : have[q[1]][q[2]] > 0 /\ have[q[2]][q[1]] > 0
\* An import brings something new.
NeverImport ==
    [][\A q \in Pairs : swap[q[1]] = "done" => have'[q[1]][q[2]] = have[q[1]][q[2]]]_vars
\* A stop has a round to wait for.
NeverStopWaits == \A d \in Devices : phase[d] = "stopping" => InFlight(d) = {}
\* A peer is enrolled and paired, no round reached it, and edits wait for a cut.
NeverUnreachedHoldsCut ==
    ~\E q \in Pairs :
        /\ q[2] \in list[q[1]] /\ swap[q[2]] = "done"
        /\ ledger[q[1]][q[2]] = [on |-> TRUE, v |-> Zero]
        /\ Lags(q[1], q[2])
\* Each device has cut an edit of its own, because a round told it so.
NeverCutAfterRound ==
    ~\A d \in Devices : \E p \in list[d] :
        ledger[d][p].on /\ ledger[d][p].v[d] > 0 /\ cut[d][d] > 0
\* A served round clears a mark, and the failed round is due again.
NeverRepeat ==
    [][~\E q \in Pairs : Serve(q[2], q[1]) /\ ~Bind(q[1], q[2]) /\ Bind(q[1], q[2])']_vars
\* A swap is still open after a restart, with the peer already in the list.
NeverRestartInSwap ==
    [][~\E d \in Devices : swap[d] = "swapping" /\ list[d] # {} /\ Restart(d)]_vars
\* The unreachable peer has every edit and nothing runs, and the condition is
\* still shown: no round has succeeded since the failure.
NeverStaleNotice ==
    ~\E q \in Pairs :
        /\ Unreachable(q[1], q[2]) /\ up /\ have[q[1]] = have[q[2]]
        /\ have[q[1]] # Zero /\ BothEnrolled(q[1], q[2])
        /\ \A d \in Devices : /\ phase[d] = "running" /\ ~pending[d]
                              /\ InFlight(d) = {} /\ \A p \in Devices : ~Bind(d, p)
\* Without an outage, a stop or a refusal no such notice stays.
NoStaleNoticeWhenCalm == budget.events = 0 => NeverStaleNotice
=============================================================================
