--------------------------- MODULE ShareStopWorkers ---------------------------
(***************************************************************************)
(* One share across restarts in one process: the share's debounced worker  *)
(* of each session, the stop of a session, a snapshot corrupted while the  *)
(* app is down, and the next boot's load, which quarantines a snapshot it  *)
(* cannot read and refuses edits under the mount.                          *)
(*                                                                         *)
(* The worker stands for the save worker: it writes the snapshot from its  *)
(* session's in-memory document after a debounce. The stop cancels and     *)
(* joins the sync worker without a flush, as its work dials peers.         *)
(* Two more writers belong to a session: a boot's kick-sync, which saves   *)
(* the snapshot before each try, and the advertiser, whose admissions      *)
(* write the roster sidecar and which holds the share's port.              *)
(*                                                                         *)
(* Design selects what a session stop does with the share's worker:        *)
(*   "today" - nothing; the worker lives on after the stop                 *)
(*   "abort" - the worker is aborted: a pending commit is dropped and a    *)
(*             write already running still lands, after the stop returned  *)
(*   "fixed" - the stop flushes a pending commit, then joins the worker    *)
(* "abort" and "fixed" also abort and join the kick-sync and close the     *)
(* advertiser; "today" leaves both running.                                *)
(*                                                                         *)
(* A session's backend can still dial a peer after its stop. DialAfterStop *)
(* selects what such a dial does:                                          *)
(*   "binds" - it binds the device endpoint, which holds the port until    *)
(*             the dial ends                                               *)
(*   "fails" - it fails and binds nothing                                  *)
(***************************************************************************)
EXTENDS Naturals

CONSTANTS Design, DialAfterStop, MaxBoots, MaxEdits

ASSUME /\ Design \in {"today", "abort", "fixed"}
       /\ DialAfterStop \in {"binds", "fails"}
       /\ MaxBoots \in Nat
       /\ MaxEdits \in Nat

Sessions == 0..MaxBoots

VARIABLES
    cur,         \* the current session; session 0 made the share live
    running,     \* the current session runs; FALSE between a stop and a boot
    loaded,      \* the current session loaded the share's document
    dver,        \* dver[s]: the version of session s's in-memory document
    wstate,      \* wstate[s]: "none", "idle", "pending" or "writing"
    wver,        \* wver[s]: the version session s's running write publishes
    file,        \* the snapshot on disk: "valid", "corrupt" or "absent"
    fver,        \* the version a valid snapshot holds
    corrupted,   \* the snapshot was corrupted while the app was down
    quarantined, \* a load moved the unreadable snapshot aside
    late,        \* a worker wrote the snapshot after its session stopped
    behind,      \* a stop returned while the snapshot lagged an accepted edit
    kick,        \* kick[s]: session s's kick-sync still has tries left
    klate,       \* a kick-sync saved the snapshot after its session stopped
    kwrote,      \* a kick-sync saved the snapshot
    adv,         \* adv[s]: session s's advertiser is open and holds the port
    alate,       \* an admission wrote the roster sidecar after its session stopped
    admitted,    \* an admission wrote the roster sidecar
    ephemeral,   \* a boot found the share's port taken
    dialport,    \* dialport[s]: a dial of stopped session s holds the port
    dialedlate   \* a session dialed after its stop

vars == <<cur, running, loaded, dver, wstate, wver, file, fver, corrupted,
          quarantined, late, behind, kick, klate, kwrote, adv, alate, admitted,
          ephemeral, dialport, dialedlate>>

others == <<kick, klate, kwrote, adv, alate, admitted, ephemeral, dialport, dialedlate>>

Init ==
    /\ cur = 0
    /\ running = TRUE
    /\ loaded = TRUE
    /\ dver = [s \in Sessions |-> 0]
    /\ wstate = [s \in Sessions |-> IF s = 0 THEN "idle" ELSE "none"]
    /\ wver = [s \in Sessions |-> 0]
    /\ file = "valid"
    /\ fver = 0
    /\ corrupted = FALSE
    /\ quarantined = FALSE
    /\ late = FALSE
    /\ behind = FALSE
    /\ kick = [s \in Sessions |-> FALSE]
    /\ klate = FALSE
    /\ kwrote = FALSE
    /\ adv = [s \in Sessions |-> s = 0]
    /\ alate = FALSE
    /\ admitted = FALSE
    /\ ephemeral = FALSE
    /\ dialport = [s \in Sessions |-> FALSE]
    /\ dialedlate = FALSE

\* Models: crates/holon-loro/src/debounced_commit_worker.rs:spawn (a commit
\* of the shared document arms the worker's debounce).
\* Modelling choice: an edit waits while its worker writes; a commit during a
\* write re-arms the worker, which adds nothing a second edit does not.
Edit ==
    /\ running
    /\ loaded
    /\ dver[cur] < MaxEdits
    /\ wstate[cur] \in {"idle", "pending"}
    /\ dver' = [dver EXCEPT ![cur] = @ + 1]
    /\ wstate' = [wstate EXCEPT ![cur] = "pending"]
    /\ UNCHANGED <<cur, running, loaded, wver, file, fver, corrupted, quarantined,
                   late, behind>>
    /\ UNCHANGED others

\* Models: crates/holon-loro/src/debounced_commit_worker.rs:spawn (the
\* debounce ends and the work call starts; it reads the document now).
SaveStart(s) ==
    /\ wstate[s] = "pending"
    /\ wstate' = [wstate EXCEPT ![s] = "writing"]
    /\ wver' = [wver EXCEPT ![s] = dver[s]]
    /\ UNCHANGED <<cur, running, loaded, dver, file, fver, corrupted, quarantined,
                   late, behind>>
    /\ UNCHANGED others

\* Models: crates/holon-loro/src/loro_share_backend.rs:spawn_save_worker and
\* crates/holon-loro/src/loro_share_backend.rs:sync_with_peers (the snapshot
\* save of the save worker and the sync worker's save-before-push).
SaveEnd(s) ==
    /\ wstate[s] = "writing"
    /\ wstate' = [wstate EXCEPT ![s] = "idle"]
    /\ file' = "valid"
    /\ fver' = wver[s]
    /\ late' = (late \/ s # cur \/ ~running)
    /\ UNCHANGED <<cur, running, loaded, dver, wver, corrupted, quarantined, behind>>
    /\ UNCHANGED others

\* Models: crates/holon-loro/src/loro_share_backend.rs:start_share_network
\* (the kick-sync's save-before-push of each try).
\* Modelling choice: a try's save is atomic; it runs without an await.
KickSave(s) ==
    /\ kick[s]
    /\ kick' \in [Sessions -> BOOLEAN] /\ \A t \in Sessions \ {s} : kick'[t] = kick[t]
    /\ file' = "valid"
    /\ fver' = dver[s]
    /\ klate' = (klate \/ s # cur \/ ~running)
    /\ kwrote' = TRUE
    /\ UNCHANGED <<cur, running, loaded, dver, wstate, wver, corrupted, quarantined,
                   late, behind, adv, alate, admitted, ephemeral, dialport, dialedlate>>

\* Models: crates/holon-loro/src/loro_share_backend.rs:peer_connected_callback
\* (an admission persists the roster sidecar).
Admit(s) ==
    /\ adv[s]
    /\ alate' = (alate \/ s # cur \/ ~running)
    /\ admitted' = TRUE
    /\ UNCHANGED <<cur, running, loaded, dver, wstate, wver, file, fver, corrupted,
                   quarantined, late, behind, kick, klate, kwrote, adv, ephemeral,
                   dialport, dialedlate>>

\* Models: crates/holon-app/src/session.rs:stop_session (with
\* crates/holon-loro/src/loro_share_backend.rs:stop_workers).
Stop ==
    /\ running
    /\ running' = FALSE
    /\ CASE Design = "today" ->
              /\ UNCHANGED <<wstate, file, fver>>
              /\ behind' = (behind \/ (loaded /\ fver < dver[cur]))
         [] Design = "abort" ->
              /\ wstate' = [wstate EXCEPT ![cur] = IF @ = "writing" THEN "writing" ELSE "none"]
              /\ UNCHANGED <<file, fver>>
              /\ behind' = (behind \/ (loaded /\ fver < dver[cur]))
         [] Design = "fixed" ->
              /\ wstate' = [wstate EXCEPT ![cur] = "none"]
              /\ IF wstate[cur] \in {"pending", "writing"}
                   THEN /\ file' = "valid"
                        /\ fver' = dver[cur]
                   ELSE UNCHANGED <<file, fver>>
              /\ behind' = behind
    /\ IF Design = "today"
         THEN UNCHANGED <<kick, adv>>
         ELSE /\ kick' = [kick EXCEPT ![cur] = FALSE]
              /\ adv' = [adv EXCEPT ![cur] = FALSE]
    /\ UNCHANGED <<cur, loaded, dver, wver, corrupted, quarantined, late>>
    /\ UNCHANGED <<klate, kwrote, alate, admitted, ephemeral, dialport, dialedlate>>

\* Models: crates/holon-loro/src/iroh_advertiser.rs:with_bound (a dial while
\* the device endpoint is stopped).
\* Modelling choice: only a dial after the stop is modelled. In the running
\* session a dial of a served share uses the endpoint that serves it, and a
\* dial of a share that is not served binds the endpoint if nothing did.
\* device_endpoint_pbt.rs draws the stop beside both.
LateDial(s) ==
    /\ s <= cur
    /\ s # cur \/ ~running
    /\ ~dialport[s]
    /\ dialedlate' = TRUE
    /\ dialport' = IF DialAfterStop = "binds"
                     THEN [dialport EXCEPT ![s] = TRUE]
                     ELSE dialport
    /\ UNCHANGED <<cur, running, loaded, dver, wstate, wver, file, fver, corrupted,
                   quarantined, late, behind>>
    /\ UNCHANGED <<kick, klate, kwrote, adv, alate, admitted, ephemeral>>

\* Models: crates/holon-loro/src/iroh_advertiser.rs:dial (the last dial of an
\* unserved share ends and closes the endpoint).
DialEnd(s) ==
    /\ dialport[s]
    /\ dialport' = [dialport EXCEPT ![s] = FALSE]
    /\ UNCHANGED <<cur, running, loaded, dver, wstate, wver, file, fver, corrupted,
                   quarantined, late, behind>>
    /\ UNCHANGED <<kick, klate, kwrote, adv, alate, admitted, ephemeral, dialedlate>>

\* Modelling choice: the environment corrupts the snapshot once while the app
\* is down, as a torn or foreign file would (the boot property's fail_load).
Corrupt ==
    /\ ~running
    /\ ~corrupted
    /\ file = "valid"
    /\ file' = "corrupt"
    /\ corrupted' = TRUE
    /\ UNCHANGED <<cur, running, loaded, dver, wstate, wver, fver, quarantined,
                   late, behind>>
    /\ UNCHANGED others

\* Models: crates/holon-loro/src/loro_share_backend.rs:rehydrate_shared_trees
\* and crates/holon-loro/src/shared_snapshot_store.rs:load (a snapshot that
\* does not decode is quarantined; the share is marked failed and edits under
\* its mount are refused).
Boot ==
    /\ ~running
    /\ cur < MaxBoots
    /\ cur' = cur + 1
    /\ running' = TRUE
    /\ IF file = "valid"
         THEN /\ loaded' = TRUE
              /\ dver' = [dver EXCEPT ![cur + 1] = fver]
              /\ wstate' = [wstate EXCEPT ![cur + 1] = "idle"]
              /\ kick' = [kick EXCEPT ![cur + 1] = TRUE]
              /\ adv' = [adv EXCEPT ![cur + 1] = TRUE]
              /\ ephemeral' = (ephemeral \/ \E s \in Sessions : adv[s] \/ dialport[s])
              /\ UNCHANGED <<file, quarantined>>
         ELSE /\ loaded' = FALSE
              /\ UNCHANGED <<dver, wstate, kick, adv, ephemeral>>
              /\ IF file = "corrupt"
                   THEN /\ file' = "absent"
                        /\ quarantined' = TRUE
                   ELSE UNCHANGED <<file, quarantined>>
    /\ UNCHANGED <<wver, fver, corrupted, late, behind, klate, kwrote, alate, admitted,
                   dialport, dialedlate>>

Next ==
    \/ Edit
    \/ \E s \in Sessions : SaveStart(s) \/ SaveEnd(s) \/ KickSave(s) \/ Admit(s)
    \/ \E s \in Sessions : LateDial(s) \/ DialEnd(s)
    \/ Stop
    \/ Corrupt
    \/ Boot

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ cur \in Sessions
    /\ wstate \in [Sessions -> {"none", "idle", "pending", "writing"}]
    /\ file \in {"valid", "corrupt", "absent"}
    /\ kick \in [Sessions -> BOOLEAN]
    /\ adv \in [Sessions -> BOOLEAN]
    /\ dialport \in [Sessions -> BOOLEAN]

\* No writer of a stopped session writes: neither its workers, nor its
\* kick-sync, nor its advertiser's admissions.
NoWriteAfterStop == ~late /\ ~klate /\ ~alate
NoWorkerWriteAfterStop == ~late
NoKickWriteAfterStop == ~klate
NoSidecarWriteAfterStop == ~alate

\* A boot binds the share's port: no stopped session's advertiser or dial
\* holds it.
PortFreeAtBoot == ~ephemeral

\* A quarantined snapshot stays quarantined: only a successful load (of a
\* snapshot this process cannot write any more) would end it.
QuarantineHolds == quarantined => file # "valid"

\* A boot after the corruption never loads the share, so it refuses edits
\* under the mount, as the boot decided.
CorruptNeverLoads == (corrupted /\ running) => ~loaded

\* A stop returns only when every accepted edit is in the snapshot.
NoAcceptedEditLostAtStop == ~behind

\* Witnesses: each must be violated, so the property above it is not vacuous.
NeverQuarantined == ~quarantined
NeverCorruptBoot == ~(corrupted /\ running)
NeverStoppedAfterEdit == ~(~running /\ dver[cur] > 0)
NeverWriteAfterEdit == ~(fver > 0)
NeverKickWrite == ~kwrote
NeverAdmitted == ~admitted
NeverRebooted == ~(cur > 0 /\ loaded)
NeverDialAfterStop == ~dialedlate
===============================================================================
