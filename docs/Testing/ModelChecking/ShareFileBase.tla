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
(*               over it: two steps                                        *)
(*   "swap"    - swap the temp file and the file in one step. A swapped-   *)
(*               out text other than the Base is a save: swap it back;     *)
(*               the Base stays, the watcher reads it in. A newer save     *)
(*               that comes out of the swap back goes to a kept copy       *)
(* WatchDesign selects what a watcher event does while an Intent is open:  *)
(*   "hold"    - it holds the file for the user when the text matches      *)
(*               neither Intent nor Base                                   *)
(*   "defer"   - it waits for the commit, then diffs against the new Base  *)
(* Foreign: the user edits that paste a block of another document. An      *)
(* ingest holds them until the user publishes them here: a copied or cut   *)
(* (`cut`) block is published as a new block with a fresh id, which Holon  *)
(* writes into the file; no block moves across documents. A cut that Holon *)
(* read in from the source belongs to no document: the paste is read in.   *)
(* Not modelled: deletes and moves (users only add), several files.       *)
(***************************************************************************)
EXTENDS Naturals

CONSTANTS U, P, Foreign, MaxCrash, WriteDesign, WatchDesign

ASSUME /\ U \cap P = {}
       /\ Foreign \subseteq U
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
    kept,       \* the edits kept in a copy outside the vault
    swapKept,   \* a swap back kept a newer save in a copy
    discarded,  \* the edits the user chose to discard
    reverted,   \* the edits the user undid outside Holon
    cut,        \* per foreign block: "kept" in its source, "cut" from it, the cut "read" in
    badIngest,  \* an ingest ran without a Base
    crashes

vars == <<doc, disk, base, hasBase, intent, intentOpen, tmp, tmpPresent, pc, mode,
          held, ev, made, ingested, kept, swapKept, discarded, reverted, cut, badIngest, crashes>>
history == <<made, ingested, kept, swapKept, discarded, reverted, cut, badIngest, crashes>>

Tmp == IF tmpPresent THEN tmp ELSE {}

\* The copy of the foreign block f, under a fresh id.
Copy(f) == <<"copy", f>>
Copies == {Copy(f) : f \in Foreign}

\* The edits a set of texts carries: a copy carries the paste it was made of.
Carried(S) == S \cup {f \in Foreign : Copy(f) \in S}

\* The foreign blocks the text pasted since the Base.
Pasted(text) == ((text \ base) \cap Foreign) \ doc

\* The text pastes a block that another document holds.
HasForeign(text) == \E f \in Pasted(text) : cut[f] # "read"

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
    /\ hasBase \in {TRUE, FALSE}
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
    /\ swapKept = FALSE
    /\ discarded = {}
    /\ reverted = {}
    /\ cut = [f \in Foreign |-> "kept"]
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
        /\ UNCHANGED <<ingested, kept, swapKept, discarded, reverted, cut, badIngest, crashes>>

\* The user takes a pasted foreign block out of the file again: the user's
\* choice, as a discard.
UserTakeOut ==
    \E f \in Pasted(disk):
        /\ disk' = disk \ {f}
        /\ discarded' = discarded \cup {f}
        /\ ev' = TRUE
        /\ UNCHANGED <<doc, base, hasBase, intent, intentOpen, tmp, tmpPresent, pc, mode, held>>
        /\ UNCHANGED <<made, ingested, kept, swapKept, reverted, cut, badIngest, crashes>>
\* The user's save puts the file back at its Base bytes: the edits since
\* are undone by the user, outside Holon.
UserRevert ==
    /\ hasBase
    /\ disk # base
    /\ disk' = base
    /\ reverted' = reverted \cup (disk \ base)
    /\ ev' = TRUE
    /\ UNCHANGED <<doc, base, hasBase, intent, intentOpen, tmp, tmpPresent, pc, mode, held>>
    /\ UNCHANGED <<made, ingested, kept, swapKept, discarded, cut, badIngest, crashes>>
