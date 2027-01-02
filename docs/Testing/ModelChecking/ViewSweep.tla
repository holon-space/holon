------------------------------ MODULE ViewSweep ------------------------------
(***************************************************************************)
(* The leases of the watch views in the database actor, beside the pages   *)
(* that open them, the writes the clean-up gives way to, a reset and a     *)
(* restart. Asking, counting and dropping are steps of ONE queue.          *)
(*                                                                         *)
(* Places: creating (waits for the view it stands on), leased, pinned,     *)
(* idle (no lease, oldest first), dropping (the one view being dropped).   *)
(*                                                                         *)
(* Off is the set of rules of the design that are switched off:            *)
(*   "leases"  - the drop picks only views without a lease                 *)
(*   "untaken" - an answer that nobody takes gives its lease back          *)
(*   "epoch"   - a release of an older epoch does not count                *)
(*   "deps"    - a view that another view stands on, or waits for, is in   *)
(*               use                                                       *)
(*   "stop"    - no drop starts while a write is new                       *)
(*   "forget"  - the actor forgets a view that the reset drops, whatever   *)
(*               holds it, a pin too                                       *)
(***************************************************************************)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS Off, Views, Pages, Preload, Dep, Keep, MaxWrites, MaxGen

ASSUME /\ Off \subseteq {"leases", "untaken", "epoch", "deps", "stop", "forget"}
       /\ Views \subseteq Nat
       /\ Preload \subseteq Views
       /\ Dep \in [Views -> Views \cup {0}]
       /\ Keep \in Nat

On(rule) == rule \notin Off
None == 0
\* The Dep of the cfgs: view 2 stands on view 1.
TwoOnOne == [v \in Views |-> IF v = 2 THEN 1 ELSE 0]

VARIABLES
    exists,   \* the view is in the database file
    leases,   \* the actor's lease count of each view
    creating, \* the askers parked on a view that waits for the view it stands on
    pinned,   \* the views the actor holds as live without a lease
    idle,     \* views without a lease and without a pin, oldest first
    q,        \* the actor's queue: acquire, release and write commands
    gen,      \* the epoch of each view; a reset that drops it starts a new one
    pc,       \* each page: "closed", "asking", "gone", "answered", "open"
    view,     \* the view each page asks for or holds, None for a closed or gone one
    dropping, \* the view the actor drops right now, None for none
    fresh,    \* a write came and 2 seconds of quiet have not passed yet
    writes,   \* writes so far
    waits     \* drops that the newest write waited for

vars == <<exists, leases, creating, pinned, idle, q, gen, pc, view, dropping, fresh, writes, waits>>

Msg(k, p, v, g) == [k |-> k, p |-> p, v |-> v, g |-> g]
NoPage == "none"

\* The views of S in ascending order.
Sorted(S) == CHOOSE s \in [1..Cardinality(S) -> S] :
                 \A i, j \in 1..Cardinality(S) : i < j => s[i] < s[j]
InIdle(v) == \E i \in 1..Len(idle) : idle[i] = v
Without(s, gone) == SelectSeq(s, LAMBDA x : x \notin gone)

