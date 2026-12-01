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
(*                                                                         *)
(* The page document under a page share: its file is a registered mount    *)
(* file, which the boot scan does not ingest. BaseDesign selects how it    *)
(* enters the write-back net:                                              *)
(*   "today" - only the live share keeps the Base of its pre-share ingest; *)
(*             a boot over the mount leaves the document outside the net   *)
(*   "fixed" - the boot scan gives the skipped mount file its Base too     *)
(***************************************************************************)
EXTENDS Naturals

CONSTANTS Design, Loads, MaxRestarts, BaseDesign, MaxEdits

ASSUME /\ Design \in {"today", "ordered"}
       /\ Loads \in BOOLEAN
       /\ MaxRestarts \in Nat
       /\ BaseDesign \in {"today", "fixed"}
       /\ MaxEdits \in Nat

VARIABLES
    rehyd,      \* "pending", "loaded", "failed"
    wb,         \* "off", "seeding", "live", "gaveup"
    deaths,     \* stream deaths inside the supervisor's window
    disclosed,  \* a loud error names the mount and its document
    bootOverMount, \* the store holds the page share when this process boots
    mounted,    \* the page is shared
    scanned,    \* the boot scan has run
    inNet,      \* the page document has a Base in the write-back net
    store,      \* the version of the page the store holds
    disk        \* the version of the page its org file holds

vars == <<rehyd, wb, deaths, disclosed, bootOverMount, mounted, scanned, inNet, store, disk>>
pageVars == <<bootOverMount, mounted, scanned, inNet, store, disk>>

Init ==
    /\ rehyd = "pending"
    /\ wb = "off"
    /\ deaths = 0
    /\ disclosed = FALSE
    /\ bootOverMount \in BOOLEAN
    /\ mounted = bootOverMount
    /\ scanned = FALSE
    /\ inNet = FALSE
    /\ store = 0
    /\ disk = 0

\* Models: crates/holon-orgmode/src/di.rs:register_org_file_sync_core (the
\* `spawn_supervised("org-writeback", …)` call) and
\* crates/holon-app/src/turso_seams.rs:configure (`FileSyncStarted` resolved
\* in phase 1).
StartWriteback ==
    /\ wb = "off"
    /\ Design = "ordered" => rehyd # "pending"
    /\ wb' = "seeding"
    /\ UNCHANGED <<rehyd, deaths, disclosed>>
    /\ UNCHANGED pageVars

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
    /\ UNCHANGED pageVars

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
    /\ UNCHANGED pageVars

\* Models: crates/holon-filesystem/src/file_sync_controller.rs:ingest_file
\* (the initial scan calls skip_registered_mount) and
\* crates/holon-filesystem/src/file_sync_controller.rs:skip_registered_mount
\* (a registered mount file is not ingested; its skipped text is recorded as
\* its last_projection Base). BaseDesign "fixed" is that code; "today"
\* replays a skip that records no Base. Model.md invariant 11 keeps the skip
\* in both designs: only the Base differs.
BootScan ==
    /\ ~scanned
    /\ scanned' = TRUE
    /\ inNet' = (BaseDesign = "fixed" \/ ~mounted)
    /\ UNCHANGED <<bootOverMount, mounted, store, disk>>
    /\ UNCHANGED <<rehyd, wb, deaths, disclosed>>

\* Models: crates/holon-loro/src/loro_share_backend.rs:share_subtree (a live
\* share of the page; the org side keeps the Base of the pre-share ingest).
Share ==
    /\ scanned /\ ~mounted
    /\ mounted' = TRUE
    /\ UNCHANGED <<bootOverMount, scanned, inNet, store, disk>>
    /\ UNCHANGED <<rehyd, wb, deaths, disclosed>>

\* An edit of a block of the page reaches the store.
Edit ==
    /\ scanned /\ store < MaxEdits
    /\ store' = store + 1
    /\ UNCHANGED <<bootOverMount, mounted, scanned, inNet, disk>>
    /\ UNCHANGED <<rehyd, wb, deaths, disclosed>>

\* Models: crates/holon-filesystem/src/file_sync_controller/writeback.rs:catch_up_write
\* (the write-back net writes a document it holds a Base for).
Write ==
    /\ wb = "live" /\ inNet /\ disk # store
    /\ disk' = store
    /\ UNCHANGED <<bootOverMount, mounted, scanned, inNet, store>>
    /\ UNCHANGED <<rehyd, wb, deaths, disclosed>>

Next == StartWriteback \/ Rehydrate \/ Seed \/ BootScan \/ Share \/ Edit \/ Write

Spec ==
    /\ Init /\ [][Next]_vars
    /\ WF_vars(StartWriteback) /\ WF_vars(Rehydrate) /\ WF_vars(Seed)
    /\ WF_vars(BootScan) /\ WF_vars(Write)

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

\* Every edit of the page reaches its org file in the end, after a boot over
\* the share as after a live share.
EditsUnderMountReachDisk == <>[](disk = store)

\* Witness of EditsUnderMountReachDisk: after a boot over the share, an edit
\* of the page reaches its org file.
NeverEditWrittenAfterBootOverMount == ~(bootOverMount /\ store > 0 /\ disk = store)
================================================================================
