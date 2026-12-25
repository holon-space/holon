---------------------------- MODULE RefusedFile ----------------------------
(***************************************************************************)
(* One page file that the user saves with text Holon cannot read, while    *)
(* the page is edited in Holon. The per-file write-back net decides from   *)
(* three facts: the text on disk, its Base and the store's text.           *)
(*                                                                         *)
(* A text is a set of edits, the user's (U) and Holon's (H), and a flag    *)
(* `bad`: the adapter refuses it. Users and Holon only add, but the user   *)
(* may delete an edit of Deletes in the file, Holon may delete an edit of  *)
(* Drops in the store, and Holon may make a deleted edit again.            *)
(*                                                                         *)
(* Design selects what keeps Holon from writing over a refused text:       *)
(*   "forget" - the write runs and its effect stops; the new Base forgets  *)
(*              that the read was refused                                  *)
(*   "wait"   - the write waits for new file content                       *)
(* The page can become a line of another page. Its old file stays, and     *)
(* Holon takes nothing from it and writes nothing to it. Line selects what *)
(* a read of that file leaves:                                             *)
(*   "loops"  - the mark of a page, which asks for a write                 *)
(*   "rests"  - the mark of the store, which asks for nothing              *)
(* Stuck is a page whose reads take nothing, for any other reason.         *)
(*                                                                         *)
(* One pass runs the nets of all pages, and it takes the next change of    *)
(* another page (`other`) and the next report of the file watcher only     *)
(* when it is quiet. Aside: a read, or a write that only asked for another *)
(* read, is not done again for the same text of the file and of the store. *)
(* Kept is what a page that is set aside keeps: the "page", so that the    *)
(* next read takes the present text, or the "text" of that moment.         *)
(* Again: a line that is a page again "asks" for one write of the store's  *)
(* text, or is "silent" and trusts the mark that the line left.            *)
(* Records: the Base of a refused text is the text that was refused (the   *)
(* "read" one), or the one of the disk read before it (the "seen" one).    *)
(* LineTried: a read for a line that rests counts as a try of its page.     *)
(* The net knows the store's text as Holon last rendered it. AfterRead:    *)
(* the text of a read "replaces" that knowledge, or Holon "keeps" the text *)
(* of the last render although the read changed the store.                 *)
(* Holon tells of a deletion after it is in the store. A write that would  *)
(* take an edit out of the file before that is refused. Refusal is what    *)
(* the refusal leaves:                                                     *)
(*   "settled" - the mark of the store, which asks for nothing             *)
(*   "marked"  - the write stays due, but not for the same two texts       *)
(*   "due"     - the write stays due, but not for the same two texts and   *)
(*               the same deletions told                                   *)
(* A read beside the net (at a start, or for a new name) takes the text of *)
(* the file in while a render waits for its write. Outside is what such a  *)
(* read leaves of that render:                                             *)
(*   "none"    - there is no such read                                     *)
(*   "kept"    - the render, which lacks the text of the file              *)
(*   "settled" - nothing, and the mark of the store, which asks for nothing*)
(*   "dropped" - nothing, and the write stays due, with the store's text   *)
(* The disk can refuse a write MaxFull times for a while. The same write   *)
(* then waits for its next try. MarkMoves: the store's text as Holon       *)
(* renders it for a write is known "first", also when the write fails, or  *)
(* only "after" a write.                                                   *)
(* Not modelled: a deletion in Holon beside a restart.                     *)
(* Not modelled: a save during Holon's write (ShareFileBase.tla).          *)
(* Not modelled: a rename of the page, which is a second file path.        *)
(* Not modelled: a read or a write that never returns.                     *)
(***************************************************************************)
EXTENDS Naturals

CONSTANTS U, H, MaxCrash, Design, MaxTurns, Line, Stuck, Aside, Kept,
          Again, Records, LineTried, Deletes, AfterRead, Drops, Refusal,
          Outside, MaxFull, MarkMoves

ASSUME U \cap H = {} /\ MaxCrash \in Nat /\ Design \in {"forget", "wait"}
       /\ MaxTurns \in Nat /\ Line \in {"loops", "rests"}
       /\ Stuck \in BOOLEAN /\ Aside \in BOOLEAN /\ Kept \in {"page", "text"}
       /\ Again \in {"asks", "silent"}
       /\ Records \in {"read", "seen"} /\ LineTried \in BOOLEAN
       /\ Deletes \subseteq H /\ AfterRead \in {"replaces", "keeps"}
       /\ Drops \subseteq H /\ (Drops # {} => MaxCrash = 0)
       /\ Refusal \in {"settled", "marked", "due"}
       /\ Outside \in {"none", "kept", "settled", "dropped"}
       /\ (Outside # "none" => Drops = {} /\ MaxTurns = 0)
       /\ MaxFull \in Nat /\ MarkMoves \in {"first", "after"}

VARIABLES
    store,      \* the edits the store holds
    disk,       \* the text of the file
    base,       \* Base.hash: the text Holon last read or wrote
    known,      \* Authority: the store's text as Holon last rendered it
    mark,       \* Base.authority: the store's text the Base goes with
    good,       \* the last text Holon read without a refusal, or wrote
    refused,    \* the notice: the file is refused
    made,       \* the edits the user saved
    undone,     \* the edits the user took back by a save of the old text
    deleted,    \* the edits of Holon that the user deleted in the file
    crashes,
    page,       \* the block is a page, not a line of another page
    turns,      \* how often the block changed between page and line
    seen,       \* OnDisk: the text the last read of the file gave
    unread,     \* DiskChanged: "no", or who asked for the read
    unreported, \* the watcher has a change that the pass did not take
    tried,      \* the last pair of texts of a finished read, and of a write
                \* that asked for another read
    other,      \* a change of another page waits for the pass
    saves,      \* the number of saves of the file
    took,       \* the save that Holon read in last
    kept,       \* the text a page set aside keeps, when Kept = "text"
    dropped,    \* the edits that Holon deleted
    untold,     \* those of them that Holon has not told yet
    grounds,    \* those told since the last write
    vetoed,     \* what the last refused write goes with
    owed,       \* the render that waits for its write, when Outside # "none"
    waits,      \* the pair of texts of a failed write that waits
    full,       \* the disk refuses each write
    fills       \* how often the disk was full

file == <<disk, made, undone, deleted, saves, unreported>>
block == <<page, turns>>
deletion == <<dropped, untold, grounds>>
diskfull == <<full, fills>>
later == <<owed, waits, diskfull>>
vars == <<store, known, base, mark, good, refused, crashes, seen, unread, tried,
          other, took, kept, vetoed, later, deletion, file, block>>

Text(edits) == [edits |-> edits, bad |-> FALSE]
Mark(kind) == [kind |-> kind, of |-> {}]
Rendered(edits) == [kind |-> "render", of |-> edits]
Render == Rendered(known)
Pair == [file |-> seen, store |-> known]
NothingTried == [read |-> {}, write |-> {}]

ReadIn == unread = "no" /\ seen # base
WriteOut == /\ unread = "no" /\ seen = base /\ mark # Render
            /\ Design = "wait" => mark.kind # "refused-read"
ReadInAside == Aside /\ ReadIn /\ Pair \in tried.read
WriteOutAside == Aside /\ WriteOut /\ Pair \in tried.write
SetAside == ReadInAside \/ WriteOutAside
VetoOf(text, edits) == [file |-> text, store |-> edits,
                        told |-> IF Refusal = "due" THEN grounds ELSE {}]
WriteVetoed == WriteOut /\ VetoOf(seen, known) \in vetoed
Waiting == Pair \in waits
OwedAs(edits) == IF Outside = "none" THEN {} ELSE {edits}

\* The pass has nothing to do for this page.
Quiet == /\ unread = "no" /\ (ReadIn => ReadInAside)
         /\ (WriteOut => WriteOutAside \/ WriteVetoed \/ Waiting)

Init ==
    /\ store = {} /\ known = {} /\ disk = Text({}) /\ base = Text({}) /\ good = Text({})
    /\ mark = Render /\ refused = FALSE
    /\ made = {} /\ undone = {} /\ deleted = {} /\ crashes = 0
    /\ page = TRUE /\ turns = 0 /\ seen = Text({}) /\ unread = "no"
    /\ unreported = FALSE /\ tried = NothingTried /\ other = FALSE
    /\ saves = 0 /\ took = 0 /\ kept = {}
    /\ dropped = {} /\ untold = {} /\ grounds = {} /\ vetoed = {}
    /\ owed = {} /\ waits = {} /\ full = FALSE /\ fills = 0

Saved == saves' = saves + 1 /\ unreported' = TRUE
NetUnchanged == UNCHANGED <<known, base, mark, good, refused, crashes, seen, unread,
                            tried, other, took, kept, vetoed, later>>

\* Modelling choice: the user saves the file in an editor, at any time.
UserSave ==
    \E u \in U \ made, b \in BOOLEAN:
        /\ disk' = [edits |-> disk.edits \cup {u}, bad |-> b]
        /\ made' = made \cup {u}
        /\ Saved /\ NetUnchanged /\ UNCHANGED <<store, undone, deleted, deletion, block>>

\* Modelling choice: the user corrects the text Holon cannot read.
UserCorrect ==
    /\ disk.bad
    /\ disk' = Text(disk.edits)
    /\ Saved /\ NetUnchanged
    /\ UNCHANGED <<store, made, undone, deleted, deletion, block>>

\* Modelling choice: the user puts the old text back, byte-equal.
UserPutBack ==
    /\ disk.bad
    /\ disk' = good
    /\ undone' = undone \cup (disk.edits \ good.edits)
    /\ Saved /\ NetUnchanged /\ UNCHANGED <<store, made, deleted, deletion, block>>

\* Modelling choice: the user deletes an edit of Holon in the file, once.
UserDelete ==
    \E h \in (Deletes \cap disk.edits) \ deleted:
        /\ disk' = [disk EXCEPT !.edits = @ \ {h}]
        /\ deleted' = deleted \cup {h}
        /\ Saved /\ NetUnchanged /\ UNCHANGED <<store, made, undone, deletion, block>>

\* Models: crates/holon-filesystem/src/file_sync_controller/writeback.rs:owe_render
\* Holon renders the store's text of the page after a change of the store.
Echo ==
    /\ page /\ Quiet /\ known # store
    /\ known' = store /\ owed' = OwedAs(store)
    /\ UNCHANGED <<store, base, mark, good, refused, crashes, seen, unread,
                   tried, other, took, kept, vetoed, waits, diskfull,
                   deletion, file, block>>

\* Modelling choice: an edit in Holon, or by a peer.
HolonEdit ==
    /\ page
    /\ \E h \in H \ store:
        /\ store' = store \cup {h}
        /\ untold' = untold \ {h} /\ grounds' = grounds \ {h}
        /\ NetUnchanged /\ UNCHANGED <<dropped, file, block>>

\* Modelling choice: an edit is deleted in Holon, or by a peer, once.
HolonDelete ==
    /\ page
    /\ \E h \in (Drops \cap store) \ dropped:
        /\ store' = store \ {h}
        /\ dropped' = dropped \cup {h} /\ untold' = untold \cup {h}
        /\ NetUnchanged /\ UNCHANGED <<grounds, file, block>>

\* Models: crates/holon-filesystem/src/file_sync_controller/writeback.rs:owe_render
\* The pass takes the event of a deletion, and renders the store's text.
Tell ==
    /\ Quiet
    /\ \E h \in untold:
        /\ untold' = untold \ {h} /\ grounds' = grounds \cup {h}
        /\ known' = store /\ owed' = OwedAs(store)
        /\ UNCHANGED <<store, base, mark, good, refused, crashes, seen, unread,
                       tried, other, took, kept, vetoed, waits, diskfull, dropped, file, block>>

\* Modelling choice: the user makes the page a line of another page.
MakeLine ==
    /\ page /\ turns < MaxTurns
    /\ page' = FALSE /\ turns' = turns + 1
    /\ NetUnchanged /\ UNCHANGED <<store, deletion, file>>

\* Modelling choice: the user makes the line a page again; Holon asks for a
\* read of its file.
MakePage ==
    /\ ~page /\ turns < MaxTurns
    /\ page' = TRUE /\ turns' = turns + 1
    /\ unread' = IF unread = "no" THEN "own" ELSE unread
    /\ mark' = IF Again = "asks" /\ mark.kind # "refused-read"
               THEN Mark("ingested") ELSE mark
    /\ UNCHANGED <<store, known, base, good, refused, crashes, seen, tried,
                   other, took, kept, vetoed, later, deletion, file>>

\* Models: crates/holon-filesystem/src/file_sync_controller.rs:on_file_changed
\* The pass takes the next change of the file from the watcher.
Report ==
    /\ unreported /\ Quiet
    /\ unreported' = FALSE /\ unread' = "outside"
    /\ UNCHANGED <<store, known, base, mark, good, refused, crashes, seen, tried,
                   other, took, kept, vetoed, later, deletion, disk, made, undone, deleted, saves,
                   block>>

\* Models: crates/holon-filesystem/src/file_sync_controller/writeback.rs:read_disk
\* A change from outside forgets what was tried; a read that Holon's own
\* write asked for does not.
ReadDisk ==
    /\ unread # "no"
    /\ seen' = disk /\ unread' = "no"
    /\ tried' = IF unread = "outside" THEN NothingTried ELSE tried
    /\ UNCHANGED <<store, known, base, mark, good, refused, crashes, other, took,
                   kept, vetoed, later,
                   deletion, file, block>>

\* Modelling choice: another page has a change, and the pass takes it.
OtherChange ==
    /\ ~other /\ other' = TRUE
    /\ UNCHANGED <<store, known, base, mark, good, refused, crashes, seen, unread,
                   tried, took, kept, vetoed, later,
                   deletion, file, block>>
OtherTaken ==
    /\ other /\ Quiet /\ other' = FALSE
    /\ UNCHANGED <<store, known, base, mark, good, refused, crashes, seen, unread,
                   tried, took, kept, vetoed, later,
                   deletion, file, block>>

\* Models: crates/holon-filesystem/src/writeback_net.rs:disk_moved and
\* crates/holon-filesystem/src/file_sync_controller/writeback.rs:catch_up_ingest
Ingest ==
    /\ ReadIn /\ ~ReadInAside
    /\ tried' = IF ~page /\ Line = "rests" /\ ~LineTried THEN tried
                ELSE [tried EXCEPT !.read = {Pair}]
    /\ refused' = disk.bad /\ owed' = {}
    /\ CASE disk.bad ->
              /\ seen' = IF Records = "read" THEN disk ELSE seen
              /\ base' = seen' /\ mark' = Mark("refused-read")
              /\ UNCHANGED <<store, known, good, took>>
         [] ~disk.bad /\ (~page \/ Stuck) ->
              /\ base' = good /\ seen' = good
              /\ mark' = IF ~page /\ Line = "rests" THEN Render
                         ELSE IF mark.kind = "refused-read" THEN Mark("ingested")
                         ELSE mark
              /\ UNCHANGED <<store, known, good, took>>
         [] OTHER ->
              /\ base' = disk /\ seen' = disk /\ good' = disk
              /\ store' = (store \ (good.edits \ disk.edits))
                           \cup (disk.edits \ good.edits)
              /\ LET held == IF mark.kind = "refused-read"
                              THEN Mark("ingested") ELSE mark
                     stale == AfterRead = "replaces" /\ disk # base
                              /\ held = Render
                 IN  /\ known' = IF stale THEN disk.edits ELSE known
                     /\ mark' = IF stale THEN Rendered(disk.edits) ELSE held
              /\ took' = saves
    /\ UNCHANGED <<crashes, unread, other, kept, vetoed, waits, diskfull,
                   deletion, file, block>>

\* Modelling choice: a page set aside keeps the text of the file, once.
KeepText ==
    /\ Kept = "text" /\ ReadInAside /\ ~disk.bad /\ kept = {}
    /\ kept' = {[text |-> disk, save |-> saves]}
    /\ UNCHANGED <<store, known, base, mark, good, refused, crashes, seen, unread,
                   tried, other, took, vetoed, later,
                   deletion, file, block>>

\* Modelling choice: the kept text is read in when the page goes on.
ReplayKept ==
    /\ page /\ ~SetAside
    /\ \E k \in kept:
        /\ store' = store \cup (k.text.edits \ good.edits)
        /\ took' = k.save
    /\ kept' = {}
    /\ UNCHANGED <<known, base, mark, good, refused, crashes, seen, unread,
                   tried, other, vetoed, later,
                   deletion, file, block>>

\* Models: crates/holon-filesystem/src/writeback_net.rs:store_moved and
\* crates/holon-filesystem/src/file_sync_controller/writeback.rs:catch_up_write
Write ==
    /\ WriteOut /\ ~WriteOutAside /\ ~WriteVetoed /\ ~Waiting
    /\ tried' = IF disk # seen THEN [tried EXCEPT !.write = {Pair}] ELSE tried
    /\ CASE disk # seen ->
              /\ unread' = "own"
              /\ waits' = {}
              /\ UNCHANGED <<owed, disk, known, base, mark, good, refused, seen, vetoed,
                             grounds>>
         [] disk = seen /\ (~page \/ (refused /\ mark.kind = "refused-read")) ->
              /\ known' = store /\ mark' = Rendered(store)
              /\ UNCHANGED <<disk, base, good, refused, seen, unread, vetoed,
                             grounds>>
              /\ owed' = {} /\ waits' = {}
         [] disk = seen /\ page /\ ~(refused /\ mark.kind = "refused-read")
            /\ disk.edits \cap untold # {} ->
              /\ owed' = {} /\ waits' = {}
              /\ known' = store
              /\ mark' = IF Refusal = "settled" THEN Rendered(store) ELSE mark
              /\ vetoed' = {VetoOf(seen, store)}
              /\ UNCHANGED <<disk, base, good, refused, seen, unread, grounds>>
         [] OTHER ->
              LET out == IF owed = {} THEN store ELSE CHOOSE o \in owed: TRUE IN
              IF full
              THEN /\ waits' = {Pair}
                   /\ known' = IF MarkMoves = "first" THEN out ELSE known
                   /\ UNCHANGED <<owed, disk, base, mark, good, refused, seen,
                                  unread, vetoed, grounds>>
              ELSE
              /\ known' = out /\ mark' = Rendered(out)
              /\ disk' = Text(out) /\ base' = Text(out)
              /\ good' = Text(out) /\ seen' = Text(out)
              /\ owed' = {} /\ waits' = {}
              /\ refused' = FALSE /\ grounds' = {} /\ vetoed' = {}
              /\ UNCHANGED unread
    /\ UNCHANGED <<store, crashes, other, took, kept, diskfull, made, undone, deleted,
                   saves, unreported, dropped, untold, block>>

\* Models: crates/holon-filesystem/src/file_sync_controller/writeback.rs:sync_base_at
\* A read beside the net takes the text of the file in.
ReadBeside ==
    /\ Outside # "none" /\ page /\ ~Stuck /\ ~disk.bad /\ disk # base
    /\ base' = disk /\ seen' = disk /\ good' = disk /\ refused' = FALSE
    /\ store' = (store \ (good.edits \ disk.edits)) \cup (disk.edits \ good.edits)
    /\ LET held == IF mark.kind = "refused-read" THEN Mark("ingested") ELSE mark
           stale == AfterRead = "replaces" /\ held = Render
           settles == Outside = "settled" /\ owed # {}
       IN  /\ known' = IF settles THEN store' ELSE IF stale THEN disk.edits ELSE known
           /\ mark' = IF settles THEN Rendered(store')
                      ELSE IF stale THEN Rendered(disk.edits) ELSE held
    /\ owed' = IF Outside = "kept" THEN owed ELSE {}
    /\ took' = saves
    /\ UNCHANGED <<crashes, unread, tried, other, kept, vetoed, waits, diskfull,
                   deletion, file, block>>

\* Modelling choice: the disk is full for a while.
DiskFills ==
    /\ ~full /\ fills < MaxFull
    /\ full' = TRUE /\ fills' = fills + 1
    /\ UNCHANGED <<store, known, base, mark, good, refused, crashes, seen, unread,
                   tried, other, took, kept, vetoed, owed, waits,
                   deletion, file, block>>
DiskHasRoom ==
    /\ full /\ full' = FALSE
    /\ UNCHANGED <<store, known, base, mark, good, refused, crashes, seen, unread,
                   tried, other, took, kept, vetoed, owed, waits, fills,
                   deletion, file, block>>

\* Models: crates/holon-filesystem/src/file_sync_controller/writeback.rs:drive_writeback_net
\* The wait after a failed write ends.
NextTry ==
    /\ waits # {} /\ waits' = {}
    /\ UNCHANGED <<store, known, base, mark, good, refused, crashes, seen, unread,
                   tried, other, took, kept, vetoed, owed, diskfull,
                   deletion, file, block>>

\* Models: crates/holon-filesystem/src/file_sync_controller/writeback.rs:record_base
\* Holon stops and boots. The last good text persists, the notice and the
\* mark do not; the boot reads the file against the last good text.
Restart ==
    /\ crashes < MaxCrash
    /\ crashes' = crashes + 1
    /\ base' = good
    /\ known' = store /\ mark' = Mark("ingested")
    /\ refused' = FALSE /\ owed' = {} /\ waits' = {}
    /\ seen' = good /\ unread' = "outside" /\ tried' = NothingTried
    /\ UNCHANGED <<store, good, other, took, kept, vetoed, diskfull,
                   deletion, file, block>>

\* Modelling choice: the file waits for the user, or nothing is left to do.
Rest == UNCHANGED vars

Next == UserSave \/ UserCorrect \/ UserPutBack \/ HolonEdit \/ Ingest \/ Write
        \/ Restart \/ Rest \/ MakeLine \/ MakePage \/ Report \/ ReadDisk
        \/ OtherChange \/ OtherTaken \/ KeepText \/ ReplayKept
        \/ UserDelete \/ Echo \/ HolonDelete \/ Tell
        \/ ReadBeside \/ DiskFills \/ DiskHasRoom \/ NextTry

Spec == Init /\ [][Next]_vars /\ WF_vars(Ingest) /\ WF_vars(Write)
        /\ WF_vars(Report) /\ WF_vars(ReadDisk) /\ WF_vars(OtherTaken)
        /\ WF_vars(Echo) /\ WF_vars(Tell)
        /\ WF_vars(DiskHasRoom) /\ WF_vars(NextTry)

\* Holon never writes over a text it could not read.
RefusedTextKept == [][(Write /\ disk' # disk) => ~disk.bad]_vars

\* Every edit the user saved is in the store, in the file, or taken back.
NoUserTextLost == made \subseteq store \cup disk.edits \cup undone

\* The user is told for as long as Holon knows the refused text.
NoticeStays == (disk.bad /\ base = disk) => refused

\* Holon comes to rest, and only a refused file rests without the store's
\* text: an edit that waited is written after the correction.
WaitingEditWritten ==
    <>[](page => disk = base /\ (disk.bad \/ disk.edits = store))

\* Every other page goes on: the pass takes each change of another page.
OtherGoesOn == other ~> ~other

\* No file is read again for ever while nothing changes.
ComesToRest == <>[]Quiet

\* The changes of the page stay in their order: Holon never reads in an older
\* save after a newer one.
SavesInOrder == [][took' >= took]_vars

\* A page that can go on is set aside only until the watcher's report comes.
NoFalseAside == (SetAside /\ ~Stuck /\ page) => (unreported \/ disk.bad)

\* Witness of OtherGoesOn: a page is set aside.
NeverAside == ~SetAside

\* Witness of SavesInOrder and ComesToRest: a line is a page again, and Holon
\* read a save of the file in after that.
NeverPageAgain == ~(turns = 2 /\ page /\ took = saves /\ saves > 1)

\* Witness of RefusedTextKept and NoticeStays: an edit waits on a refused file.
NeverEditWaits == ~(refused /\ disk.bad /\ store \ good.edits # {})

\* Witness of WaitingEditWritten: the user corrects a file that an edit waits
\* on, and the file holds both.
NeverBothSides == ~(made # {} /\ crashes = MaxCrash /\ disk = Text(U \cup H))

\* Witness of WaitingEditWritten: Holon made the edit again that the user
\* deleted in the file, and it is in the file.
NeverMadeAgain == ~(deleted # {} /\ deleted \subseteq disk.edits /\ Quiet)

\* An edit goes out of the file only when Holon has told of its deletion.
OnlyToldTakenOut == [][Write => disk.edits \cap untold \subseteq disk'.edits]_vars

\* A write takes no edit of the user that the store holds out of the file.
SavedTextStays == [][Write => disk.edits \cap store \cap U \subseteq disk'.edits]_vars

\* A failed write changes nothing that its wait goes with.
FailedWriteWaits == [][Write /\ waits' # {} => Pair' \in waits']_vars

\* Witness of SavedTextStays: a read beside the net overtakes a render that waits.
NeverOvertaken == ~(Outside # "none" /\ unread = "no" /\ made # {} /\ made \subseteq store
                    /\ seen = base /\ disk = base /\ mark # Render /\ store # known)

\* Witness of FailedWriteWaits: a write waits whose store text is newer than the known one.
NeverWaits == ~(Waiting /\ store # known)

\* Witness of WaitingEditWritten and OnlyToldTakenOut: a write is refused.
NeverRefusedWrite == vetoed = {}
================================================================================