\* A view that stands on v is in the file or waits to be made.
HasUser(v) == On("deps") /\ \E w \in Views : Dep[w] = v /\ (exists[w] \/ creating[w] # {})
IdleNow == {v \in Views : InIdle(v) /\ ~HasUser(v)}
StandsOn(v) == {w \in Views : Dep[w] = v /\ exists[w]}
Busy == dropping # None

\* The releases of the pages of S, with the epoch of their view, in some order.
RECURSIVE Releases(_)
Releases(S) == IF S = {} THEN <<>>
               ELSE LET p == CHOOSE x \in S : TRUE
                    IN <<Msg("release", p, view[p], gen[view[p]])>> \o Releases(S \ {p})

Init ==
    /\ exists \in [Views -> BOOLEAN]
    /\ \A v \in Preload : exists[v]
    /\ \A w \in Views : exists[w] /\ Dep[w] # 0 => exists[Dep[w]]
    /\ leases = [v \in Views |-> 0]
    /\ creating = [v \in Views |-> {}]
    /\ pinned = Preload
    /\ idle = Sorted({v \in Views : exists[v] /\ v \notin Preload})
    /\ q = <<>>
    /\ gen = [v \in Views |-> 0]
    /\ pc = [p \in Pages |-> "closed"]
    /\ view = [p \in Pages |-> None]
    /\ dropping = None
    /\ fresh = FALSE
    /\ writes = 0
    /\ waits = 0

\* Models: crates/holon-turso/src/turso.rs:acquire_view_lease
Ask(p) ==
    /\ pc[p] = "closed"
    /\ \E v \in Views :
        /\ view' = [view EXCEPT ![p] = v]
        /\ q' = Append(q, Msg("acquire", p, v, 0))
    /\ pc' = [pc EXCEPT ![p] = "asking"]
    /\ UNCHANGED <<exists, leases, creating, pinned, idle, gen, dropping, fresh, writes, waits>>

\* Models: crates/holon-turso/src/turso.rs:LeaseReply::drop (the asker goes;
\* an answer that came and was not read gives its lease back).
Leave(p) ==
    \/ /\ pc[p] = "asking"
       /\ pc' = [pc EXCEPT ![p] = "gone"]
       /\ UNCHANGED q
    \/ /\ pc[p] = "answered"
       /\ pc' = [pc EXCEPT ![p] = "closed"]
       /\ q' = IF On("untaken") THEN Append(q, Msg("release", p, view[p], gen[view[p]])) ELSE q
    /\ view' = [view EXCEPT ![p] = None]
    /\ UNCHANGED <<exists, leases, creating, pinned, idle, gen, dropping, fresh, writes, waits>>

\* The page reads its answer and listens.
Take(p) ==
    /\ pc[p] = "answered"
    /\ pc' = [pc EXCEPT ![p] = "open"]
    /\ UNCHANGED <<exists, leases, creating, pinned, idle, q, gen, view, dropping, fresh, writes, waits>>

\* Models: crates/holon-turso/src/turso.rs:release_view_lease (the stream ends).
Close(p) ==
    /\ pc[p] = "open"
    /\ pc' = [pc EXCEPT ![p] = "closed"]
    /\ q' = Append(q, Msg("release", p, view[p], gen[view[p]]))
    /\ view' = [view EXCEPT ![p] = None]
    /\ UNCHANGED <<exists, leases, creating, pinned, idle, gen, dropping, fresh, writes, waits>>

\* Models: crates/holon-turso/src/turso.rs:DbHandle::execute
Key ==
    /\ writes < MaxWrites
    /\ writes' = writes + 1
    /\ q' = Append(q, Msg("write", NoPage, 0, 0))
    /\ fresh' = TRUE
    /\ waits' = 0
    /\ UNCHANGED <<exists, leases, creating, pinned, idle, gen, pc, view, dropping>>

\* Modelling choice: 2 seconds without a write pass once the last write is done.
Quiet ==
    /\ fresh
    /\ \A i \in 1..Len(q) : q[i].k # "write"
    /\ fresh' = FALSE
    /\ UNCHANGED <<exists, leases, creating, pinned, idle, q, gen, pc, view, dropping, writes, waits>>

\* The answers to the askers Ps of view v, now made: those still there take a
\* lease; a gone asker takes one only with the rule "untaken" off.
Answered(Ps, v) ==
    LET took == {p \in Ps : pc[p] = "asking" \/ ~On("untaken")}
    IN /\ leases' = [leases EXCEPT ![v] = @ + Cardinality(took)]
       /\ pc' = [p \in Pages |-> IF p \in Ps
                                 THEN IF pc[p] = "asking" THEN "answered" ELSE "closed"
                                 ELSE pc[p]]
       /\ idle' = IF took # {} THEN Without(idle, {v})
                  ELSE IF leases[v] = 0 /\ ~InIdle(v) /\ v \notin pinned
                       THEN Append(idle, v) ELSE idle

