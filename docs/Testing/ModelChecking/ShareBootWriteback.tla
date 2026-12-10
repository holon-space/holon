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
(* file, which the boot scan ingests as any org file (ShareFileBase.tla    *)
(* models its Base). BaseDesign selects how it enters the write-back net:  *)
(*   "today" - replay of a boot scan that skipped the mount file without a *)
(*             Base: only the live share keeps the Base of its pre-share   *)
(*             ingest, a boot over the mount leaves the document outside   *)
(*             the net                                                     *)
(*   "fixed" - the boot scan gives the mount file its Base, as every       *)
(*             ingest does                                                 *)
(*                                                                         *)
(* ShareShape selects what a live share shares. A "block" share moves the  *)
(* shared root and its children into a container document of their own.   *)
(* RootAlone says the shared root is the only child of its page.           *)
(* FoldChildren selects whose tree the write-back holder's children read   *)
(* answers: "sql" (the rows' tree, the one the fold gate's authority      *)
(* reads; the ordering seam answers it) or "loro" (a replay of a children  *)
(* read through the mount, which lists the shared root in the mount's     *)
(* place; only structural ops read through the mount).                     *)
(***************************************************************************)
EXTENDS Naturals

CONSTANTS Design, Loads, MaxRestarts, BaseDesign, MaxEdits, ShareShape, RootAlone,
          FoldChildren

ASSUME /\ Design \in {"today", "ordered"}
       /\ Loads \in BOOLEAN
       /\ MaxRestarts \in Nat
       /\ BaseDesign \in {"today", "fixed"}
       /\ MaxEdits \in Nat
       /\ ShareShape \in {"page", "block"}
       /\ RootAlone \in BOOLEAN
       /\ FoldChildren \in {"loro", "sql"}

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
    disk,       \* the version of the page its org file holds
    held,       \* the rows of the container document its write-back holder holds
    cStore,     \* the version of the container document the store holds; 0 = none
    cDisk,      \* the version of the container document its org file holds; 0 = no file
    fold,       \* a diff of the container document waits for its fold-gate check
    skips       \* consecutive fold-gate skips of the same difference

vars == <<rehyd, wb, deaths, disclosed, bootOverMount, mounted, scanned, inNet, store, disk,
          held, cStore, cDisk, fold, skips>>
containerVars == <<held, cStore, cDisk, fold, skips>>
pageVars == <<bootOverMount, mounted, scanned, inNet, store, disk, held, cStore, cDisk, fold, skips>>

\* The container document's rows as SQL holds them: the shared root under the
\* container row, its children under the root.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:holder_fold_is_complete
\* (the authority is `doc_block_topology`).
Authority == {"root", "children"}

\* Models: crates/holon-loro/src/loro_backend.rs:route_through_mount (the read
\* through the mount answers the mount with the shared root's children; the
\* container row exists only in SQL). FoldChildren = "loro" replays it.
LoroChildrenOfMount == {"children"}

\* Models: crates/holon-filesystem/src/file_sync_controller.rs:holder_fold_is_complete
\* (GATE_SKIPS_BEFORE_AUTHORITY_RESYNC).
ResyncAfter == 8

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
    /\ held = {}
    /\ cStore = 0
    /\ cDisk = 0
    /\ fold = FALSE
    /\ skips = 0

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
\* crates/holon-loro/src/loro_backend.rs:route_through_mount (the rows' tree
\* read refuses while `get_shared_doc` gives None and names the mount). The
\* seeding `home_by` fold reads the mount's children; a refusal kills the
\* incarnation.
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
\* (the initial scan ingests a registered mount file as any org file: the
\* delta Base -> file goes to the shared document, and the file text becomes
\* its Base; ShareFileBase.tla `Boot` models the Base rules). BaseDesign
\* "fixed" is that code; "today" replays a boot scan that skipped the mount
\* file and recorded no Base.
BootScan ==
    /\ ~scanned
    /\ scanned' = TRUE
    /\ inNet' = (BaseDesign = "fixed" \/ ~mounted)
    /\ UNCHANGED <<bootOverMount, mounted, store, disk>>
    /\ UNCHANGED <<rehyd, wb, deaths, disclosed>>
    /\ UNCHANGED containerVars

\* Models: crates/holon-loro/src/loro_share_backend.rs:share_subtree (a live
\* share; the org side keeps the Base of the pre-share ingest). A block share
\* creates the container document, and the `home_by` fold emits into it only
\* the rows that `children_of` lists: the mount's children. It also emits the
\* root when the root's document-relative predecessor changes, which happens
\* only when a sibling precedes it under the page.
\* With FoldChildren = "sql" `children_of` answers the rows' tree, so the fold
\* emits the root too: the ordering seam answers that tree itself.
\* Models: crates/holon-api/src/live_data/home_by.rs:process_diff,
\* crates/holon-api/src/live_data/home_by.rs:reassign_group,
\* crates/holon-orgmode/src/home_authority.rs:children_uris and
\* crates/holon-loro/src/block_cell_registry.rs:live_children.
Share ==
    /\ scanned /\ ~mounted
    /\ mounted' = TRUE
    /\ IF ShareShape = "block"
         THEN /\ cStore' = 1
              /\ held' = IF FoldChildren = "sql"
                           THEN Authority
                           ELSE LoroChildrenOfMount \cup (IF RootAlone THEN {} ELSE {"root"})
              /\ fold' = TRUE
         ELSE UNCHANGED <<held, cStore, fold>>
    /\ UNCHANGED <<cDisk, skips>>
    /\ UNCHANGED <<bootOverMount, scanned, inNet, store, disk>>
    /\ UNCHANGED <<rehyd, wb, deaths, disclosed>>

\* An edit of a block of the page reaches the store.
Edit ==
    /\ scanned /\ store < MaxEdits
    /\ store' = store + 1
    /\ UNCHANGED <<bootOverMount, mounted, scanned, inNet, disk>>
    /\ UNCHANGED <<rehyd, wb, deaths, disclosed>>
    /\ UNCHANGED containerVars

\* An edit of a child of the shared root: its Upsert reaches the holder, which
\* already holds the children.
EditShared ==
    /\ cStore > 0 /\ cStore <= MaxEdits
    /\ cStore' = cStore + 1
    /\ fold' = TRUE
    /\ UNCHANGED <<held, cDisk, skips>>
    /\ UNCHANGED <<bootOverMount, mounted, scanned, inNet, store, disk>>
    /\ UNCHANGED <<rehyd, wb, deaths, disclosed>>

\* An edit of the shared root's own row: `home_by` re-emits the root into the
\* container document.
\* Models: crates/holon-api/src/live_data/home_by.rs:process_diff (the
\* not-moved Upsert).
EditRoot ==
    /\ cStore > 0 /\ cStore <= MaxEdits
    /\ cStore' = cStore + 1
    /\ held' = held \cup {"root"}
    /\ fold' = TRUE
    /\ UNCHANGED <<cDisk, skips>>
    /\ UNCHANGED <<bootOverMount, mounted, scanned, inNet, store, disk>>
    /\ UNCHANGED <<rehyd, wb, deaths, disclosed>>

\* The fold gate writes the container document only when the holder holds
\* every row the authority holds; else it skips and counts the skip. After
\* ResyncAfter skips of the same difference it resyncs the holder from the
\* authority and checks again.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:holder_fold_is_complete
FoldWrite ==
    /\ wb = "live" /\ fold
    /\ IF held = Authority
         THEN /\ cDisk' = cStore
              /\ fold' = FALSE
              /\ skips' = 0
              /\ UNCHANGED held
         ELSE IF skips + 1 >= ResyncAfter
              THEN /\ held' = Authority
                   /\ skips' = 0
                   /\ UNCHANGED <<fold, cDisk>>
              ELSE /\ skips' = skips + 1
                   /\ fold' = FALSE
                   /\ UNCHANGED <<held, cDisk>>
    /\ UNCHANGED cStore
    /\ UNCHANGED <<bootOverMount, mounted, scanned, inNet, store, disk>>
    /\ UNCHANGED <<rehyd, wb, deaths, disclosed>>

\* Models: crates/holon-filesystem/src/file_sync_controller/writeback.rs:catch_up_write
\* (the write-back net writes a document it holds a Base for).
Write ==
    /\ wb = "live" /\ inNet /\ disk # store
    /\ disk' = store
    /\ UNCHANGED <<bootOverMount, mounted, scanned, inNet, store>>
    /\ UNCHANGED <<rehyd, wb, deaths, disclosed>>
    /\ UNCHANGED containerVars

Next == StartWriteback \/ Rehydrate \/ Seed \/ BootScan \/ Share \/ Edit \/ Write
        \/ EditShared \/ EditRoot \/ FoldWrite

Spec ==
    /\ Init /\ [][Next]_vars
    /\ WF_vars(StartWriteback) /\ WF_vars(Rehydrate) /\ WF_vars(Seed)
    /\ WF_vars(BootScan) /\ WF_vars(Write) /\ WF_vars(FoldWrite)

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

\* Every block shared by a block share reaches its container file in the end:
\* once the system is quiet, the shared root and its children are on disk in
\* the container file and in no other.
SharedSubtreeReachesDisk == <>[](cDisk = cStore)

\* The fold gate never skips: the container file does not wait for the
\* authority resync.
FoldGateNeverSkips == skips = 0

\* Witness of SharedSubtreeReachesDisk: a block share writes its container file.
NeverContainerWritten == cDisk = 0
================================================================================
