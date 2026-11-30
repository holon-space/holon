--------------------------- MODULE ShareBootWriteback ---------------------------
(***************************************************************************)
(* A boot over a store that holds one share mount: the org-writeback      *)
(* stream, its supervisor's restart budget, and the rehydration that loads *)
(* the mount's shared document.                                            *)
(*                                                                         *)
(* Design selects the boot order:                                          *)
(*   "today"   - the stream starts in phase 1, the rehydration runs in     *)
(*               post_ready; nothing orders the two                        *)
(*   "ordered" - the rehydration's outcome is an input of the stream's     *)
(*               start, and a mount whose document did not load is         *)
(*               disclosed and skipped, not read                           *)
(* Loads selects whether the shared document loads.                        *)
(***************************************************************************)
EXTENDS Naturals

CONSTANTS Design, Loads, MaxRestarts

ASSUME /\ Design \in {"today", "ordered"}
       /\ Loads \in BOOLEAN
       /\ MaxRestarts \in Nat

VARIABLES
    rehyd,      \* "pending", "loaded", "failed"
    wb,         \* "off", "seeding", "live", "gaveup"
    deaths,     \* stream deaths inside the supervisor's window
    disclosed   \* a loud error names the mount and its document

vars == <<rehyd, wb, deaths, disclosed>>

Init ==
    /\ rehyd = "pending"
    /\ wb = "off"
    /\ deaths = 0
    /\ disclosed = FALSE

\* Models: crates/holon-orgmode/src/di.rs:register_org_file_sync_core (the
\* `spawn_supervised("org-writeback", …)` call) and
\* crates/holon-app/src/turso_seams.rs:configure (`FileSyncStarted` resolved
\* in phase 1).
StartWriteback ==
    /\ wb = "off"
    /\ Design = "ordered" => rehyd # "pending"
    /\ wb' = "seeding"
    /\ UNCHANGED <<rehyd, deaths, disclosed>>

\* Models: crates/holon-loro-wiring/src/loro_module.rs:configure (the
\* `rehydrate_shared_trees` call) and
\* crates/holon-loro/src/loro_share_backend.rs:rehydrate_shared_trees.
\* Today it runs in crates/holon-app/src/wiring.rs:add_frontend (post_ready,
\* after the org scan), so always after the stream started.
Rehydrate ==
    /\ rehyd = "pending"
    /\ Design = "today" => wb # "off"
    /\ rehyd' = IF Loads THEN "loaded" ELSE "failed"
    /\ disclosed' = (Design = "ordered" /\ ~Loads)
    /\ UNCHANGED <<wb, deaths>>

\* Models: crates/holon-loro/src/block_cell_registry.rs:live_children ->
\* crates/holon-loro/src/loro_backend.rs:route_through_mount (refuses while
\* `get_shared_doc` gives None). The seeding `home_by` fold reads the mount's
\* children; a refusal kills the incarnation.
Seed ==
    /\ wb = "seeding"
    /\ IF rehyd = "loaded" \/ (Design = "ordered" /\ rehyd = "failed")
         THEN /\ wb' = "live"
              /\ UNCHANGED deaths
         ELSE /\ deaths' = deaths + 1
              \* Models: crates/holon-api/src/live_data/supervision.rs:run_supervised
              \* (MAX_RESTARTS_IN_WINDOW, no delay between restarts).
              /\ wb' = IF deaths + 1 > MaxRestarts THEN "gaveup" ELSE "seeding"
    /\ UNCHANGED <<rehyd, disclosed>>

Next == StartWriteback \/ Rehydrate \/ Seed

Spec ==
    /\ Init /\ [][Next]_vars
    /\ WF_vars(StartWriteback) /\ WF_vars(Rehydrate) /\ WF_vars(Seed)

\* If the shared document loads in the end, writeback runs in the end.
WritebackRunsOnceLoaded == <>[](rehyd = "loaded") => <>[](wb = "live")

\* A document that never loads leaves writeback for the other documents running,
\* with a loud error naming the mount and its document.
OthersKeepWritingOnFailedLoad == <>[](rehyd = "failed") => <>[](wb = "live" /\ disclosed)

\* Witness of WritebackRunsOnceLoaded: the boot reaches a running writeback.
NeverLive == wb # "live"

\* Witness of OthersKeepWritingOnFailedLoad: a disclosed failed load with a
\* running writeback is reachable.
NeverLiveDisclosed == ~(wb = "live" /\ disclosed)
================================================================================