\* Models: crates/holon-turso/src/turso.rs:handle_view_waiter
Acquire ==
    /\ ~Busy /\ q # <<>> /\ Head(q).k = "acquire"
    /\ LET p == Head(q).p
           v == Head(q).v
           ready == exists[v] \/ v \in pinned \/ Dep[v] = 0 \/ exists[Dep[v]]
       IN IF ready
          THEN /\ exists' = [exists EXCEPT ![v] = @ \/ v \notin pinned]
               /\ Answered({p}, v)
               /\ UNCHANGED <<creating, pinned>>
          ELSE /\ creating' = [creating EXCEPT ![v] = @ \cup {p}]
               /\ UNCHANGED <<exists, leases, pinned, idle, pc>>
    /\ q' = Tail(q)
    /\ UNCHANGED <<gen, view, dropping, fresh, writes, waits>>

\* Models: crates/holon-turso/src/turso.rs:mark_available (the parked CREATE
\* runs once the view it stands on is there).
Made(v) ==
    /\ ~Busy /\ creating[v] # {} /\ exists[Dep[v]]
    /\ exists' = [exists EXCEPT ![v] = TRUE]
    /\ Answered(creating[v], v)
    /\ creating' = [creating EXCEPT ![v] = {}]
    /\ UNCHANGED <<pinned, q, gen, view, dropping, fresh, writes, waits>>

\* Models: crates/holon-turso/src/turso.rs:handle_release_view_lease
Release ==
    /\ ~Busy /\ q # <<>> /\ Head(q).k = "release"
    /\ LET v == Head(q).v
           counts == (Head(q).g = gen[v] \/ ~On("epoch")) /\ leases[v] > 0
       IN /\ leases' = IF counts THEN [leases EXCEPT ![v] = @ - 1] ELSE leases
          /\ idle' = IF counts /\ leases[v] = 1 /\ v \notin pinned
                     THEN Append(idle, v) ELSE idle
    /\ q' = Tail(q)
    /\ UNCHANGED <<exists, creating, pinned, gen, pc, view, dropping, fresh, writes, waits>>

Write ==
    /\ ~Busy /\ q # <<>> /\ Head(q).k = "write"
    /\ q' = Tail(q)
    /\ UNCHANGED <<exists, leases, creating, pinned, idle, gen, pc, view, dropping, fresh, writes, waits>>

\* The views the drop may pick.
Candidates ==
    IF On("leases") THEN IdleNow
    ELSE {v \in Views : exists[v] /\ v \notin pinned /\ ~HasUser(v)}
Oldest(S) == CHOOSE v \in S : \E i \in 1..Len(idle) :
                 idle[i] = v /\ \A j \in 1..(i - 1) : idle[j] \notin S

\* Models: crates/holon-turso/src/turso.rs:reap_view (the actor picks the
\* oldest idle view when more than Keep are idle).
SweepStart ==
    /\ ~Busy /\ (~fresh \/ ~On("stop"))
    /\ Cardinality(Candidates) > Keep
    /\ IF On("leases") THEN dropping' = Oldest(Candidates)
       ELSE \E v \in Candidates : dropping' = v
    /\ UNCHANGED <<exists, leases, creating, pinned, idle, q, gen, pc, view, fresh, writes, waits>>

\* Models: crates/holon-turso/src/turso.rs:reap_view (the DROP of the view and
\* of every view that stands on it).
SweepEnd ==
    /\ Busy
    /\ LET gone == {dropping} \cup StandsOn(dropping) IN
       /\ exists' = [w \in Views |-> exists[w] /\ w \notin gone]
       /\ leases' = [w \in Views |-> IF w \in gone THEN 0 ELSE leases[w]]
       /\ idle' = Without(idle, gone)
    /\ dropping' = None
    /\ waits' = IF \E i \in 1..Len(q) : q[i].k = "write" THEN waits + 1 ELSE waits
    /\ UNCHANGED <<creating, pinned, q, gen, pc, view, fresh, writes>>

