---------------------------- MODULE ShareFileBase ----------------------------
(***************************************************************************)
(* The org file of a shared page and the persisted Base of the org-file    *)
(* component (card #1634). Holon renders the shared document into the     *)
(* file; a user edits the file outside Holon; peers change the shared     *)
(* document. The component reads every outside edit in as the delta Base  *)
(* -> file text, and never writes over text it has not read in.           *)
(*                                                                         *)
(* A text is a set of edits: the user's (U) and the peers' (P). Users and *)
(* peers only add. The shared document `doc` is the store; Holon's render  *)
(* of it is `doc` itself.                                                  *)
(*                                                                         *)
(* WriteDesign selects how Holon replaces the file:                        *)
(*   "compare" - compare the file with the Base, then rename the temp file *)
(*               over it: two steps (F1)                                   *)
(*   "swap"    - swap the temp file and the file in one step; the temp     *)
(*               path then holds the swapped-out text, which the commit    *)
(*               reads in                                                  *)
(* WatchDesign selects what a watcher event does while an Intent is open:  *)
(*   "hold"    - it holds the file for the user when the text matches     *)
(*               neither Intent nor Base                                   *)
(*   "defer"   - it waits for the commit, then diffs against the new Base  *)
(*               (F2-1634 a)                                               *)
(* Not modelled: deletes and moves (users only add), several files, the   *)
(* foreign-id hold of HOLD1634 a (a rule on the delta, not on the order of *)
(* events).                                                                *)
(***************************************************************************)
EXTENDS Naturals

CONSTANTS U, P, MaxCrash, WriteDesign, WatchDesign

ASSUME /\ U \cap P = {}
       /\ MaxCrash \in Nat
       /\ WriteDesign \in {"compare", "swap"}
       /\ WatchDesign \in {"hold", "defer"}

VARIABLES
    doc,        \* the shared document (store)
    disk,       \* the text of the org file
    base,       \* the persisted Base text of the file
    hasBase,    \* a Base is persisted (FALSE: a vault from before #1634)
    intent,     \* the persisted Intent: the text Holon is writing
    intentOpen, \* an Intent is open
    tmp,        \* the text at the temp path
    tmpPresent, \* a temp file exists
    pc,         \* Holon's write: "idle", "rendered", "compared", "swapped"
    mode,       \* "boot" (Holon starts, before its boot scan) or "run"
    held,       \* the file waits for the user's exit choice
    ev,         \* a watcher event is pending
    made,       \* the user edits made
    ingested,   \* every edit an ingest read in from the file
    kept,       \* the edits the user kept in a copy outside the vault
    discarded,  \* the edits the user chose to discard
    badIngest,  \* an ingest ran without a Base
    crashes

vars == <<doc, disk, base, hasBase, intent, intentOpen, tmp, tmpPresent, pc, mode,
          held, ev, made, ingested, kept, discarded, badIngest, crashes>>
history == <<made, ingested, kept, discarded, badIngest, crashes>>

Tmp == IF tmpPresent THEN tmp ELSE {}

\* Read `from` in: the delta against the Base goes to the shared document as
\* block operations.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:ingest_file
\* (the diff of the Base against the file text and its block operations).
Ingest(from) ==
    /\ doc' = doc \cup (from \ base)
    /\ ingested' = ingested \cup (from \ base)
    /\ badIngest' = (badIngest \/ ~hasBase)

Init ==
    /\ doc = {}
    /\ disk = {}
    /\ base = {}
    /\ hasBase \in BOOLEAN
    /\ intent = {}
    /\ intentOpen = FALSE
    /\ tmp = {}
    /\ tmpPresent = FALSE
    /\ pc = "idle"
    /\ mode = "boot"
    /\ held = FALSE
    /\ ev = FALSE
    /\ made = {}
    /\ ingested = {}
    /\ kept = {}
    /\ discarded = {}
    /\ badIngest = FALSE
    /\ crashes = 0

\* A user saves the file outside Holon, in any mode: while Holon runs, while
\* it is closed, while its write is open.
UserEdit ==
    \E u \in U \ made:
        /\ disk' = disk \cup {u}
        /\ made' = made \cup {u}
        /\ ev' = TRUE
        /\ UNCHANGED <<doc, base, hasBase, intent, intentOpen, tmp, tmpPresent, pc, mode, held>>
        /\ UNCHANGED <<ingested, kept, discarded, badIngest, crashes>>

\* A peer's operation reaches the shared document.
PeerOp ==
    \E p \in P \ doc:
        /\ doc' = doc \cup {p}
        /\ UNCHANGED <<disk, base, hasBase, intent, intentOpen, tmp, tmpPresent, pc, mode, held, ev>>
        /\ UNCHANGED history

\* Holon stores the Intent (the next text) and writes it to the temp path.
\* Models: crates/holon-filesystem/src/file_sync_controller/writeback.rs:catch_up_write
StartRender ==
    /\ mode = "run" /\ ~held /\ pc = "idle" /\ ~intentOpen
    /\ doc # base
    /\ intent' = doc
    /\ intentOpen' = TRUE
    /\ tmp' = doc
    /\ tmpPresent' = TRUE
    /\ pc' = "rendered"
    /\ UNCHANGED <<doc, disk, base, hasBase, mode, held, ev>>
    /\ UNCHANGED history

\* F1: the compare of a two-step write. A changed file aborts the write; the
\* watcher reads the change in.
\* Models: crates/holon-filesystem/src/fs_port.rs:replace_via_temp
Compare ==
    /\ WriteDesign = "compare" /\ mode = "run" /\ pc = "rendered"
    /\ IF disk = base
         THEN /\ pc' = "compared"
              /\ UNCHANGED <<intent, intentOpen, tmp, tmpPresent, ev>>
         ELSE /\ pc' = "idle"
              /\ intent' = {} /\ intentOpen' = FALSE
              /\ tmp' = {} /\ tmpPresent' = FALSE
              /\ ev' = TRUE
    /\ UNCHANGED <<doc, disk, base, hasBase, mode, held>>
    /\ UNCHANGED history

\* F1: the rename after the compare. It is not conditional: a save between
\* the compare and the rename is written over.
\* Models: crates/holon-filesystem/src/fs_port.rs:replace_via_temp
Rename ==
    /\ WriteDesign = "compare" /\ mode = "run" /\ pc = "compared"
    /\ disk' = tmp
    /\ tmp' = {} /\ tmpPresent' = FALSE
    /\ base' = intent
    /\ intent' = {} /\ intentOpen' = FALSE
    /\ pc' = "idle"
    /\ ev' = TRUE
    /\ UNCHANGED <<doc, hasBase, mode, held>>
    /\ UNCHANGED history

\* The swap: the file gets the rendered text, the temp path the text the file
\* held. Holon's own write fires the watcher.
\* Models: crates/holon-filesystem/src/fs_port.rs:replace_via_temp
SwapWrite ==
    /\ WriteDesign = "swap" /\ mode = "run" /\ pc = "rendered"
    /\ disk' = tmp
    /\ tmp' = disk
    /\ pc' = "swapped"
    /\ ev' = TRUE
    /\ UNCHANGED <<doc, base, hasBase, intent, intentOpen, tmpPresent, mode, held>>
    /\ UNCHANGED history

\* One step: read the swapped-out text in against the Base, commit the Intent
\* as the new Base, clear the Intent, remove the temp file.
\* Models: crates/holon-filesystem/src/file_sync_controller/writeback.rs:catch_up_write
\* and crates/holon-filesystem/src/base_sidecar.rs:put
Commit ==
    /\ WriteDesign = "swap" /\ mode = "run" /\ pc = "swapped"
    /\ Ingest(tmp)
    /\ base' = intent
    /\ intent' = {} /\ intentOpen' = FALSE
    /\ tmp' = {} /\ tmpPresent' = FALSE
    /\ pc' = "idle"
    /\ UNCHANGED <<disk, hasBase, mode, held, ev>>
    /\ UNCHANGED <<made, kept, discarded, crashes>>

\* A watcher event while Holon runs. Without an open Intent it reads the delta
\* Base -> file in. With an open Intent, "defer" waits for the commit; "hold"
\* holds a text that matches neither Intent nor Base.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:on_file_changed_unpersisted
Watcher ==
    /\ mode = "run" /\ ev /\ ~held
    /\ WatchDesign = "defer" => ~intentOpen
    /\ IF ~intentOpen
         THEN /\ Ingest(disk)
              /\ base' = disk
              /\ ev' = FALSE
              /\ UNCHANGED held
         ELSE /\ IF disk \in {intent, base}
                   THEN UNCHANGED held
                   ELSE held' = TRUE
              /\ ev' = FALSE
              /\ UNCHANGED <<doc, base, ingested, badIngest>>
    /\ UNCHANGED <<disk, hasBase, intent, intentOpen, tmp, tmpPresent, pc, mode>>
    /\ UNCHANGED <<made, kept, discarded, crashes>>

\* Holon stops at any step. The files, the Intent and the Base persist; the
\* write in flight and the pending event do not.
Crash ==
    /\ mode = "run" /\ crashes < MaxCrash
    /\ crashes' = crashes + 1
    /\ mode' = "boot"
    /\ pc' = "idle"
    /\ ev' = FALSE
    /\ UNCHANGED <<doc, disk, base, hasBase, intent, intentOpen, tmp, tmpPresent, held>>
    /\ UNCHANGED <<made, ingested, kept, discarded, badIngest>>

\* The boot finds a temp file. After the swap (the file holds the Intent) the
\* temp file holds the swapped-out text: read it in and commit. Before the
\* swap the temp file holds the Intent: drop it. Else the boot holds.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:booted_base_for
BootTmp ==
    /\ mode = "boot" /\ tmpPresent /\ ~held
    /\ IF disk = intent /\ hasBase
         THEN /\ Ingest(tmp)
              /\ base' = intent
              /\ intent' = {} /\ intentOpen' = FALSE
              /\ tmp' = {} /\ tmpPresent' = FALSE
              /\ UNCHANGED held
         ELSE IF tmp = intent
              THEN /\ tmp' = {} /\ tmpPresent' = FALSE
                   /\ UNCHANGED <<doc, base, intent, intentOpen, held, ingested, badIngest>>
              ELSE /\ held' = TRUE
                   /\ UNCHANGED <<doc, base, intent, intentOpen, tmp, tmpPresent, ingested, badIngest>>
    /\ UNCHANGED <<disk, hasBase, pc, mode, ev>>
    /\ UNCHANGED <<made, kept, discarded, crashes>>

\* The boot scan of the file. An open Intent: the file holds it (own write,
\* commit) or the Base (no change), else the boot holds. No Base: a file that
\* equals the render becomes the Base, else the boot holds; never an ingest
\* against an empty Base. Else the delta Base -> file is read in.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:ingest_file
\* and crates/holon-filesystem/src/file_sync_controller.rs:booted_base_for
Boot ==
    /\ mode = "boot" /\ ~tmpPresent /\ ~held
    /\ ev' = FALSE
    /\ CASE ~hasBase ->
              IF disk = doc
                THEN /\ base' = disk /\ hasBase' = TRUE /\ mode' = "run"
                     /\ UNCHANGED <<doc, intent, intentOpen, held, ingested, badIngest>>
                ELSE /\ held' = TRUE
                     /\ UNCHANGED <<doc, base, hasBase, intent, intentOpen, mode, ingested, badIngest>>
         [] hasBase /\ intentOpen ->
              CASE disk = intent ->
                     /\ base' = intent /\ intent' = {} /\ intentOpen' = FALSE /\ mode' = "run"
                     /\ UNCHANGED <<doc, hasBase, held, ingested, badIngest>>
                [] disk = base ->
                     /\ intent' = {} /\ intentOpen' = FALSE /\ mode' = "run"
                     /\ UNCHANGED <<doc, base, hasBase, held, ingested, badIngest>>
                [] OTHER ->
                     /\ held' = TRUE
                     /\ UNCHANGED <<doc, base, hasBase, intent, intentOpen, mode, ingested, badIngest>>
         [] OTHER ->
              /\ Ingest(disk)
              /\ base' = disk
              /\ mode' = "run"
              /\ UNCHANGED <<hasBase, intent, intentOpen, held>>
    /\ UNCHANGED <<disk, tmp, tmpPresent, pc>>
    /\ UNCHANGED <<made, kept, discarded, crashes>>

\* The exit of a hold: Holon writes the render over the file and the temp
\* file; the user's edits in them are gone by the user's choice.
Resolve ==
    /\ disk' = doc
    /\ base' = doc
    /\ hasBase' = TRUE
    /\ intent' = {} /\ intentOpen' = FALSE
    /\ tmp' = {} /\ tmpPresent' = FALSE
    /\ held' = FALSE
    /\ mode' = "run"
    /\ pc' = "idle"
    /\ ev' = FALSE
    /\ UNCHANGED <<doc, made, ingested, badIngest, crashes>>

\* Models: crates/holon-filesystem/src/file_sync_controller.rs:skip_registered_mount
\* (the hold condition and its exits replace the skip)
DiscardFileEdit ==
    /\ held
    /\ Resolve
    /\ discarded' = discarded \cup ((disk \cup Tmp) \ doc)
    /\ UNCHANGED kept

\* Models: crates/holon-filesystem/src/file_sync_controller.rs:skip_registered_mount
KeepCopy ==
    /\ held
    /\ Resolve
    /\ kept' = kept \cup disk \cup Tmp
    /\ UNCHANGED discarded

\* Nothing is owed: the file holds the render, no write and no event is open.
Quiescent ==
    /\ mode = "run" /\ ~held /\ pc = "idle" /\ ~intentOpen /\ ~tmpPresent /\ ~ev
    /\ disk = doc /\ base = doc

Done == Quiescent /\ UNCHANGED vars

Next == UserEdit \/ PeerOp \/ StartRender \/ Compare \/ Rename \/ SwapWrite \/ Commit
        \/ Watcher \/ Crash \/ BootTmp \/ Boot \/ DiscardFileEdit \/ KeepCopy \/ Done

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ doc \subseteq U \cup P /\ disk \subseteq U \cup P /\ base \subseteq U \cup P
    /\ intent \subseteq U \cup P /\ tmp \subseteq U \cup P
    /\ pc \in {"idle", "rendered", "compared", "swapped"}
    /\ mode \in {"boot", "run"}

\* Every edit a user made is in the shared document, in the file, in the temp
\* file, in a copy the user kept, or discarded by the user's choice.
NoUserEditLost == made \subseteq doc \cup disk \cup Tmp \cup kept \cup discarded

\* An ingest reads in only the user's edits: never Holon's own write (a peer's
\* edit that Holon rendered) as a user edit.
NoOwnWriteIngested == ingested \subseteq U

\* No ingest runs without a persisted Base.
NoIngestWithoutBase == ~badIngest

\* A hold starts only at boot (F2-1634 a): a save while Holon runs is read in.
HoldOnlyAtBoot == [][(~held /\ held') => mode = "boot"]_vars

\* Witness of NoUserEditLost: an outside edit reaches the shared document.
NeverUserEditIngested == ingested = {}

\* Witness of NoUserEditLost and HoldOnlyAtBoot: a hold is reachable.
NeverHeld == ~held

\* Witness of the swap: the boot reads a swapped-out text in.
NeverSwappedOutAtBoot == ~(mode = "boot" /\ tmpPresent /\ disk = intent /\ tmp # intent)
================================================================================