\* A user cuts a foreign block from its source document, at any time.
SourceCut ==
    \E f \in Foreign:
        /\ cut[f] = "kept"
        /\ cut' = [cut EXCEPT ![f] = "cut"]
        /\ UNCHANGED <<doc, disk, base, hasBase, intent, intentOpen, tmp, tmpPresent, pc, mode, held, ev>>
        /\ UNCHANGED <<made, ingested, kept, swapKept, discarded, reverted, badIngest, crashes>>

\* Holon reads the source's cut in, before or after the paste: the block then
\* belongs to no document.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:publish_here
\* (a paste no document holds is left to the re-read).
SourceRead ==
    \E f \in Foreign:
        /\ cut[f] = "cut"
        /\ f \notin doc
        /\ cut' = [cut EXCEPT ![f] = "read"]
        /\ UNCHANGED <<doc, disk, base, hasBase, intent, intentOpen, tmp, tmpPresent, pc, mode, held, ev>>
        /\ UNCHANGED <<made, ingested, kept, swapKept, discarded, reverted, badIngest, crashes>>

\* A peer's operation reaches the shared document.
PeerOp ==
    \E p \in P \ doc:
        /\ doc' = doc \cup {p}
        /\ UNCHANGED <<disk, base, hasBase, intent, intentOpen, tmp, tmpPresent, pc, mode, held, ev>>
        /\ UNCHANGED history

\* Holon stores the Intent (the next text) and writes it to the temp path:
\* after a store change, or to normalise the text an ingest read in.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:write_back_or_skip_readonly
StartRender ==
    /\ mode = "run" /\ ~held /\ pc = "idle" /\ ~intentOpen
    /\ intent' = doc
    /\ intentOpen' = TRUE
    /\ tmp' = doc
    /\ tmpPresent' = TRUE
    /\ pc' = "rendered"
    /\ UNCHANGED <<doc, disk, base, hasBase, mode, held, ev>>
    /\ UNCHANGED history

\* The compare of a two-step write. A changed file aborts the write; the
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

\* The rename after the compare. It is not conditional: a save between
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
\* Models: crates/holon-filesystem/src/fs_port.rs:swap_via_temp
SwapWrite ==
    /\ WriteDesign = "swap" /\ mode = "run" /\ pc = "rendered"
    /\ disk' = tmp
    /\ tmp' = disk
    /\ pc' = "swapped"
    /\ ev' = TRUE
    /\ UNCHANGED <<doc, base, hasBase, intent, intentOpen, tmpPresent, mode, held>>
    /\ UNCHANGED history

\* The file system refuses the exchange: the Intent is dropped,
\* the file is not written, and a visible condition names it.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:write_back_or_skip_readonly
SwapRefused ==
    /\ WriteDesign = "swap" /\ mode = "run" /\ pc = "rendered"
    /\ intent' = {} /\ intentOpen' = FALSE
    /\ tmp' = {} /\ tmpPresent' = FALSE
    /\ pc' = "idle"
    /\ UNCHANGED <<doc, disk, base, hasBase, mode, held, ev>>
    /\ UNCHANGED history

\* The swapped-out text is the Base: no save landed. Commit the Intent as the
\* new Base, clear the Intent, remove the temp file.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:swap_mount_file
\* and crates/holon-filesystem/src/file_sync_controller.rs:commit_base
Commit ==
    /\ WriteDesign = "swap" /\ mode = "run" /\ pc = "swapped" /\ tmp = base
    /\ base' = intent
    /\ intent' = {} /\ intentOpen' = FALSE
    /\ tmp' = {} /\ tmpPresent' = FALSE
    /\ pc' = "idle"
    /\ UNCHANGED <<doc, disk, hasBase, mode, held, ev>>
    /\ UNCHANGED history

