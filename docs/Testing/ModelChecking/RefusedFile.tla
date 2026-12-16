---------------------------- MODULE RefusedFile ----------------------------
(***************************************************************************)
(* One page file that the user saves with text Holon cannot read, while    *)
(* the page is edited in Holon. The per-file write-back net decides from   *)
(* three facts: the text on disk, its Base and the store's text.           *)
(*                                                                         *)
(* A text is a set of edits, the user's (U) and Holon's (H), and a flag    *)
(* `bad`: the adapter refuses it. Users and Holon only add.                *)
(*                                                                         *)
(* Design selects what keeps Holon from writing over a refused text:       *)
(*   "forget" - the write runs and its effect stops; the new Base forgets  *)
(*              that the read was refused                                  *)
(*   "wait"   - the write waits for new file content                       *)
(* Not modelled: a save during Holon's write (ShareFileBase.tla).          *)
(* Not modelled: a rename of the page, which is a second file path.        *)
(***************************************************************************)
EXTENDS Naturals

CONSTANTS U, H, MaxCrash, Design

ASSUME U \cap H = {} /\ MaxCrash \in Nat /\ Design \in {"forget", "wait"}

VARIABLES
    store,      \* the edits the store holds
    disk,       \* the text of the file
    base,       \* Base.hash: the text Holon last read or wrote
    mark,       \* Base.authority: the store's text the Base goes with
    good,       \* the last text Holon read without a refusal, or wrote
    refused,    \* the notice: the file is refused
    made,       \* the edits the user saved
    undone,     \* the edits the user took back by a save of the old text
    crashes

vars == <<store, disk, base, mark, good, refused, made, undone, crashes>>

Text(edits) == [edits |-> edits, bad |-> FALSE]
Mark(kind) == [kind |-> kind, of |-> {}]
Render == [kind |-> "render", of |-> store]

Init ==
    /\ store = {} /\ disk = Text({}) /\ base = Text({}) /\ good = Text({})
    /\ mark = Render /\ refused = FALSE
    /\ made = {} /\ undone = {} /\ crashes = 0

\* Modelling choice: the user saves the file in an editor, at any time.
UserSave ==
    \E u \in U \ made, b \in BOOLEAN:
        /\ disk' = [edits |-> disk.edits \cup {u}, bad |-> b]
        /\ made' = made \cup {u}
        /\ UNCHANGED <<store, base, mark, good, refused, undone, crashes>>

\* Modelling choice: the user corrects the text Holon cannot read.
UserCorrect ==
    /\ disk.bad
    /\ disk' = Text(disk.edits)
    /\ UNCHANGED <<store, base, mark, good, refused, made, undone, crashes>>

\* Modelling choice: the user puts the old text back, byte-equal.
UserPutBack ==
    /\ disk.bad
    /\ disk' = good
    /\ undone' = undone \cup (disk.edits \ good.edits)
    /\ UNCHANGED <<store, base, mark, good, refused, made, crashes>>

\* Modelling choice: an edit in Holon, or by a peer.
HolonEdit ==
    \E h \in H \ store:
        /\ store' = store \cup {h}
        /\ UNCHANGED <<disk, base, mark, good, refused, made, undone, crashes>>

\* Models: crates/holon-filesystem/src/writeback_net.rs:disk_moved and
\* crates/holon-filesystem/src/file_sync_controller/writeback.rs:catch_up_ingest
Ingest ==
    /\ disk # base
    /\ base' = disk
    /\ refused' = disk.bad
    /\ IF disk.bad
         THEN mark' = Mark("refused-read") /\ UNCHANGED <<store, good>>
         ELSE /\ mark' = Mark("ingested")
              /\ store' = store \cup (disk.edits \ good.edits)
              /\ good' = disk
    /\ UNCHANGED <<disk, made, undone, crashes>>

\* Models: crates/holon-filesystem/src/writeback_net.rs:store_moved and
\* crates/holon-filesystem/src/file_sync_controller/writeback.rs:catch_up_write
Write ==
    /\ disk = base /\ mark # Render
    /\ Design = "wait" => mark.kind # "refused-read"
    /\ mark' = Render
    /\ IF refused /\ mark.kind = "refused-read"
         THEN UNCHANGED <<disk, base, good, refused>>
         ELSE /\ disk' = Text(store) /\ base' = Text(store) /\ good' = Text(store)
              /\ refused' = FALSE
    /\ UNCHANGED <<store, made, undone, crashes>>

\* Models: crates/holon-filesystem/src/file_sync_controller/writeback.rs:record_base
\* Holon stops and boots. The last good text persists, the notice and the
\* mark do not; the boot reads the file against the last good text.
Restart ==
    /\ crashes < MaxCrash
    /\ crashes' = crashes + 1
    /\ base' = good
    /\ mark' = Mark("ingested")
    /\ refused' = FALSE
    /\ UNCHANGED <<store, disk, good, made, undone>>

\* Modelling choice: the file waits for the user, or nothing is left to do.
Rest == UNCHANGED vars

Next == UserSave \/ UserCorrect \/ UserPutBack \/ HolonEdit \/ Ingest \/ Write
        \/ Restart \/ Rest

Spec == Init /\ [][Next]_vars /\ WF_vars(Ingest) /\ WF_vars(Write)

\* Holon never writes over a text it could not read.
RefusedTextKept == [][(Write /\ disk' # disk) => ~disk.bad]_vars

\* Every edit the user saved is in the store, in the file, or taken back.
NoUserTextLost == made \subseteq store \cup disk.edits \cup undone

\* The user is told for as long as Holon knows the refused text.
NoticeStays == (disk.bad /\ base = disk) => refused

\* Holon comes to rest, and only a refused file rests without the store's
\* text: an edit that waited is written after the correction.
WaitingEditWritten == <>[](disk = base /\ (disk.bad \/ disk.edits = store))

\* Witness of RefusedTextKept and NoticeStays: an edit waits on a refused file.
NeverEditWaits == ~(refused /\ disk.bad /\ store \ good.edits # {})

\* Witness of WaitingEditWritten: the user corrects a file that an edit waits
\* on, and the file holds both.
NeverBothSides == ~(made # {} /\ crashes = MaxCrash /\ disk = Text(U \cup H))
================================================================================
