------------------------- MODULE IntegrationSupervisor -------------------------
(***************************************************************************)
(* The integration supervisor as a Petri subnet: one colored instance per  *)
(* connection c (Architecture/Integrations.md, "The integration supervisor *)
(* as a Petri subnet"). The places of c are the five places of the design  *)
(* that carry a generation: Sidecar, Resolved, Connection, List and Live;  *)
(* the world is the sidecar file, the enablement switch, the               *)
(* server and its demand for a grant. The dispatcher calls operations of   *)
(* c; the status view is derived from the marking.                         *)
(*                                                                         *)
(* Dispatch selects the dispatcher:                                        *)
(*   "marking" - the design: an operation of c fires only while the        *)
(*               connection of c is ready in the current generation; a     *)
(*               refusal names the place and its state                     *)
(*   "ignores" - the red proof: the dispatcher routes every call and       *)
(*               ignores the marking (today's append-only catalog)         *)
(* Lower selects how the status view follows the marking:                  *)
(*   "commit"  - the design: the view is derived in the commit of each     *)
(*               firing                                                    *)
(*   "async"   - a teeth twin: a separate write updates the view later     *)
(*               (today's hand-written record_status)                      *)
(* Retract selects what ends a generation:                                 *)
(*   "all"      - the design: reload and switch_off consume every token    *)
(*                of c, Live[c] included                                   *)
(*   "keeplive" - a teeth twin: they leave Live[c]                         *)
(* The generation of c is a counter (Generation[c]) that reload and        *)
(* switch_off advance; the sidecar token carries the source version that   *)
(* load read, and reload compares the source with that version.            *)
(* MaxVer bounds the sidecar file's versions; MaxEnv bounds the moves of   *)
(* the world after the initial state, and so the generations. The          *)
(* two-connection configs check safety up to symmetry; the one-connection  *)
(* config also checks liveness.                                            *)
(***************************************************************************)
EXTENDS Naturals, TLC

CONSTANTS Conns, MaxVer, MaxEnv, Dispatch, Lower, Retract

ASSUME /\ MaxVer \in Nat /\ MaxVer >= 1
       /\ MaxEnv \in Nat
       /\ Dispatch \in {"marking", "ignores"}
       /\ Lower \in {"commit", "async"}
       /\ Retract \in {"all", "keeplive"}

VARIABLES
    enabled,    \* Enabled[c]: the enablement store says on (read-only place)
    srcVer,     \* SidecarSource[c]: version of the sidecar file, 0 = none (watched source)
    srcOk,      \* that version declares a usable connection
    reachable,  \* the server of c answers a handshake
    authNeeded, \* the server of c demands a grant
    sidecar,    \* sidecar aspect of c: "none", "declared", "valid", "failed"
    gen,        \* Generation[c]: the generation counter of c, which no transition consumes
    sgen,       \* the generation of the sidecar token
    sver,       \* the version field of the sidecar token: the source version load read
    conn,       \* connection aspect of c: "empty", "connecting", "connected", "needsauth",
                \*   "ready", "ended", "failed"
    cgen,       \* the sidecar generation the connection token belongs to
    inflight,   \* the Running tokens of connect for c: <<generation, ended>> pairs, where
                \*   ended (a ghost) says that reload or switch_off ended that generation
    resolved,   \* Resolved[c]: the generation of the resolved config, 0 = empty, TwoTokens = two tokens
    list,       \* List[c]: "none" or "served"
    live,       \* Live[c]: the generation whose effects register installed, 0 = none
    call,       \* dispatcher view of c: Idle, InFlight, or the refusal <<"refused", place, state>>
    status,     \* the status view of c (integration_state.status and the attribution registry)
    envUsed     \* moves of the world so far

net == <<gen, sidecar, sgen, sver, conn, cgen, inflight, resolved, list, live>>
world == <<enabled, srcVer, srcOk, reachable, authNeeded, envUsed>>
vars == <<world, net, call, status>>

SidecarStates == {"none", "declared", "valid", "failed"}
ConnStates == {"empty", "connecting", "connected", "needsauth", "ready", "ended", "failed"}
Statuses == {"Disabled", "Pending", "Connecting", "NeedsAuth", "Ready", "Unavailable"}
Versions == 0..MaxVer
Gens == 0..MaxEnv + 1
TwoTokens == MaxEnv + 2
Idle == <<"idle", "", "">>
InFlight == <<"inflight", "", "">>
Refusals == {<<"refused", "enabled", "off">>}
            \cup ({"refused"} \X {"sidecar"} \X SidecarStates)
            \cup ({"refused"} \X {"connection"} \X ConnStates)

(* The derived status of c: a pure function of the marking. *)
Derive(c) ==
    IF ~enabled[c] THEN "Disabled"
    ELSE IF sidecar[c] = "failed" THEN "Unavailable"
    ELSE IF sidecar[c] # "valid" THEN "Pending"
    ELSE CASE conn[c] \in {"empty", "connecting", "connected"} -> "Connecting"
           [] conn[c] = "needsauth" -> "NeedsAuth"
           [] conn[c] = "ready" -> "Ready"
           [] conn[c] \in {"ended", "failed"} -> "Unavailable"

DerivedView == [c \in Conns |-> Derive(c)]

(* The why-not of a refused call: the first place of c that is not ready. *)
Why(c) ==
    IF ~enabled[c] THEN <<"refused", "enabled", "off">>
    ELSE IF sidecar[c] # "valid" THEN <<"refused", "sidecar", sidecar[c]>>
    ELSE <<"refused", "connection", conn[c]>>

(* The connections are interchangeable: the safety configs check up to permutation. *)
Sym == Permutations(Conns)

Ready(c) == conn[c] = "ready" /\ cgen[c] = sgen[c] /\ sidecar[c] = "valid"

TypeOK ==
    /\ enabled \in [Conns -> BOOLEAN]
    /\ srcVer \in [Conns -> Versions]
    /\ srcOk \in [Conns -> BOOLEAN]
    /\ reachable \in [Conns -> BOOLEAN]
    /\ authNeeded \in [Conns -> BOOLEAN]
    /\ sidecar \in [Conns -> SidecarStates]
    /\ gen \in [Conns -> 1..MaxEnv + 1]
    /\ sgen \in [Conns -> Gens]
    /\ sver \in [Conns -> Versions]
    /\ conn \in [Conns -> ConnStates]
    /\ cgen \in [Conns -> Gens]
    /\ inflight \in [Conns -> SUBSET (Gens \X BOOLEAN)]
    /\ resolved \in [Conns -> 0..TwoTokens]
    /\ list \in [Conns -> {"none", "served"}]
    /\ live \in [Conns -> Gens]
    /\ \A c \in Conns : call[c] \in {Idle, InFlight} \cup Refusals
    /\ status \in [Conns -> Statuses]
    /\ envUsed \in 0..MaxEnv

Init ==
    /\ enabled \in [Conns -> BOOLEAN]
    /\ srcVer \in [Conns -> {0, 1}]
    /\ srcOk \in [Conns -> BOOLEAN]
    /\ reachable \in [Conns -> BOOLEAN]
    /\ authNeeded \in [Conns -> BOOLEAN]
    /\ sidecar = [c \in Conns |-> "none"]
    /\ gen = [c \in Conns |-> 1]
    /\ sgen = [c \in Conns |-> 0]
    /\ sver = [c \in Conns |-> 0]
    /\ conn = [c \in Conns |-> "empty"]
    /\ cgen = [c \in Conns |-> 0]
    /\ inflight = [c \in Conns |-> {}]
    /\ resolved = [c \in Conns |-> 0]
    /\ list = [c \in Conns |-> "none"]
    /\ live = [c \in Conns |-> 0]
    /\ call = [c \in Conns |-> Idle]
    /\ envUsed = 0
    /\ status = DerivedView

(* Every net firing commits the derived view with it, unless the teeth twin *)
(* leaves the view to the separate Lowering step.                          *)
Commit == IF Lower = "commit" THEN status' = DerivedView' ELSE UNCHANGED status

----------------------------------------------------------------------------
(* The world. Modelling choice: no fairness; each move is bounded by MaxEnv. *)

EnvStep == envUsed < MaxEnv /\ envUsed' = envUsed + 1

EditFile(c) ==
    /\ EnvStep
    /\ srcVer[c] < MaxVer
    /\ srcVer' = [srcVer EXCEPT ![c] = @ + 1]
    /\ srcOk' \in [Conns -> BOOLEAN] /\ \A d \in Conns \ {c} : srcOk'[d] = srcOk[d]
    /\ UNCHANGED <<enabled, reachable, authNeeded, net, call>>
    /\ Commit

Switch(c) ==
    /\ EnvStep
    /\ enabled' = [enabled EXCEPT ![c] = ~@]
    /\ UNCHANGED <<srcVer, srcOk, reachable, authNeeded, net, call>>
    /\ Commit

Outage(c) ==
    /\ EnvStep
    /\ reachable' = [reachable EXCEPT ![c] = ~@]
    /\ UNCHANGED <<enabled, srcVer, srcOk, authNeeded, net, call>>
    /\ UNCHANGED status

Revoke(c) ==
    /\ EnvStep
    /\ ~authNeeded[c]
    /\ authNeeded' = [authNeeded EXCEPT ![c] = TRUE]
    /\ UNCHANGED <<enabled, srcVer, srcOk, reachable, net, call, status>>

----------------------------------------------------------------------------
(* The net of instance c. Modelling choice: each action is one transition  *)
(* of the design; the effect's world is read where the design reads it.    *)

(* load: reads SidecarSource[c], Enabled[c] and Generation[c]; produces    *)
(* the sidecar token of the current generation with the source's version.  *)
Load(c) ==
    /\ enabled[c] /\ srcVer[c] > 0 /\ sidecar[c] = "none"
    /\ sidecar' = [sidecar EXCEPT ![c] = "declared"]
    /\ sgen' = [sgen EXCEPT ![c] = gen[c]]
    /\ sver' = [sver EXCEPT ![c] = srcVer[c]]
    /\ UNCHANGED <<world, gen, conn, cgen, inflight, resolved, list, live, call>>
    /\ Commit

(* validate: consumes the declared token; failure port: Failed(cause).     *)
Validate(c) ==
    /\ sidecar[c] = "declared"
    /\ sidecar' = [sidecar EXCEPT ![c] = IF srcOk[c] THEN "valid" ELSE "failed"]
    /\ UNCHANGED <<world, gen, sgen, sver, conn, cgen, inflight, resolved, list, live, call>>
    /\ Commit

(* Ends the generation of c: advances Generation[c] and consumes the token *)
(* of c on every place that carries a generation; the teardown retracts   *)
(* what Live[c] installed. A running effect stays; its result is stale.   *)
ClearAll(c) ==
    /\ gen' = [gen EXCEPT ![c] = @ + 1]
    /\ inflight' = [inflight EXCEPT ![c] = {<<r[1], TRUE>> : r \in @}]
    /\ sidecar' = [sidecar EXCEPT ![c] = "none"]
    /\ resolved' = [resolved EXCEPT ![c] = 0]
    /\ conn' = [conn EXCEPT ![c] = "empty"]
    /\ list' = [list EXCEPT ![c] = "none"]
    /\ live' = IF Retract = "all" THEN [live EXCEPT ![c] = 0] ELSE live

Occupied(c) ==
    sidecar[c] # "none" \/ resolved[c] # 0 \/ conn[c] # "empty" \/ list[c] # "none" \/ live[c] # 0

(* reload: reads a source version other than the version of the sidecar   *)
(* token and ends the generation, Failed tokens included.                  *)
Reload(c) ==
    /\ srcVer[c] # sver[c] /\ sidecar[c] # "none"
    /\ ClearAll(c)
    /\ UNCHANGED <<world, sgen, sver, cgen, call>>
    /\ Commit

(* switch_off: reads Enabled[c] off; consumes every token of c, in any     *)
(* state of the connection.                                                *)
Stop(c) ==
    /\ ~enabled[c] /\ Occupied(c)
    /\ ClearAll(c)
    /\ sgen' = [sgen EXCEPT ![c] = 0]
    /\ UNCHANGED <<world, sver, cgen, call>>
    /\ Commit

(* resolve: reads the valid sidecar and Enabled[c]; produces Resolved[c].  *)
(* Modelling choice: resolve does not fail (Failed(Unconfigured) behaves   *)
(* like a failed connect for every property here). A second token on      *)
(* Resolved[c] is the value TwoTokens, which OneGenerationPerInstance      *)
(* refuses.                                                                *)
Resolve(c) ==
    /\ enabled[c] /\ sidecar[c] = "valid" /\ conn[c] = "empty" /\ resolved[c] = 0
    /\ resolved' = [resolved EXCEPT ![c] = IF @ = 0 THEN sgen[c] ELSE TwoTokens]
    /\ UNCHANGED <<world, gen, sidecar, sgen, sver, conn, cgen, inflight, list, live, call>>
    /\ Commit

(* connect: consumes Resolved[c]; reads the valid sidecar of the same     *)
(* generation; starts the effect. A Running token of an older generation  *)
(* does not block it.                                                      *)
Connect(c) ==
    /\ sidecar[c] = "valid" /\ conn[c] = "empty"
    /\ resolved[c] # 0 /\ resolved[c] = sgen[c]
    /\ resolved' = [resolved EXCEPT ![c] = 0]
    /\ conn' = [conn EXCEPT ![c] = "connecting"]
    /\ cgen' = [cgen EXCEPT ![c] = sgen[c]]
    /\ inflight' = [inflight EXCEPT ![c] = @ \cup {<<sgen[c], FALSE>>}]
    /\ UNCHANGED <<world, gen, sidecar, sgen, sver, list, live, call>>
    /\ Commit

(* The connect effect's result. A result of an older generation is stale   *)
(* and dropped (stale-record rule). Failure port: Failed(cause).           *)
ConnectResult(c) ==
    \E r \in inflight[c] :
        /\ inflight' = [inflight EXCEPT ![c] = @ \ {r}]
        /\ IF conn[c] = "connecting" /\ cgen[c] = r[1] /\ sgen[c] = r[1]
             THEN conn' = [conn EXCEPT ![c] =
                             IF ~reachable[c] THEN "failed"
                             ELSE IF authNeeded[c] THEN "needsauth"
                             ELSE "connected"]
             ELSE UNCHANGED conn
        /\ UNCHANGED <<world, gen, sidecar, sgen, sver, cgen, resolved, list, live, call>>
    /\ Commit

(* register: reads the connected session; installs types, tables and the  *)
(* catalog entry of c (Live[c]) and the remote list (List[c]), then marks *)
(* the connection ready. Modelling choice: List[c] is served; a failed    *)
(* list changes no property here.                                          *)
Register(c) ==
    /\ conn[c] = "connected" /\ cgen[c] = sgen[c]
    /\ conn' = [conn EXCEPT ![c] = "ready"]
    /\ live' = [live EXCEPT ![c] = cgen[c]]
    /\ list' = [list EXCEPT ![c] = "served"]
    /\ UNCHANGED <<world, gen, sidecar, sgen, sver, cgen, inflight, resolved, call>>
    /\ Commit

(* end: an external transition fired by the transport's bound; consumes   *)
(* the ready connection, Live[c] and List[c].                              *)
End(c) ==
    /\ conn[c] = "ready"
    /\ conn' = [conn EXCEPT ![c] = "ended"]
    /\ live' = [live EXCEPT ![c] = 0]
    /\ list' = [list EXCEPT ![c] = "none"]
    /\ UNCHANGED <<world, gen, sidecar, sgen, sver, cgen, inflight, resolved, call>>
    /\ Commit

(* reconnect: a manual remedy that consumes an ended or failed token.      *)
Reconnect(c) ==
    /\ conn[c] \in {"ended", "failed"}
    /\ conn' = [conn EXCEPT ![c] = "empty"]
    /\ UNCHANGED <<world, gen, sidecar, sgen, sver, cgen, inflight, resolved, list, live, call>>
    /\ Commit

(* authenticate: a manual transition answered by the grant; consumes the   *)
(* needs-auth token, after which connect fires again.                      *)
Authenticate(c) ==
    /\ conn[c] = "needsauth"
    /\ authNeeded' = [authNeeded EXCEPT ![c] = FALSE]
    /\ conn' = [conn EXCEPT ![c] = "empty"]
    /\ UNCHANGED <<enabled, srcVer, srcOk, reachable, envUsed, gen, sidecar, sgen, sver, cgen, inflight, resolved, list, live, call>>
    /\ Commit

(* The teeth twin's separate status write. *)
Lowering(c) ==
    /\ Lower = "async"
    /\ status[c] # Derive(c)
    /\ status' = [status EXCEPT ![c] = Derive(c)]
    /\ UNCHANGED <<world, net, call>>

----------------------------------------------------------------------------
(* The dispatcher. Modelling choice: one call per connection at a time.    *)

CallOp(c) ==
    /\ call[c] # InFlight
    /\ IF Dispatch = "ignores" \/ Ready(c)
         THEN call' = [call EXCEPT ![c] = InFlight]
         ELSE call' = [call EXCEPT ![c] = Why(c)]
    /\ UNCHANGED <<world, net, status>>

(* The call returns; a connection that ended under it gives an error that  *)
(* names the marking.                                                      *)
Return(c) ==
    /\ call[c] = InFlight
    /\ call' = [call EXCEPT ![c] = IF Ready(c) THEN Idle ELSE Why(c)]
    /\ UNCHANGED <<world, net, status>>

Fire(c) == call[c] # InFlight /\ call'[c] = InFlight

----------------------------------------------------------------------------

NetStep(c) ==
    \/ Load(c) \/ Validate(c) \/ Reload(c) \/ Stop(c) \/ Resolve(c) \/ Connect(c)
    \/ ConnectResult(c) \/ Register(c)

Next ==
    \E c \in Conns :
        \/ EditFile(c) \/ Switch(c) \/ Outage(c) \/ Revoke(c)
        \/ NetStep(c) \/ End(c) \/ Reconnect(c) \/ Authenticate(c)
        \/ Lowering(c) \/ CallOp(c) \/ Return(c)

Fairness ==
    \A c \in Conns :
        /\ WF_vars(Load(c)) /\ WF_vars(Validate(c)) /\ WF_vars(Reload(c))
        /\ WF_vars(Stop(c)) /\ WF_vars(Resolve(c)) /\ WF_vars(Connect(c)) /\ WF_vars(ConnectResult(c))
        /\ WF_vars(Register(c)) /\ WF_vars(Lowering(c))

Spec == Init /\ [][Next]_vars /\ Fairness

----------------------------------------------------------------------------
(* Safety *)

(* An operation of c fires only while c is ready in the current generation. *)
OpOnlyWhenReady == [][\A c \in Conns : Fire(c) => Ready(c)]_vars

(* A refusal names the place of c that is not ready, and its state.        *)
RefusalNamesMarking ==
    [][\A c \in Conns :
        (call'[c] \in Refusals /\ call'[c] # call[c]) => call'[c] = Why(c)]_vars

(* A Failed token is replaced only by a transition that reads it.          *)
FailedReadBeforeReplaced ==
    [][\A c \in Conns :
        /\ (conn[c] = "failed" /\ conn'[c] # "failed")
              => (Reconnect(c) \/ Reload(c) \/ Stop(c))
        /\ (sidecar[c] = "failed" /\ sidecar'[c] # "failed")
              => (Reload(c) \/ Stop(c))]_vars

(* The derived status equals the marking in every state.                   *)
StatusDerived == status = DerivedView

(* A live connection token belongs to the current valid sidecar.           *)
LiveIsCurrent ==
    \A c \in Conns : conn[c] \in {"connected", "ready"} => cgen[c] = sgen[c] /\ sidecar[c] = "valid"

(* Two generations of one instance never hold tokens at the same time:     *)
(* Resolved[c], Live[c] and List[c] hold a token only beside the Sidecar  *)
(* and Connection tokens of the same generation.                           *)
OneGenerationPerInstance ==
    \A c \in Conns :
        /\ resolved[c] # 0 => (resolved[c] = sgen[c] /\ sidecar[c] = "valid" /\ conn[c] = "empty")
        /\ live[c] # 0 => (conn[c] = "ready" /\ live[c] = cgen[c] /\ live[c] = sgen[c])
        /\ list[c] # "none" => live[c] # 0

(* A Running connect of an ended generation never matches the current     *)
(* attempt, so the stale-record rule drops its result.                     *)
StaleResultsNeverMatch ==
    \A c \in Conns : \A r \in inflight[c] :
        r[2] => ~(conn[c] = "connecting" /\ cgen[c] = r[1] /\ sgen[c] = r[1])

(* The generations of the instances advance at most once per move of the  *)
(* world (a source edit or a switch): reload fires only on a source        *)
(* version other than the one the sidecar token carries, so no reload loop. *)
GenSum == LET S[T \in SUBSET Conns] ==
              IF T = {} THEN 0
              ELSE LET x == CHOOSE x \in T : TRUE IN gen[x] - 1 + S[T \ {x}]
          IN S[Conns]
GenerationPerWorldMove == GenSum <= envUsed

(* Liveness *)

Good(c) == enabled[c] /\ srcVer[c] > 0 /\ srcOk[c] /\ reachable[c] /\ ~authNeeded[c]

(* A valid sidecar with a reachable server eventually becomes ready.       *)
EventuallyReady == \A c \in Conns : [](Good(c)) => <>(conn[c] = "ready")

(* A switch-off that stays off empties every place of c for good, from    *)
(* every state of the connection.                                         *)
EventuallyCleared == \A c \in Conns : <>[](~enabled[c]) => <>[](~Occupied(c))

(* An edit of the sidecar file is eventually loaded, for every sequence of *)
(* edits, switches and reloads.                                             *)
EventuallyLoadsCurrent ==
    \A c \in Conns : <>[](enabled[c] /\ srcVer[c] > 0) => <>[](sidecar[c] # "none" /\ sver[c] = srcVer[c])

=============================================================================