\* A save landed before the swap: swap the user's text back, once. The Base
\* stays; the watcher reads the file in against it. When the text that comes
\* out is not the Intent, the user saved again over Holon's text: that newer
\* save goes to a kept copy, with no hold.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:swap_mount_file
SwapBack ==
    /\ WriteDesign = "swap" /\ mode = "run" /\ pc = "swapped" /\ tmp # base
    /\ disk' = tmp
    /\ kept' = IF disk = intent THEN kept ELSE kept \cup disk
    /\ swapKept' = (swapKept \/ disk # intent)
    /\ intent' = {} /\ intentOpen' = FALSE
    /\ tmp' = {} /\ tmpPresent' = FALSE
    /\ pc' = "idle"
    /\ ev' = TRUE
    /\ UNCHANGED <<doc, base, hasBase, mode, held>>
    /\ UNCHANGED <<made, ingested, discarded, reverted, cut, badIngest, crashes>>

\* A watcher event while Holon runs. Without an open Intent it reads the delta
\* Base -> file in. With an open Intent, "defer" waits for the commit; "hold"
\* holds a text that matches neither Intent nor Base.
\* A text with a foreign block is held in both designs. A file held for a
\* foreign block is read again: without one (the user took the paste out) the
\* hold lifts and the text is read in.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:on_file_changed_unpersisted
\* and crates/holon-filesystem/src/file_sync_controller.rs:foreign_id_gate
Watcher ==
    /\ mode = "run" /\ ev
    /\ WatchDesign = "defer" => ~intentOpen
    /\ IF ~intentOpen /\ HasForeign(disk)
         THEN /\ held' = TRUE
              /\ ev' = FALSE
              /\ UNCHANGED <<doc, base, ingested, badIngest>>
       ELSE IF ~intentOpen
         THEN /\ Ingest(disk)
              /\ base' = disk
              /\ ev' = FALSE
              /\ held' = FALSE
         ELSE /\ IF disk \in {intent, base}
                   THEN UNCHANGED held
                   ELSE held' = TRUE
              /\ ev' = FALSE
              /\ UNCHANGED <<doc, base, ingested, badIngest>>
    /\ UNCHANGED <<disk, hasBase, intent, intentOpen, tmp, tmpPresent, pc, mode>>
    /\ UNCHANGED <<made, kept, swapKept, discarded, reverted, cut, crashes>>

\* Holon stops at any step. The files, the Intent and the Base persist; the
\* write in flight and the pending event do not.
Crash ==
    /\ mode = "run" /\ crashes < MaxCrash
    /\ crashes' = crashes + 1
    /\ mode' = "boot"
    /\ pc' = "idle"
    /\ ev' = FALSE
    /\ UNCHANGED <<doc, disk, base, hasBase, intent, intentOpen, tmp, tmpPresent, held>>
    /\ UNCHANGED <<made, ingested, kept, swapKept, discarded, reverted, cut, badIngest>>

\* The boot finds a temp file. After the swap (the file holds the Intent) the
\* temp file holds the swapped-out text: the Base commits the Intent, a save
\* goes back on disk and the boot scan reads it in. Before the swap the temp
\* file holds the Intent: drop it. Else the boot holds.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:resolve_intent
BootTmp ==
    /\ mode = "boot" /\ tmpPresent /\ ~held
    /\ CASE disk = intent /\ hasBase /\ tmp = base ->
              /\ base' = intent
              /\ intent' = {} /\ intentOpen' = FALSE
              /\ tmp' = {} /\ tmpPresent' = FALSE
              /\ UNCHANGED <<disk, held>>
         [] disk = intent /\ hasBase /\ tmp # intent ->
              /\ disk' = tmp
              /\ intent' = {} /\ intentOpen' = FALSE
              /\ tmp' = {} /\ tmpPresent' = FALSE
              /\ UNCHANGED <<base, held>>
         [] tmp = intent ->
              /\ tmp' = {} /\ tmpPresent' = FALSE
              /\ UNCHANGED <<disk, base, intent, intentOpen, held>>
         [] OTHER ->
              /\ held' = TRUE
              /\ UNCHANGED <<disk, base, intent, intentOpen, tmp, tmpPresent>>
    /\ UNCHANGED <<doc, ingested, badIngest, hasBase, pc, mode, ev>>
    /\ UNCHANGED <<made, kept, swapKept, discarded, reverted, cut, crashes>>

