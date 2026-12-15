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
(* of it is `doc` itself. An edit in the app reaches `doc` as a peer's     *)
(* does, before the file holds it: P stands for both.                      *)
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
(*   "defer"   - it waits for the write, then diffs against its text       *)
(* ReadDesign selects how Holon takes the text the swap moved to the temp  *)
(* path (the slot):                                                        *)
(*   "slot"    - from the file at the slot, when it has one name or is the *)
(*               file Holon read at the page. The file row keeps that      *)
(*               file's identity (`rec`) for the boot and the hold exits   *)
(*   "handle"  - from the page file opened before the swap                 *)
(*   "path"    - from any file at the slot; the boot and the hold exits    *)
(*               take only a file with one name                            *)
(*   "forget"  - as "slot", but after a refused file or a failed swap back *)
(*               Holon still takes the text from before the swap for the   *)
(*               page's                                                    *)
(*   "unread"  - as "slot", but a boot that finds the Intent in the Base   *)
(*               empties the slot without a read                           *)
(*   "unrecorded" - as "slot", but a file at the slot goes back on the     *)
(*               page also when the file row has no record                 *)
(*   "uncopied" - as "slot", but a file that is not the recorded one takes *)
(*               the place of Holon's text without a copy of that text     *)
(* ExitDesign selects which read a hold exit writes over:                  *)
(*   "read"    - the one read whose text it kept; a save after that read   *)
(*               comes out of the swap and goes back, and the hold stays   *)
(*   "reread"  - a second read of the page when the write begins           *)
(* Files have an identity: a save in place keeps the file, a save by       *)
(* rename and Holon's own write put another file at the page. With         *)
(* SecondNames the page file can have a second name on disk.               *)
(* Plant: another program puts a file at the slot, at most MaxPlant times. *)
(* With a second name the rule of a slot read refuses it. With one name    *)
(* nothing tells it from a save, so its text counts as one (`made`).       *)
(* IngestDesign selects what an ingest does with a text that differs from  *)
(* the Base:                                                               *)
(*   "replace" - the file text takes the place of the store text           *)
(*   "merge"   - the delta Base -> file text is put on the store text      *)
(* Foreign: the user edits that paste a block of another document. An      *)
(* ingest holds them until the user publishes them here: a copied or cut   *)
(* (`cut`) block is published as a new block with a fresh id, which Holon  *)
(* writes into the file; no block moves across documents. A cut that Holon *)
(* read in from the source belongs to no document: the paste is read in.   *)
(* Not modelled: deletes and moves (users only add), several files; a page *)
(* replaced between Holon's read and the swap by a file that has two names *)
(* already (refused by name, nothing is lost); a file put at the slot      *)
(* between staging and swap, which is a file put at the page; a file with  *)
(* one name put there between Holon's read of the slot and its removal; a  *)
(* page that has no file yet (its write makes no record: for the slot that *)
(* is `CommitLeavesIntent`).                                               *)
(***************************************************************************)
EXTENDS Naturals, TLC

CONSTANTS U, P, Foreign, MaxCrash, WriteDesign, WatchDesign, ReadDesign, ExitDesign, SecondNames, MaxPlant, IngestDesign

ASSUME /\ U \cap P = {}
       /\ Foreign \subseteq U
       /\ MaxCrash \in Nat
       /\ WriteDesign \in {"compare", "swap"}
       /\ WatchDesign \in {"hold", "defer"}
       /\ ReadDesign \in {"slot", "handle", "path", "forget", "unread", "unrecorded", "uncopied"}
       /\ ExitDesign \in {"read", "reread"}
       /\ SecondNames \in BOOLEAN
       /\ MaxPlant \in Nat
       /\ IngestDesign \in {"replace", "merge"}

VARIABLES
    doc,        \* the shared document (store)
    disk,       \* the text of the org file
    base,       \* the persisted Base text of the file
    hasBase,    \* a Base is persisted (FALSE: a vault from before #1634)
    intent,     \* the persisted Intent: the text Holon is writing (see `pub`)
    intentOpen, \* an Intent is open
    tmp,        \* the text at the slot
    slot,       \* the file at the slot: "none", "staged" (Holon's), "page" (it was the page), "planted"
    pageTwo,    \* the page file has a second name
    slotTwo,    \* the file at the slot has a second name
    rec,        \* where the file is that the file row names: "none" (no record), "page", "slot", "gone"
    opened,     \* where the page file is that the open write opened before its swap
    openedText, \* the text of that file once it is gone from page and slot
    got,        \* the text the open write took after its swap; in a hold exit before its write, the
                \* text the exit read at the page
    before,     \* the open Intent the write of a hold exit replaced: none or one text
    basis,      \* the text Holon last read or wrote at the page, in memory while it runs;
                \* in the write of a hold exit, the held text
    plants,     \* the files another program put at the slot
    pub,        \* an exchange of PublishHere is open: the file row has a record and no Intent is stored;
                \* `intent` is then the text being published, in memory while Holon runs
    pc,         \* Holon's write: "idle", "read" (a hold exit read and kept its texts), "rendered", "compared",
                \* "opened", "swapped", "taken", "emptied"
    mode,       \* "boot" (Holon starts, before its boot scan) or "run"
    held,       \* the file waits for the user's exit choice
    ev,         \* a watcher event is pending
    made,       \* the user edits made
    ingested,   \* every edit an ingest read in from the file
    kept,       \* the edits kept in a copy outside the vault
    swapKept,   \* a swap back kept a newer save in a copy
    putBack,    \* the peers' edits that a user put back on the page and that were not in the text Holon
                \* knew there, until the Base holds them
    ownRead,    \* the peers' edits an ingest read in that are not in putBack
    discarded,  \* the edits the user chose to discard
    reverted,   \* the edits the user undid outside Holon
    cut,        \* per foreign block: "kept" in its source, "cut" from it, the cut "read" in
    badIngest,  \* an ingest ran without a Base
    crashes

files == <<slot, pageTwo, slotTwo, rec, opened, openedText, got, before, basis, plants, pub>>
vars == <<doc, disk, base, hasBase, intent, intentOpen, tmp, files, pc, mode,
          held, ev, made, ingested, kept, swapKept, putBack, ownRead, discarded, reverted, cut, badIngest, crashes>>
history == <<made, ingested, kept, swapKept, putBack, ownRead, discarded, reverted, cut, badIngest, crashes>>

\* The text of a planted file with a second name, and of one with one name.
Planted == <<"planted", "text">>
PlantedOne == <<"planted", "one name">>

\* What Holon knows of the page after a stop: nothing.
Unknown == {<<"no", "text">>}

\* Which file is at the page and which at the slot changes a step only in these
\* settings; in the others no record is kept, for a smaller state.
FilesMatter == SecondNames \/ MaxPlant > 0 \/ ReadDesign # "slot"
Recorded(at) == IF FilesMatter THEN at ELSE "none"

\* Where a file is after the page and the slot were swapped, and after another
\* file took its place at the page or at the slot.
Swapped(at) == IF at = "page" THEN "slot" ELSE IF at = "slot" THEN "page" ELSE at
PageTaken(at) == IF at = "page" THEN "gone" ELSE at
SlotTaken(at) == IF at = "slot" THEN "gone" ELSE at

\* The rule of a slot read, where `known` is the place of the file Holon read
\* at the page.
\* Models: crates/holon-filesystem/src/fs_port.rs:read_own_file_blocking
Accepted(known) == ~slotTwo \/ (ReadDesign # "path" /\ known = "slot")

\* The slot is empty again.
SlotCleared == slot' = "none" /\ tmp' = {} /\ slotTwo' = FALSE

\* The boot that finds the Intent in the Base empties the slot without a read.
BaseUnread == ReadDesign = "unread" /\ mode = "boot" /\ hasBase /\ base = intent

\* The copy of the foreign block f, under a fresh id.
Copy(f) == <<"copy", f>>
Copies == {Copy(f) : f \in Foreign}

\* The edits a set of texts carries: a copy carries the paste it was made of.
Carried(S) == S \cup {f \in Foreign : Copy(f) \in S}

\* The foreign blocks the text pasted since the Base.
Pasted(text) == ((text \ base) \cap Foreign) \ doc

\* The text pastes a block that another document holds.
ForeignIn(text) == {f \in Pasted(text) : cut[f] # "read"}
HasForeign(text) == ForeignIn(text) # {}

\* An exchange has begun and not ended.
ExchangeOpen == intentOpen \/ pub

\* Read `from` in: the delta against a Base goes to the shared document as
\* block operations. Beside an open exchange of this session the Base stays, so an
\* edit that a user put back can be read in again after a stop.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:ingest_file
\* (the diff of the Base against the file text and its block operations).
Ingest(from, against) ==
    /\ doc' = IF IngestDesign = "replace" /\ from # against
                 THEN from
                 ELSE doc \cup (from \ against)
    /\ ingested' = ingested \cup (from \ against)
    /\ ownRead' = ownRead \cup (((from \ against) \cap P) \ putBack)
    /\ putBack' = (IF mode = "run" /\ ExchangeOpen THEN putBack ELSE {})
    /\ badIngest' = (badIngest \/ ~hasBase)

Init ==
    /\ doc = {}
    /\ disk = {}
    /\ base = {}
    /\ hasBase \in {TRUE, FALSE}
    /\ intent = {}
    /\ intentOpen = FALSE
    /\ tmp = {}
    /\ slot = "none" /\ pageTwo = FALSE /\ slotTwo = FALSE
    /\ rec = "none" /\ opened = "none" /\ openedText = {}
    /\ got = {} /\ before = {} /\ basis = Unknown /\ plants = 0 /\ pub = FALSE
    /\ pc = "idle"
    /\ mode = "boot"
    /\ held = FALSE
    /\ ev = FALSE
    /\ made = {}
    /\ ingested = {}
    /\ kept = {}
    /\ swapKept = FALSE
    /\ putBack = {}
    /\ ownRead = {}
    /\ discarded = {}
    /\ reverted = {}
    /\ cut = [f \in Foreign |-> "kept"]
    /\ badIngest = FALSE
    /\ crashes = 0

\* A user saves the file in place outside Holon, in any mode: while Holon
\* runs, while it is closed, while its write is open.
UserEdit ==
    \E u \in U \ made:
        /\ disk' = disk \cup {u}
        /\ made' = made \cup {u}
        /\ ev' = TRUE
        /\ UNCHANGED <<doc, base, hasBase, intent, intentOpen, tmp, files, pc, mode, held>>
        /\ UNCHANGED <<ingested, kept, swapKept, putBack, ownRead, discarded, reverted, cut, badIngest, crashes>>

\* The same save by an editor that writes a new file and renames it over the
\* page: the page is another file, with one name.
UserReplace ==
    /\ FilesMatter
    /\ \E u \in U \ made:
            /\ disk' = disk \cup {u}
            /\ made' = made \cup {u}
            /\ ev' = TRUE
            /\ pageTwo' = FALSE
            /\ rec' = PageTaken(rec)
            /\ opened' = PageTaken(opened)
            /\ openedText' = (IF opened = "page" THEN disk ELSE openedText)
            /\ UNCHANGED <<slot, slotTwo, got, before, basis, plants, pub>>
            /\ UNCHANGED <<doc, base, hasBase, intent, intentOpen, tmp, pc, mode, held>>
            /\ UNCHANGED <<ingested, kept, swapKept, putBack, ownRead, discarded, reverted, cut, badIngest, crashes>>

\* Another program (a backup, a clone tool) gives the page file a second name.
SecondName ==
    /\ SecondNames /\ ~pageTwo
    /\ rec = "gone" => pc \notin {"rendered", "opened"}
    /\ opened = "gone" => pc # "read"
    /\ pageTwo' = TRUE
    /\ UNCHANGED <<slot, slotTwo, rec, opened, openedText, got, before, basis, plants, pub>>
    /\ UNCHANGED <<doc, disk, base, hasBase, intent, intentOpen, tmp, pc, mode, held, ev>>
    /\ UNCHANGED history

\* Another program puts a file at the slot. The text it replaces there is that
\* program's delete, not Holon's.
Plant ==
    /\ plants < MaxPlant /\ pc # "opened"
    /\ plants' = plants + 1
    /\ slot' = "planted"
    /\ \/ slotTwo' = TRUE /\ tmp' = {Planted} /\ made' = made
       \/ pc \notin {"swapped", "taken"} /\ slotTwo' = FALSE /\ tmp' = {PlantedOne} /\ made' = made \cup {PlantedOne}
    /\ rec' = SlotTaken(rec)
    /\ opened' = SlotTaken(opened)
    /\ openedText' = (IF opened = "slot" THEN tmp ELSE openedText)
    /\ discarded' = (IF slot \in {"page", "staged"} THEN discarded \cup tmp ELSE discarded)
    /\ UNCHANGED <<pageTwo, got, before, basis, pub>>
    /\ UNCHANGED <<doc, disk, base, hasBase, intent, intentOpen, pc, mode, held, ev>>
    /\ UNCHANGED <<ingested, kept, swapKept, putBack, ownRead, reverted, cut, badIngest, crashes>>

\* The user moves the file at the slot away, as the notice that names it says. A
\* save that a failed swap back left there is then the user's copy.
MoveAway ==
    /\ slot # "none" /\ pc = "idle"
    /\ SlotCleared
    /\ rec' = SlotTaken(rec)
    /\ kept' = kept \cup (tmp \ {Planted})
    /\ UNCHANGED <<pageTwo, opened, openedText, got, before, basis, plants, pub>>
    /\ UNCHANGED <<doc, disk, base, hasBase, intent, intentOpen, pc, mode, held, ev>>
    /\ UNCHANGED <<made, ingested, swapKept, putBack, ownRead, discarded, reverted, cut, badIngest, crashes>>

\* The user takes a pasted foreign block out of the file again: the user's
\* choice, as a discard.
UserTakeOut ==
    \E f \in Pasted(disk):
        /\ disk' = disk \ {f}
        /\ discarded' = discarded \cup {f}
        /\ ev' = TRUE
        /\ UNCHANGED <<doc, base, hasBase, intent, intentOpen, tmp, files, pc, mode, held>>
        /\ UNCHANGED <<made, ingested, kept, swapKept, putBack, ownRead, reverted, cut, badIngest, crashes>>
\* The user's save puts the file back at its Base bytes: the edits since
\* are undone by the user, outside Holon.
UserRevert ==
    /\ hasBase
    /\ disk # base
    /\ disk' = base
    /\ reverted' = reverted \cup (disk \ base)
    /\ putBack' = putBack \cup (IF basis = Unknown THEN {} ELSE ((base \ disk) \cap P) \ basis)
    /\ ev' = TRUE
    /\ UNCHANGED <<doc, base, hasBase, intent, intentOpen, tmp, files, pc, mode, held>>
    /\ UNCHANGED <<made, ingested, kept, swapKept, ownRead, discarded, cut, badIngest, crashes>>
\* A user cuts a foreign block from its source document, at any time.
SourceCut ==
    \E f \in Foreign:
        /\ cut[f] = "kept"
        /\ cut' = [cut EXCEPT ![f] = "cut"]
        /\ UNCHANGED <<doc, disk, base, hasBase, intent, intentOpen, tmp, files, pc, mode, held, ev>>
        /\ UNCHANGED <<made, ingested, kept, swapKept, putBack, ownRead, discarded, reverted, badIngest, crashes>>

\* Holon reads the source's cut in, before or after the paste: the block then
\* belongs to no document.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:publish_here
\* (a paste no document holds is left to the re-read).
SourceRead ==
    \E f \in Foreign:
        /\ cut[f] = "cut"
        /\ f \notin doc
        /\ cut' = [cut EXCEPT ![f] = "read"]
        /\ UNCHANGED <<doc, disk, base, hasBase, intent, intentOpen, tmp, files, pc, mode, held, ev>>
        /\ UNCHANGED <<made, ingested, kept, swapKept, putBack, ownRead, discarded, reverted, badIngest, crashes>>

\* A peer's operation reaches the shared document.
PeerOp ==
    \E p \in P \ doc:
        /\ doc' = doc \cup {p}
        /\ UNCHANGED <<disk, base, hasBase, intent, intentOpen, tmp, files, pc, mode, held, ev>>
        /\ UNCHANGED history

\* The Base a write stores before its Intent: the text Holon last knew at the
\* page, which a refused slot read left newer than the Base.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:store_base_for
KnownBase == IF basis = Unknown THEN base ELSE basis

\* What Holon knows of the page of a held file after a write that did not land:
\* the file is as before, and beside the Intent that the write replaced only the
\* boot's rule tells Holon's text from the user's.
HeldBasis == IF before = {} THEN base ELSE Unknown

\* A write that did not land leaves the Intent that it replaced.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:write_back_or_skip_readonly
IntentPutBack ==
    /\ intentOpen' = (before # {})
    /\ intent' = UNION before
    /\ before' = {}

\* Holon records the page file it read in the file row and stores the Intent
\* (the next text): after a store change, or to normalise the text an ingest
\* read in. A file at the slot stops the write: its text may be read by nobody.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:write_back_or_skip_readonly
StartRender ==
    /\ mode = "run" /\ ~held /\ pc = "idle" /\ slot = "none" /\ ~ExchangeOpen
    /\ base' = KnownBase
    /\ intent' = doc
    /\ intentOpen' = TRUE
    /\ pc' = "rendered"
    /\ rec' = Recorded("page")
    /\ IF WriteDesign = "compare"
         THEN slot' = "staged" /\ tmp' = doc
         ELSE UNCHANGED <<slot, tmp>>
    /\ UNCHANGED <<pageTwo, slotTwo, opened, openedText, got, before, basis, plants, pub>>
    /\ UNCHANGED <<doc, disk, hasBase, mode, held, ev>>
    /\ UNCHANGED history

\* The compare of a two-step write. A changed file aborts the write; the
\* watcher reads the change in.
\* Models: crates/holon-filesystem/src/fs_port.rs:replace_via_temp
Compare ==
    /\ WriteDesign = "compare" /\ pc = "rendered"
    /\ IF disk = basis
         THEN /\ pc' = "compared"
              /\ UNCHANGED <<intent, intentOpen, tmp, slot, slotTwo, rec, ev>>
         ELSE /\ pc' = "idle"
              /\ intent' = {}
              /\ intentOpen' = FALSE
              /\ SlotCleared
              /\ rec' = "none"
              /\ ev' = TRUE
    /\ UNCHANGED <<pageTwo, opened, openedText, got, before, basis, plants, pub>>
    /\ UNCHANGED <<doc, disk, base, hasBase, mode, held>>
    /\ UNCHANGED history

\* The rename after the compare. It is not conditional: a save between
\* the compare and the rename is written over.
\* Models: crates/holon-filesystem/src/fs_port.rs:replace_via_temp
Rename ==
    /\ WriteDesign = "compare" /\ pc = "compared"
    /\ disk' = tmp
    /\ SlotCleared
    /\ pageTwo' = FALSE
    /\ rec' = "none"
    /\ base' = intent /\ hasBase' = TRUE /\ basis' = intent
    /\ intent' = {} /\ intentOpen' = FALSE
    /\ pc' = "idle"
    /\ mode' = "run" /\ held' = FALSE
    /\ ev' = TRUE
    /\ UNCHANGED <<opened, openedText, got, before, plants, pub>>
    /\ UNCHANGED doc
    /\ putBack' = {}
    /\ UNCHANGED <<made, ingested, kept, swapKept, ownRead, discarded, reverted, cut, badIngest, crashes>>

\* Holon opens the page file, then stages the Intent at the slot.
\* Models: crates/holon-filesystem/src/fs_port.rs:swap_via_temp
OpenPage ==
    /\ WriteDesign = "swap" /\ pc = "rendered" /\ slot = "none"
    /\ opened' = "page"
    /\ slot' = "staged" /\ tmp' = intent /\ slotTwo' = FALSE
    /\ pc' = "opened"
    /\ UNCHANGED <<pageTwo, rec, openedText, got, before, basis, plants, pub>>
    /\ UNCHANGED <<doc, disk, base, hasBase, intent, intentOpen, mode, held, ev>>
    /\ UNCHANGED history

\* The swap: the file gets the rendered text, the slot the file that was the
\* page. Holon's own write fires the watcher.
\* Models: crates/holon-filesystem/src/fs_port.rs:swap_via_temp
Exchange ==
    /\ WriteDesign = "swap" /\ pc = "opened"
    /\ disk' = tmp /\ tmp' = disk
    /\ slot' = "page"
    /\ pageTwo' = slotTwo /\ slotTwo' = pageTwo
    /\ rec' = Swapped(rec) /\ opened' = Swapped(opened)
    /\ pc' = "swapped"
    /\ ev' = TRUE
    /\ UNCHANGED <<openedText, got, before, basis, plants, pub>>
    /\ UNCHANGED <<doc, base, hasBase, intent, intentOpen, mode, held>>
    /\ UNCHANGED history

\* Holon takes the text the page held.
\* Models: crates/holon-filesystem/src/fs_port.rs:swap_via_temp
TakeText ==
    /\ pc = "swapped"
    /\ ReadDesign \notin {"handle", "path"} => Accepted(opened)
    /\ got' = (IF ReadDesign = "handle" /\ opened = "gone" THEN openedText ELSE tmp)
    /\ opened' = "none" /\ openedText' = {}
    /\ pc' = "taken"
    /\ UNCHANGED <<slot, pageTwo, slotTwo, rec, before, basis, plants, pub>>
    /\ UNCHANGED <<doc, disk, base, hasBase, intent, intentOpen, tmp, mode, held, ev>>
    /\ UNCHANGED history

\* The file at the slot is not the one that was the page: Holon takes nothing,
\* names the slot and writes this page no more until it is empty. The page
\* holds Holon's text; the Intent and the slot stay.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:write_back_or_skip_readonly
TakeRefused ==
    /\ pc = "swapped"
    /\ ReadDesign \notin {"handle", "path"} /\ ~Accepted(opened)
    /\ basis' = (IF pub THEN base ELSE IF ReadDesign = "forget" THEN basis ELSE intent)
    /\ opened' = "none" /\ openedText' = {}
    /\ pc' = "idle"
    /\ before' = {}
    /\ UNCHANGED <<slot, pageTwo, slotTwo, rec, got, plants, pub>>
    /\ UNCHANGED <<doc, disk, base, hasBase, intent, intentOpen, tmp, mode, held, ev>>
    /\ UNCHANGED history

\* The file system refuses the exchange, or a file came to the slot since the
\* render: the Intent goes, the file is not written, and a visible condition names
\* it. Only Holon's own file goes from the slot.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:write_back_or_skip_readonly
SwapRefused ==
    /\ WriteDesign = "swap" /\ pc \in {"rendered", "opened"}
    /\ basis' = (IF held THEN HeldBasis ELSE basis)
    /\ IntentPutBack
    /\ IF pc = "opened"
         THEN SlotCleared
         ELSE UNCHANGED <<slot, tmp, slotTwo>>
    /\ rec' = "none" /\ pub' = FALSE
    /\ opened' = "none" /\ openedText' = {}
    /\ pc' = "idle"
    /\ UNCHANGED <<pageTwo, got, plants>>
    /\ UNCHANGED <<doc, disk, base, hasBase, mode, held, ev>>
    /\ UNCHANGED <<made, ingested, kept, swapKept, putBack, ownRead, discarded, reverted, cut, badIngest, crashes>>

\* The text taken is the one the write started from: no save landed, and the
\* slot is emptied. It goes first: beside the new Base a boot could not tell the
\* old text from a save.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:swap_mount_file
\* and crates/holon-filesystem/src/file_sync_controller.rs:remove_swap_temp
EmptySlot ==
    /\ pc = "taken" /\ got = basis
    /\ SlotCleared
    /\ rec' = SlotTaken(rec)
    /\ got' = {}
    /\ pc' = "emptied"
    /\ UNCHANGED <<pageTwo, opened, openedText, before, basis, plants, pub>>
    /\ UNCHANGED <<doc, disk, base, hasBase, intent, intentOpen, mode, held, ev>>
    /\ UNCHANGED history

\* Commit the Intent as the new Base, clear the record and the Intent. The
\* write of a hold exit ends the hold.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:finish_exchange
Commit ==
    /\ pc = "emptied" /\ ~pub
    /\ base' = intent /\ hasBase' = TRUE /\ basis' = intent
    /\ intent' = {} /\ intentOpen' = FALSE
    /\ rec' = "none" /\ before' = {}
    /\ pc' = "idle"
    /\ mode' = "run" /\ held' = FALSE
    /\ UNCHANGED <<slot, tmp, slotTwo, pageTwo, opened, openedText, got, plants, pub>>
    /\ UNCHANGED <<doc, disk, ev>>
    /\ putBack' = {}
    /\ UNCHANGED <<made, ingested, kept, swapKept, ownRead, discarded, reverted, cut, badIngest, crashes>>

\* The commit of a write is cut between the row, which then has the new Base and no
\* record, and the drop of the Intent.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:finish_exchange
CommitLeavesIntent ==
    /\ pc = "emptied" /\ ~pub
    /\ base' = intent /\ hasBase' = TRUE /\ basis' = intent
    /\ rec' = "none" /\ before' = {}
    /\ pc' = "idle"
    /\ UNCHANGED <<intent, intentOpen, mode, held>>
    /\ UNCHANGED <<slot, tmp, slotTwo, pageTwo, opened, openedText, got, plants, pub>>
    /\ UNCHANGED <<doc, disk, ev>>
    /\ putBack' = putBack \ intent
    /\ UNCHANGED <<made, ingested, kept, swapKept, ownRead, discarded, reverted, cut, badIngest, crashes>>

\* A save landed before the swap: swap the user's text back, once. The Base
\* stays; the watcher reads the file in against it. When the text that comes
\* out is not the Intent, the user saved again over Holon's text: that newer
\* save goes to a kept copy, with no hold.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:swap_mount_file
SwapBack ==
    /\ pc = "taken" /\ got # basis
    /\ disk' = got
    /\ kept' = (IF disk = intent THEN kept ELSE kept \cup disk)
    /\ swapKept' = (swapKept \/ disk # intent)
    /\ basis' = (IF held THEN HeldBasis ELSE basis)
    /\ IntentPutBack
    /\ SlotCleared
    /\ pageTwo' = FALSE
    /\ rec' = "none" /\ pub' = FALSE
    /\ got' = {}
    /\ pc' = "idle"
    /\ ev' = TRUE
    /\ UNCHANGED <<opened, openedText, plants>>
    /\ UNCHANGED <<doc, base, hasBase, mode, held>>
    /\ UNCHANGED <<made, ingested, putBack, ownRead, discarded, reverted, cut, badIngest, crashes>>

\* The exchange does not end. Nothing is lost: the Intent, the record and the file
\* at the slot stay. The swap back or the removal of the slot fails, and the page
\* keeps Holon's text, which Holon knows as the page's (a published text it does
\* not: the store has none of its new blocks). The save is then in the file that was
\* the page, or in the one Holon staged for the swap back, which stands for it
\* ("page").
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:swap_mount_file
\* and crates/holon-filesystem/src/file_sync_controller.rs:write_page_file
SwapBackFails ==
    /\ pc = "taken"
    /\ basis' = (IF pub THEN base ELSE IF ReadDesign = "forget" THEN basis ELSE intent)
    /\ \/ UNCHANGED <<slot, tmp, slotTwo, rec>>
       \/ got # basis /\ slot' = "page" /\ tmp' = got /\ slotTwo' = FALSE /\ rec' = SlotTaken(rec)
    /\ got' = {}
    /\ pc' = "idle"
    /\ UNCHANGED <<disk, pageTwo, ev>>
    /\ UNCHANGED <<opened, openedText, before, plants, pub>>
    /\ UNCHANGED <<doc, base, hasBase, intent, intentOpen, mode, held>>
    /\ UNCHANGED <<made, ingested, kept, swapKept, putBack, ownRead, discarded, reverted, cut, badIngest, crashes>>

\* The swap back lands, and the copy of a newer save or the removal of the slot
\* fails: the page is as before the write, Holon's text or the newer save is at the
\* slot, and the exchange stays open.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:swap_mount_file
SwapBackLeavesSlot ==
    /\ pc = "taken" /\ got # basis
    /\ basis' = base
    /\ disk' = got /\ pageTwo' = FALSE
    /\ slot' = "staged" /\ tmp' = disk /\ slotTwo' = pageTwo
    /\ rec' = Recorded("gone")
    /\ ev' = TRUE
    /\ got' = {}
    /\ pc' = "idle"
    /\ UNCHANGED <<opened, openedText, before, plants, pub>>
    /\ UNCHANGED <<doc, base, hasBase, intent, intentOpen, mode, held>>
    /\ UNCHANGED <<made, ingested, kept, swapKept, putBack, ownRead, discarded, reverted, cut, badIngest, crashes>>

\* The text at the slot goes back on the page: the page holds the Intent and nobody
\* read a newer text of it. Without a record no exchange took place, so the text
\* was never on the page.
PutsBack ==
    /\ intentOpen /\ disk = intent /\ basis \in {Unknown, intent}
    /\ tmp \notin {intent, base} /\ ~BaseUnread
    /\ (FilesMatter /\ ReadDesign # "unrecorded") => rec # "none"

\* An open exchange with a file at the slot: at the boot and at each later write or
\* read of the page Holon ends it, first with the slot. It takes only a file with
\* one name or the recorded one; another file it names, and the exchange stays open
\* until the user moves that file. A file that goes back on the page and is not the
\* recorded one can be a save by rename or another program's file: Holon's text goes
\* to a kept copy first. A text at the slot that does not go back and is in no other
\* place goes to a kept copy. A try that fails changes nothing.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:end_exchange
EndExchange ==
    /\ pc = "idle" /\ ExchangeOpen /\ slot # "none"
    /\ Accepted(rec)
    /\ SlotCleared
    /\ IF PutsBack
         THEN /\ kept' = (IF rec = "slot" \/ ReadDesign = "uncopied" THEN kept ELSE kept \cup disk)
              /\ disk' = tmp
              /\ pageTwo' = FALSE
              /\ rec' = Recorded("gone")
              /\ basis' = (IF basis = Unknown THEN Unknown ELSE base)
              /\ ev' = TRUE
         ELSE /\ kept' = (IF tmp \in {disk, intent, base} \/ BaseUnread THEN kept ELSE kept \cup tmp)
              /\ rec' = SlotTaken(rec)
              /\ UNCHANGED <<disk, pageTwo, basis, ev>>
    /\ UNCHANGED <<opened, openedText, got, before, plants, pub>>
    /\ UNCHANGED <<doc, base, hasBase, intent, intentOpen, pc, mode, held>>
    /\ UNCHANGED <<made, ingested, swapKept, putBack, ownRead, discarded, reverted, cut, badIngest, crashes>>

\* The slot is empty: the record goes, then the Intent. The session knows which
\* text its exchange left at the page and stores it as the Base; a page that is as
\* before the write of a hold exit gets the Intent that the write replaced back.
\* After a stop only `Boot` drops an Intent. The end of an open PublishHere stores
\* what Holon read in beside it; after a stop it leaves the Base.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:end_exchange
CloseExchange ==
    /\ pc = "idle" /\ ExchangeOpen /\ slot = "none"
    /\ intentOpen => basis # Unknown
    /\ rec' = "none" /\ pub' = FALSE
    /\ IF pub
         THEN /\ base' = KnownBase
              /\ putBack' = putBack \ KnownBase
              /\ intent' = {}
              /\ UNCHANGED <<hasBase, intentOpen, before, basis>>
       ELSE IF before # {} /\ basis = base
         THEN /\ IntentPutBack
              /\ basis' = Unknown
              /\ putBack' = putBack \ base
              /\ UNCHANGED <<base, hasBase>>
         ELSE /\ base' = basis
              /\ putBack' = putBack \ basis
              /\ hasBase' = (hasBase \/ basis # base)
              /\ intent' = {}
              /\ intentOpen' = FALSE
              /\ before' = {}
              /\ UNCHANGED basis
    /\ UNCHANGED <<slot, pageTwo, slotTwo, opened, openedText, got, plants>>
    /\ UNCHANGED <<doc, disk, tmp, pc, mode, held, ev>>
    /\ UNCHANGED <<made, ingested, kept, swapKept, ownRead, discarded, reverted, cut, badIngest, crashes>>

\* A watcher event while Holon runs. Without an open write it reads the delta
\* against the text Holon last knew at the page in, also while a refused slot
\* stops the writes. With an open write, "defer" waits for its end; "hold"
\* holds a text that matches neither Intent nor Base.
\* A text with a foreign block is held in both designs. A file held for a
\* foreign block is read again: without one (the user took the paste out, or a
\* publish renamed it) the hold lifts and the text is read in. While an exchange
\* stays open beside a file at the slot, the Base and the record stay: the next
\* boot needs them for the text at the slot, which nobody read; a read that finds
\* the text Holon knows there is no ingest. A page held for an open Intent stays
\* held as long. Holon ends an exchange with an empty slot before it reads.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:on_file_changed_unpersisted
\* and crates/holon-filesystem/src/file_sync_controller.rs:foreign_id_gate
Watcher ==
    /\ mode = "run" /\ ev
    /\ WatchDesign = "defer" => pc = "idle"
    /\ ~(pc = "idle" /\ held /\ intentOpen /\ slot # "none")
    /\ ~(pc = "idle" /\ ExchangeOpen /\ slot = "none")
    /\ IF pc = "idle" /\ HasForeign(disk)
         THEN /\ held' = TRUE
              /\ ev' = FALSE
              /\ UNCHANGED <<doc, base, basis, rec, ingested, putBack, ownRead, badIngest>>
       ELSE IF pc = "idle" /\ disk = basis /\ intentOpen /\ slot # "none"
         THEN /\ ev' = FALSE
              /\ UNCHANGED <<doc, base, basis, rec, held, ingested, putBack, ownRead, badIngest>>
       ELSE IF pc = "idle"
         THEN /\ Ingest(disk, basis)
              /\ base' = (IF ExchangeOpen THEN base ELSE disk)
              /\ rec' = (IF ExchangeOpen THEN rec ELSE "none")
              /\ basis' = disk
              /\ ev' = FALSE
              /\ held' = FALSE
         ELSE /\ IF disk \in {intent, base}
                   THEN UNCHANGED held
                   ELSE held' = TRUE
              /\ ev' = FALSE
              /\ UNCHANGED <<doc, base, basis, rec, ingested, putBack, ownRead, badIngest>>
    /\ UNCHANGED <<disk, hasBase, intent, intentOpen, tmp, pc, mode>>
    /\ UNCHANGED <<slot, pageTwo, slotTwo, opened, openedText, got, before, plants, pub>>
    /\ UNCHANGED <<made, kept, swapKept, discarded, reverted, cut, crashes>>

\* Holon stops at any step. The files, the Intent, the Base and the record
\* persist; the write in flight, the pending event and the hold do not.
Crash ==
    /\ mode = "run" \/ held \/ pc # "idle"
    /\ crashes < MaxCrash
    /\ crashes' = crashes + 1
    /\ mode' = "boot"
    /\ pc' = "idle"
    /\ ev' = FALSE
    /\ held' = FALSE
    /\ opened' = "none" /\ openedText' = {} /\ got' = {} /\ before' = {} /\ basis' = Unknown
    /\ UNCHANGED <<slot, pageTwo, slotTwo, rec, plants, pub>>
    /\ intent' = (IF intentOpen THEN intent ELSE {})
    /\ UNCHANGED <<doc, disk, base, hasBase, intentOpen, tmp>>
    /\ UNCHANGED <<made, ingested, kept, swapKept, putBack, ownRead, discarded, reverted, cut, badIngest>>

\* The boot scan of the file. An Intent open after a stop: the Base is the Intent
\* already (drop it, then scan), the file holds it (own write, commit) or the Base
\* (no change). Else a newer text stands on the Base or on the Intent, block by
\* block: a block that holds the Intent's text has it from Holon, and the rest is
\* the user's. Where the user edited a block that Holon changed the boot cannot
\* tell, and holds. No edit here shows that case, so both steps are possible. No
\* Base: a file that equals the render becomes the Base, else the boot holds; never
\* an ingest against an empty Base. Else the delta Base -> file is read in. A held
\* file is scanned again: the hold lifts only where the scan reads it in.
\* A foreign-id hold ends the boot; the boot's scan may read the held file
\* again, and so may the watcher.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:end_exchanges_of_the_last_run
\* and crates/holon-filesystem/src/file_sync_controller.rs:mount_base_gate
Boot ==
    /\ mode = "boot" \/ (held /\ HasForeign(disk))
    /\ pc = "idle"
    /\ intentOpen => (slot = "none" /\ basis = Unknown)
    /\ pub => mode = "run"
    /\ ev' = FALSE
    /\ CASE intentOpen ->
             (CASE hasBase /\ base = intent ->
                     /\ intent' = {}
                     /\ intentOpen' = FALSE
                     /\ rec' = "none"
                     /\ UNCHANGED <<doc, base, hasBase, basis, mode, held, ingested, putBack, ownRead, badIngest>>
                [] disk = intent /\ ~(hasBase /\ base = intent) ->
                     /\ base' = intent
                     /\ hasBase' = TRUE
                     /\ basis' = intent
                     /\ intent' = {}
                     /\ intentOpen' = FALSE
                     /\ mode' = "run"
                     /\ rec' = "none"
                     /\ held' = FALSE
                     /\ putBack' = {}
                     /\ UNCHANGED <<doc, ingested, ownRead, badIngest>>
                [] hasBase /\ disk = base /\ base # intent ->
                     /\ basis' = base
                     /\ intent' = {}
                     /\ intentOpen' = FALSE
                     /\ mode' = "run"
                     /\ held' = FALSE
                     /\ rec' = "none"
                     /\ UNCHANGED <<doc, base, hasBase, ingested, putBack, ownRead, badIngest>>
                [] OTHER ->
                     \/ /\ held' = TRUE
                        /\ UNCHANGED <<doc, base, hasBase, basis, rec, intent, intentOpen, mode, ingested, putBack, ownRead, badIngest>>
                     \/ /\ hasBase /\ ~HasForeign(disk)
                        /\ Ingest(disk, base \cup (intent \cap disk))
                        /\ base' = disk
                        /\ basis' = disk
                        /\ intent' = {}
                        /\ intentOpen' = FALSE
                        /\ rec' = "none"
                        /\ mode' = "run"
                        /\ held' = FALSE
                        /\ UNCHANGED hasBase)
         [] ~intentOpen /\ ~hasBase ->
              IF disk = doc
                THEN /\ base' = disk
                     /\ hasBase' = TRUE
                     /\ basis' = disk
                     /\ rec' = "none"
                     /\ mode' = "run"
                     /\ held' = FALSE
                     /\ putBack' = {}
                     /\ UNCHANGED <<doc, intent, intentOpen, ingested, ownRead, badIngest>>
                ELSE /\ held' = TRUE
                     /\ UNCHANGED <<doc, base, hasBase, basis, rec, intent, intentOpen, mode, ingested, putBack, ownRead, badIngest>>
         [] ~intentOpen /\ hasBase /\ HasForeign(disk) ->
              /\ held' = TRUE
              /\ mode' = "run"
              /\ basis' = base
              /\ UNCHANGED <<doc, base, hasBase, rec, intent, intentOpen, ingested, putBack, ownRead, badIngest>>
         [] OTHER ->
              /\ Ingest(disk, base)
              /\ base' = disk
              /\ basis' = disk
              /\ rec' = "none"
              /\ mode' = "run"
              /\ held' = FALSE
              /\ UNCHANGED <<hasBase, intent, intentOpen>>
    /\ before' = {}
    /\ UNCHANGED <<disk, tmp, pc>>
    /\ UNCHANGED <<slot, pageTwo, slotTwo, opened, openedText, got, plants, pub>>
    /\ UNCHANGED <<made, kept, swapKept, discarded, reverted, cut, crashes>>

\* The exit of a hold, first step: one read of the page gives the text to keep
\* and the text the write starts from (`got`). The text at the slot is kept,
\* then the slot is emptied for the write. A file at the slot that the rule
\* refuses stops the exit.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:exit_hold
ExitRead ==
    /\ held /\ pc = "idle"
    /\ Accepted(rec)
    /\ got' = disk
    /\ opened' = "page"
    /\ SlotCleared
    /\ rec' = SlotTaken(rec)
    /\ pc' = "read"
    /\ UNCHANGED <<pageTwo, openedText, before, basis, plants, pub>>
    /\ UNCHANGED <<doc, disk, base, hasBase, intent, intentOpen, mode, held, ev>>
    /\ UNCHANGED <<swapKept, putBack, ownRead, made, ingested, reverted, cut, badIngest, crashes>>

\* The user gives up the text of the page; the text at the slot, which no
\* program showed, is kept.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:exit_hold
DiscardFileEdit ==
    /\ ExitRead
    /\ discarded' = discarded \cup (disk \ doc)
    /\ kept' = kept \cup tmp

\* Models: crates/holon-filesystem/src/file_sync_controller.rs:exit_hold
KeepCopy ==
    /\ ExitRead
    /\ kept' = kept \cup disk \cup tmp
    /\ UNCHANGED discarded

\* The exit's second step: the write of the render over the text it read. The
\* hold ends when that write commits. An exchange that was open ends first, as in
\* `CloseExchange`. A file put at the slot since the first step stops the write, and
\* the hold stays.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:write_back_or_skip_readonly
WriteExit ==
    /\ pc = "read"
    /\ got' = {}
    /\ opened' = "none" /\ openedText' = {}
    /\ IF slot # "none"
         THEN /\ pc' = "idle"
              /\ UNCHANGED <<slot, tmp, slotTwo, rec, before, basis, pub, base, intent, intentOpen>>
         ELSE /\ base' = KnownBase
              /\ before' = (IF intentOpen /\ basis = Unknown THEN {intent} ELSE IF basis = base THEN before ELSE {})
              /\ pub' = FALSE
              /\ intent' = doc
              /\ intentOpen' = TRUE
              /\ basis' = (IF ExitDesign = "reread" THEN disk ELSE got)
              /\ rec' = Recorded(opened)
              /\ pc' = "rendered"
              /\ IF WriteDesign = "compare"
                   THEN slot' = "staged" /\ tmp' = doc /\ slotTwo' = FALSE
                   ELSE UNCHANGED <<slot, tmp, slotTwo>>
    /\ UNCHANGED <<pageTwo, plants>>
    /\ UNCHANGED <<doc, disk, hasBase, mode, held, ev>>
    /\ UNCHANGED history

\* "Publish it here": a foreign block another
\* document holds, copied or cut, is renamed to a fresh id in the file. The
\* Base stays: the watcher reads the file in as an ordinary edit, and so a
\* paste whose cut was read in: with no other paste nothing is written.
\* The store does not know the published text, so no Intent is stored: the record
\* in the file row is the mark of the open exchange.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:publish_here
PublishHere ==
    /\ held /\ hasBase /\ pc = "idle" /\ ~ExchangeOpen /\ slot = "none" /\ Pasted(disk) # {}
    /\ IF ForeignIn(disk) = {}
         THEN /\ held' = FALSE
              /\ mode' = "run"
              /\ ev' = TRUE
              /\ basis' = base
              /\ UNCHANGED <<slot, tmp, intent, rec, opened, pub, pc>>
         ELSE /\ basis' = disk
              /\ intent' = (disk \ ForeignIn(disk)) \cup {Copy(f) : f \in ForeignIn(disk)}
              /\ slot' = "staged"
              /\ tmp' = intent'
              /\ rec' = Recorded("page")
              /\ opened' = "page"
              /\ pub' = TRUE
              /\ pc' = "opened"
              /\ UNCHANGED <<held, mode, ev>>
    /\ UNCHANGED <<slotTwo, pageTwo, openedText, got, before, plants>>
    /\ UNCHANGED <<doc, disk, base, hasBase, intentOpen>>
    /\ UNCHANGED <<made, ingested, kept, swapKept, putBack, ownRead, discarded, reverted, cut, badIngest, crashes>>

\* The publish landed and its slot is empty: the record goes, and the watcher reads
\* the page in against the Base.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:publish_here
PublishDone ==
    /\ pc = "emptied" /\ pub
    /\ pub' = FALSE /\ rec' = "none" /\ intent' = {}
    /\ basis' = base
    /\ held' = FALSE /\ mode' = "run" /\ ev' = TRUE
    /\ pc' = "idle"
    /\ UNCHANGED <<slot, pageTwo, slotTwo, opened, openedText, got, before, plants>>
    /\ UNCHANGED <<doc, disk, base, hasBase, intentOpen, tmp>>
    /\ UNCHANGED history

\* Nothing is owed: the file holds the render, no write and no event is open.
Quiescent ==
    /\ mode = "run" /\ ~held /\ pc = "idle" /\ ~ExchangeOpen /\ slot = "none" /\ ~ev
    /\ disk = doc /\ base = doc

Done == Quiescent /\ UNCHANGED vars

Next ==
    \/ UserEdit
    \/ UserReplace
    \/ SecondName
    \/ Plant
    \/ MoveAway
    \/ UserTakeOut
    \/ UserRevert
    \/ SourceCut
    \/ SourceRead
    \/ PeerOp
    \/ StartRender
    \/ Compare
    \/ Rename
    \/ OpenPage
    \/ Exchange
    \/ TakeText
    \/ TakeRefused
    \/ SwapRefused
    \/ EmptySlot
    \/ Commit
    \/ CommitLeavesIntent
    \/ SwapBack
    \/ SwapBackFails
    \/ SwapBackLeavesSlot
    \/ EndExchange
    \/ CloseExchange
    \/ Watcher
    \/ Crash
    \/ Boot
    \/ DiscardFileEdit
    \/ KeepCopy
    \/ WriteExit
    \/ PublishHere
    \/ PublishDone
    \/ Done

Spec == Init /\ [][Next]_vars

\* For a smaller search. No step reads where an edit went once it is in no file:
\* NoUserEditLost reads only the union, and the step that NoSilentReplacement is
\* about adds the text it needs to `kept` itself.
View == <<doc, disk, base, hasBase, intent, intentOpen, tmp, files, pc, mode, held, ev, made,
          ((kept \cup discarded \cup reverted) \ doc) \ P, putBack, ownRead, cut, badIngest, crashes>>
Sym == Permutations(U \ Foreign) \cup Permutations(P)

TypeOK ==
    /\ {doc, disk, base, reverted, intent, tmp, got, basis, openedText} \subseteq
         SUBSET (U \cup P \cup Copies \cup {Planted, PlantedOne}) \cup {Unknown}
    /\ pc \in {"idle", "read", "rendered", "compared", "opened", "swapped", "taken", "emptied"}
    /\ slot \in {"none", "staged", "page", "planted"}
    /\ rec \in {"none", "page", "slot", "gone"} /\ opened \in {"none", "page", "slot", "gone"}
    /\ plants \in 0..MaxPlant
    /\ pub \in BOOLEAN /\ ~(pub /\ intentOpen)
    /\ mode \in {"boot", "run"}
    /\ before \in {{}} \cup {{b} : b \in SUBSET (U \cup P \cup Copies \cup {Planted, PlantedOne})}
    /\ cut \in [Foreign -> {"kept", "cut", "read"}]

\* Every edit a user made is in the shared document, in the file, at the slot,
\* in a copy the user kept, or discarded by the user's choice.
NoUserEditLost == made \subseteq Carried(doc \cup disk \cup tmp \cup got \cup kept \cup discarded \cup reverted)

\* No text of a planted file with a second name gets into the document, the page or a
\* kept copy.
NoPlantedTextRead == Planted \notin doc \cup disk \cup kept \cup got

\* A text at the slot takes the place of Holon's text on the page only after an
\* exchange, and when it is not in the recorded file Holon's text is in a kept copy.
NoSilentReplacement ==
    [][(EndExchange /\ disk' # disk) => (rec # "none" /\ (rec = "slot" \/ disk \subseteq kept'))]_vars

\* The file that was the page is never refused at the slot, whatever the number
\* of its names: not by the write that swapped it out, not by a boot, not by a
\* hold exit.
OldPageNeverRefused ==
    /\ slot = "page" => Accepted(rec)
    /\ (slot = "page" /\ pc = "swapped") => Accepted(opened)

\* An ingest reads in only the user's edits: never Holon's own write (a peer's
\* edit that Holon rendered) as a user edit.
\* An edit that a user took out and, once Holon had read that in, put back is the
\* user's. Not covered: a block that a peer deleted (users and peers only add),
\* several versions of one block (an edit has one), a user's edit that the user
\* discarded (see NeverDiscardedEditBack), and a stop between a read beside an
\* open PublishHere and the end of it: the boot reads the same edit a second time.
NoOwnWriteIngested == ownRead = {}

\* The part of NoOwnWriteIngested that the read of a held page breaks, for the
\* designs that break both parts.
NoOwnWriteIngestedInHold == [][held => ownRead' = ownRead]_vars

\* An exchange ends only when the persisted Base is the text Holon knows at the page:
\* the open exchange is the only other proof of what Holon wrote or read in.
OpenIntentResolvedFirst ==
    [][(ExchangeOpen /\ ~ExchangeOpen' /\ basis' # Unknown) => base' = basis']_vars

\* No step takes an edit out of the shared document: an app or peer edit that
\* the file does not hold yet survives the ingest of an outside edit.
NoStoreEditLost == [][doc \subseteq doc']_vars

\* Witness of NoStoreEditLost: an outside edit is read in while the shared
\* document holds an edit that the file does not.
NeverIngestedOverUnwritten ==
    [][~(ingested' # ingested /\ (doc \cap P) \ disk # {})]_vars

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
NeverSwappedOutAtBoot == ~(mode = "boot" /\ slot = "page" /\ disk = intent /\ tmp # intent)

\* Witness of OldPageNeverRefused: a boot takes the text of an old page file that
\* has two names.
NeverTwoNamesAtBoot == [][~(EndExchange /\ mode = "boot" /\ ~held /\ slot = "page" /\ slotTwo)]_vars

\* Witness of NoPlantedTextRead: an open write refuses a planted file.
NeverPlantRefused == [][~TakeRefused]_vars

\* Witness of NoUserEditLost: an outside edit is read in while a refused file at
\* the slot stops the writes of the page.
NeverIngestedWhileStopped == [][~(Watcher /\ intentOpen /\ slot = "planted" /\ ingested' # ingested)]_vars

\* Witness of OldPageNeverRefused: a boot after a crash in the write of a hold
\* exit finds the held text at the slot.
NeverExitCrashed == [][~(Crash /\ held /\ pc = "swapped")]_vars

\* Witness of NoUserEditLost: Holon stops when the slot is empty and the Base is
\* still the old text, and the user saved in between.
NeverStoppedAfterSlotEmptied == [][~(Crash /\ pc = "emptied" /\ disk # intent)]_vars

\* Witness of NoUserEditLost: a save after the read of a hold exit comes out of
\* the swap and goes back, and the hold stays.
NeverSavedAfterExitRead == [][~(SwapBack /\ held)]_vars

\* Witness of NoUserEditLost: a paste whose cut Holon read first is read in.
NeverForeignIngested == ingested \cap Foreign = {}

\* Witness of NoUserEditLost and PublishHere: a copy is read in.
NeverCopyIngested == ingested \cap Copies = {}

\* Witness of PublishHere and NoMoveAcrossDocuments: a cut is published.
NeverCutPublished == [][~(Exchange /\ pub /\ \E f \in Pasted(disk) : cut[f] = "cut")]_vars

\* Witness of PublishHere: the user publishes a paste whose cut Holon read in.
NeverPublishedAfterSourceRead ==
    [][~(PublishHere /\ \E f \in Pasted(disk) : cut[f] = "read")]_vars

\* Witness of the swap back: a second save lands during the swap back.
NeverSavedDuringSwapBack == ~swapKept

\* Witness of NoOwnWriteIngested: a swap back fails.
NeverSwapBackFailed == [][~(SwapBackFails /\ got # basis)]_vars

\* Witness of NoOwnWriteIngested: Holon stops after the swap back of a hold exit
\* failed.
NeverFailedExitStopped == [][~(Crash /\ held /\ pc = "idle" /\ slot = "page" /\ intentOpen)]_vars

\* Witness of NoOwnWriteIngested: the boot tells Holon's own text from the user's
\* edit in one page, and reads only the edit in.
NeverOwnTextToldAtBoot ==
    [][~(Boot /\ intentOpen /\ ingested' # ingested /\ (disk \ base) \cap P # {})]_vars

\* Witness of NoOwnWriteIngested: the user puts a peer's edit back on the page.
NeverPutBackRead == [][~((ingested' \ ingested) \cap P # {} /\ ownRead' = ownRead)]_vars

\* What NoOwnWriteIngested does not cover: Holon stops in a hold exit before its
\* write, and the next boot reads the discarded edit in.
NeverDiscardedEditBack == [][((ingested' \ ingested) \cap discarded) = {}]_vars

\* Witnesses of NoUserEditLost: a later try puts the save back on the page, of
\* a held page too, or keeps it in a copy beside a newer text, in the same session
\* or at the boot.
NeverPutBackLater == [][~(EndExchange /\ mode = "run" /\ ~held /\ disk' # disk)]_vars
NeverPutBackInHold == [][~(EndExchange /\ held /\ disk' # disk)]_vars
NeverKeptLater == [][~(EndExchange /\ mode = "run" /\ intentOpen /\ disk # intent /\ basis = intent /\ kept' # kept)]_vars
NeverKeptAtBoot == [][~(EndExchange /\ mode = "boot" /\ ~held /\ intentOpen /\ disk' = disk /\ kept' # kept)]_vars

\* Witnesses of NoSilentReplacement: a file at the slot without a record; a save by
\* rename and another program's file at the slot of an exchange whose record stands.
NeverUnrecordedAtSlot == [][~(EndExchange /\ rec = "none" /\ slot = "planted" /\ disk = intent /\ kept' # kept)]_vars
NeverRenamedSavePutBack == [][~(EndExchange /\ slot = "page" /\ rec = "gone" /\ disk' # disk)]_vars
NeverOtherFilePutBack == [][~(EndExchange /\ slot = "planted" /\ disk' # disk)]_vars

\* Witness of NoUserEditLost: the swap back lands, and a newer save stays at the slot.
NeverNewerSaveAtSlot == [][~(SwapBackLeavesSlot /\ disk # intent)]_vars

\* Witness of NoOwnWriteIngested: the boot reads a newer text in beside an Intent.
NeverReadBesideIntent == [][~(Boot /\ intentOpen /\ ingested' # ingested)]_vars

\* Witness of NoUserEditLost: a stop leaves an exchange of PublishHere open with the
\* held text at the slot, and the next boot ends it.
NeverPublishEndedAtBoot == [][~(EndExchange /\ pub /\ mode = "boot" /\ slot = "page")]_vars

\* Witness of NoPlantedTextRead: the user moves a refused file away, and the exchange
\* ends in the same session.
NeverEndedAfterMove == [][~(CloseExchange /\ mode = "run" /\ plants > 0)]_vars
================================================================================