\* Models: crates/holon-turso/src/turso.rs:handle_rebuild_watch_view (the reset
\* takes each view in a step of its own; the engine refuses one that another
\* view stands on).
\* Modelling choice: a view that is made again in the same step is no step here.
\* This one drops: nobody listens, or the CREATE fails. Its pages ask again, and
\* their old leases come back with the old epoch.
\* Modelling choice: MaxGen bounds the views that are dropped between two starts.
Reset(v) ==
    /\ ~Busy /\ exists[v] /\ StandsOn(v) = {} /\ Cardinality({w \in Views : gen[w] > 0}) < MaxGen
    /\ LET held == {p \in Pages : pc[p] \in {"answered", "open"} /\ view[p] = v}
       IN /\ q' = q \o Releases(held)
          /\ pc' = [p \in Pages |-> IF p \in held THEN "closed" ELSE pc[p]]
          /\ view' = [p \in Pages |-> IF p \in held THEN None ELSE view[p]]
    /\ exists' = [exists EXCEPT ![v] = FALSE]
    /\ leases' = [leases EXCEPT ![v] = 0]
    /\ pinned' = IF On("forget") THEN pinned \ {v} ELSE pinned
    /\ idle' = Without(idle, {v})
    /\ gen' = [gen EXCEPT ![v] = @ + 1]
    /\ UNCHANGED <<creating, dropping, fresh, writes, waits>>

\* Models: crates/holon-turso/src/turso.rs:TursoBackend::new (a start after
\* a quit or a kill: the file stays, a drop in flight did not happen, the
\* preload is made and pinned, the other views are idle).
Restart ==
    /\ exists' = [v \in Views |-> exists[v] \/ v \in Preload]
    /\ pinned' = Preload
    /\ idle' = Sorted({v \in Views : exists[v] /\ v \notin Preload})
    /\ leases' = [v \in Views |-> 0]
    /\ creating' = [v \in Views |-> {}]
    /\ q' = <<>>
    /\ gen' = [v \in Views |-> 0]
    /\ pc' = [p \in Pages |-> "closed"]
    /\ view' = [p \in Pages |-> None]
    /\ dropping' = None
    /\ fresh' = FALSE
    /\ waits' = 0
    /\ UNCHANGED writes

Page(p) == Ask(p) \/ Leave(p) \/ Take(p) \/ Close(p)
Actor == Acquire \/ Release \/ Write \/ (\E v \in Views : Made(v)) \/ SweepStart \/ SweepEnd

Next == (\E p \in Pages : Page(p)) \/ Actor \/ Key \/ Quiet \/ (\E v \in Views : Reset(v)) \/ Restart

\* Strong fairness of SweepEnd assumes that Holon is not killed inside every
\* single drop. A drop that itself ends Holon at each start is not covered.
Spec == Init /\ [][Next]_vars /\ WF_vars(Actor) /\ SF_vars(SweepEnd) /\ WF_vars(Quiet)

Holders(v) == Cardinality({p \in Pages : pc[p] \in {"answered", "open"} /\ view[p] = v})
Pending(v) == Cardinality({i \in 1..Len(q) : q[i].k = "release" /\ q[i].v = v /\ q[i].g = gen[v]})

\* An open page never loses its view.
OpenHasView == \A p \in Pages : pc[p] \in {"answered", "open"} => exists[view[p]]
\* No lease stays without a holder or a release on its way.
NoLeak == \A v \in Views : leases[v] <= Holders(v) + Pending(v)
\* No holder is without its lease.
NoUnderCount == \A v \in Views : leases[v] >= Holders(v) + Pending(v)
\* A write waits for at most one drop.
OneDropPerWrite == waits <= 1
\* At rest, at most Keep views are idle beside the ones in use and the preload.
AtRestFew == <>[](~fresh /\ q = <<>> /\ \A p \in Pages : pc[p] \in {"closed", "open"})
                 => <>[](Cardinality(IdleNow) <= Keep)

\* Witnesses: each must be violated, so that the properties above are not empty.
NeverDropBesideOpen == ~(Busy /\ \E p \in Pages : pc[p] = "open")
NeverUntaken == ~\E p \in Pages : pc[p] = "gone"
NeverOldRelease == ~\E i \in 1..Len(q) : q[i].k = "release" /\ q[i].g < gen[q[i].v]
NeverWaitForBase == \A v \in Views : creating[v] = {}
NeverWriteWaits == waits = 0
\* A reset dropped the preload, and the first page that asks makes it again.
NeverPreloadMade == [][~(Acquire /\ \E v \in Preload : ~exists[v] /\ exists'[v])]_vars
\* Needs Keep > 0: the last page of a view goes, and the clean-up leaves the view.
NeverKeptIdle == [][~(Release /\ idle' # idle /\ Cardinality(IdleNow') \in 1..Keep)]_vars
=============================================================================