\* The boot scan of the file. An open Intent: the file holds it (own write,
\* commit) or the Base (no change), else the boot holds. No Base: a file that
\* equals the render becomes the Base, else the boot holds; never an ingest
\* against an empty Base. Else the delta Base -> file is read in. A held
\* file is scanned again: the hold lifts only where the scan reads it in.
\* A foreign-id hold ends the boot; the boot's scan may read the held file
\* again, and so may the watcher.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:resolve_intent
\* and crates/holon-filesystem/src/file_sync_controller.rs:mount_base_gate
Boot ==
    /\ mode = "boot" \/ (held /\ HasForeign(disk))
    /\ ~tmpPresent
    /\ ev' = FALSE
    /\ CASE ~hasBase ->
              IF disk = doc
                THEN /\ base' = disk /\ hasBase' = TRUE /\ mode' = "run" /\ held' = FALSE
                     /\ UNCHANGED <<doc, intent, intentOpen, ingested, badIngest>>
                ELSE /\ held' = TRUE
                     /\ UNCHANGED <<doc, base, hasBase, intent, intentOpen, mode, ingested, badIngest>>
         [] hasBase /\ intentOpen ->
             (CASE disk = intent ->
                     /\ base' = intent /\ intent' = {} /\ intentOpen' = FALSE /\ mode' = "run"
                     /\ held' = FALSE
                     /\ UNCHANGED <<doc, hasBase, ingested, badIngest>>
                [] disk = base ->
                     /\ intent' = {} /\ intentOpen' = FALSE /\ mode' = "run"
                     /\ held' = FALSE
                     /\ UNCHANGED <<doc, base, hasBase, ingested, badIngest>>
                [] OTHER ->
                     /\ held' = TRUE
                     /\ UNCHANGED <<doc, base, hasBase, intent, intentOpen, mode, ingested, badIngest>>)
         [] HasForeign(disk) ->
              /\ held' = TRUE
              /\ mode' = "run"
              /\ UNCHANGED <<doc, base, hasBase, intent, intentOpen, ingested, badIngest>>
         [] OTHER ->
              /\ Ingest(disk)
              /\ base' = disk
              /\ mode' = "run"
              /\ held' = FALSE
              /\ UNCHANGED <<hasBase, intent, intentOpen>>
    /\ UNCHANGED <<disk, tmp, tmpPresent, pc>>
    /\ UNCHANGED <<made, kept, swapKept, discarded, reverted, cut, crashes>>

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
    /\ UNCHANGED <<doc, swapKept, made, ingested, cut, badIngest, crashes>>

\* Models: crates/holon-filesystem/src/file_sync_controller.rs:mount_base_gate
\* (the hold condition and its exits replace the skip)
DiscardFileEdit ==
    /\ held
    /\ Resolve
    /\ discarded' = discarded \cup ((disk \cup Tmp) \ doc)
    /\ UNCHANGED <<kept, reverted>>

\* Models: crates/holon-filesystem/src/file_sync_controller.rs:mount_base_gate
KeepCopy ==
    /\ held
    /\ Resolve
    /\ kept' = kept \cup disk \cup Tmp
    /\ UNCHANGED <<discarded, reverted>>

\* "Publish it here": a foreign block another
\* document holds, copied or cut, is renamed to a fresh id in the file. The
\* Base stays: the watcher reads the file in as an ordinary edit, and so a
\* paste whose cut was read in.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:publish_here
PublishHere ==
    /\ held /\ hasBase /\ ~intentOpen /\ ~tmpPresent /\ Pasted(disk) # {}
    /\ LET copied == {f \in Pasted(disk) : cut[f] # "read"}
       IN disk' = (disk \ copied) \cup {Copy(f) : f \in copied}
    /\ held' = FALSE
    /\ mode' = "run"
    /\ ev' = TRUE
    /\ UNCHANGED <<doc, base, hasBase, intent, intentOpen, tmp, tmpPresent, pc>>
    /\ UNCHANGED <<made, ingested, kept, swapKept, discarded, reverted, cut, badIngest, crashes>>

\* Nothing is owed: the file holds the render, no write and no event is open.
Quiescent ==
    /\ mode = "run" /\ ~held /\ pc = "idle" /\ ~intentOpen /\ ~tmpPresent /\ ~ev
    /\ disk = doc /\ base = doc

Done == Quiescent /\ UNCHANGED vars

Next ==
    \/ UserEdit
    \/ UserTakeOut
    \/ UserRevert
    \/ SourceCut
    \/ SourceRead
    \/ PeerOp
    \/ StartRender
    \/ Compare
    \/ Rename
    \/ SwapWrite
    \/ SwapRefused
    \/ Commit
    \/ SwapBack
    \/ Watcher
    \/ Crash
    \/ BootTmp
    \/ Boot
    \/ DiscardFileEdit
    \/ KeepCopy
    \/ PublishHere
    \/ Done

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ doc \subseteq U \cup P \cup Copies /\ disk \subseteq U \cup P \cup Copies
    /\ base \subseteq U \cup P \cup Copies /\ reverted \subseteq U \cup P \cup Copies
    /\ intent \subseteq U \cup P \cup Copies /\ tmp \subseteq U \cup P \cup Copies
    /\ pc \in {"idle", "rendered", "compared", "swapped"}
    /\ mode \in {"boot", "run"}
    /\ cut \in [Foreign -> {"kept", "cut", "read"}]

\* Every edit a user made is in the shared document, in the file, in the temp
\* file, in a copy the user kept, or discarded by the user's choice.
NoUserEditLost == made \subseteq Carried(doc \cup disk \cup Tmp \cup kept \cup discarded \cup reverted)

\* An ingest reads in only the user's edits: never Holon's own write (a peer's
\* edit that Holon rendered) as a user edit.
NoOwnWriteIngested == ingested \cap P = {}

\* No ingest runs without a persisted Base.
NoIngestWithoutBase == ~badIngest

\* No block moves across documents: a foreign id reaches the
\* shared document only once no other document holds it.
NoMoveAcrossDocuments == \A f \in Foreign : f \in doc => cut[f] = "read"

\* A hold starts only at boot: a save while Holon runs is read in,
\* unless it pastes a foreign block.
HoldOnlyAtBoot == [][(~held /\ held') => (mode = "boot" \/ HasForeign(disk'))]_vars

\* Witness of NoUserEditLost: the user undoes edits outside Holon.
NeverReverted == reverted = {}

\* Witness of NoUserEditLost: an outside edit reaches the shared document.
NeverUserEditIngested == ingested = {}

\* Witness of NoUserEditLost and HoldOnlyAtBoot: a hold is reachable.
NeverHeld == ~held

\* Witness of the swap: the boot reads a swapped-out text in.
NeverSwappedOutAtBoot == ~(mode = "boot" /\ tmpPresent /\ disk = intent /\ tmp # intent)

\* Witness of NoUserEditLost: a paste whose cut Holon read first is read in.
NeverForeignIngested == ingested \cap Foreign = {}

\* Witness of NoUserEditLost and PublishHere: a copy is read in.
NeverCopyIngested == ingested \cap Copies = {}

\* Witness of PublishHere and NoMoveAcrossDocuments: a cut is published.
NeverCutPublished == [][~(PublishHere /\ \E f \in Pasted(disk) : cut[f] = "cut")]_vars

\* Witness of PublishHere: the user publishes a paste whose cut Holon read in.
NeverPublishedAfterSourceRead ==
    [][~(PublishHere /\ \E f \in Pasted(disk) : cut[f] = "read")]_vars

\* Witness of the swap back: a second save lands during the swap back.
NeverSavedDuringSwapBack == ~swapKept
================================================================================
