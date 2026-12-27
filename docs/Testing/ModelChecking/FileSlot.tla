------------------------------ MODULE FileSlot ------------------------------
(***************************************************************************)
(* The open write of one page file and the files that came off (slots), on *)
(* a disk that can swap two files and on one that cannot. The store and    *)
(* the record are saved in steps of their own. A slot stays for a long     *)
(* time after its text was taken in, so a page can have two of them.       *)
(* A text is [Blocks -> set of values]: {} = the line is not there, two    *)
(* values = two lines. Values are unique numbers. Cut = the first part of  *)
(* a line.                                                                 *)
(* A program saves by a new file and a rename; or it opens the file,       *)
(* empties it and writes later; or it opens the file, leaves it as it is   *)
(* and writes later (nobody can see that it is open), one time or two.     *)
(* Assumed: Holon does not read a page that a program has emptied and not  *)
(* written yet; an editor does not save an old text over a whole page that *)
(* Holon wrote, and does not open a page that is not whole to save it      *)
(* later. A slot is taken in at any time, also in the middle of a save.    *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS
    MaxHolon, MaxFile, MaxCrash,
    Swap,      \* the disk can swap two files
    W1,        \* the old and the new text are recorded before the first step
    W2,        \* the write is done only when the page holds exactly the new text
    W3,        \* write open: a missing line or page is no deletion, a replaced line stays as a copy
    W4,        \* no read of the page before the text of each slot is taken in; a new write does not wait for it
    W6,        \* write open: a page that is a first part of the new text is Holon's own
    W7,        \* the write is not done while a program still writes into the page
    W8,        \* a slot goes only when no program has it open any more (a long time later)
    OExcl,     \* the create fails when a page is there
    Append,    \* the write goes to the end of the page, not to its start
    SlotLast,  \* a slot goes only when store and record are on the disk
    SlotKeeps, \* a line that is missing in a slot is no deletion
    OwnOld,    \* a slot is compared with its own old text, not with that of the last write
    OldMoves,  \* after a take-in the slot is compared with the text that was taken in
    OneSave    \* the base and the open write reach the disk in one save

VARIABLES store, saved, page, there, own, slot, slotThere,
          rec, drec,   \* the record in memory and on the disk: base, new text and slot of the open write, a mark for each slot
          need,        \* the record waits for a save of the store
          fd, how,     \* the file that a program has open: the page, a slot, a file that is gone; emptied or left as it was
          phase, pend, buf, kept, replaced, gone, typed, mixed, stale, next, nh, nf, nc
disk == <<page, there, own, slot, slotThere>>
out  == <<fd, how, pend, buf, mixed, stale>>
cnt  == <<gone, typed, next, nh, nf, nc>>
vars == <<store, saved, disk, rec, drec, need, phase, out, kept, replaced, cnt>>

Blocks == 1..2
Cut == 99
Empty == [b \in Blocks |-> {}]
R(s) == [b \in Blocks |-> {s[b]} \ {0}]
Vals(c) == UNION {c[b] : b \in Blocks}
FirstPart(c) == [b \in Blocks |-> IF b = 2 /\ c[2] # {} THEN {Cut} ELSE c[b]]
Over(new, old) == [b \in Blocks |-> IF new[b] # {} THEN new[b] ELSE old[b]]
Both(c, d) == [b \in Blocks |-> c[b] \cup d[b]]
Max(S) == CHOOSE x \in S : \A y \in S : y <= x
Start == [b \in Blocks |-> b]
NoText == [b \in Blocks |-> {0}]
Slots == {"s1", "s2"}
(* The mark of a slot: the text that the next take-in compares with, and the last text that was decided *)
NoMark == [old |-> Empty, seen |-> NoText]
Emptied(f) == fd = f /\ how = "emptied"

Init ==
    /\ store = Start /\ saved = Start /\ need = FALSE
    /\ page = R(Start) /\ there = TRUE /\ own = FALSE
    /\ slot = [k \in Slots |-> Empty] /\ slotThere = [k \in Slots |-> FALSE]
    /\ rec = [base |-> R(Start), new |-> Empty, open |-> FALSE, at |-> "s1", mark |-> [k \in Slots |-> NoMark]] /\ drec = rec
    /\ phase = "none" /\ fd = "none" /\ how = "emptied" /\ pend = Empty /\ buf = R(Start)
    /\ kept = {} /\ replaced = {} /\ gone = {} /\ typed = {} /\ mixed = FALSE /\ stale = FALSE /\ next = 3 /\ nh = 0 /\ nf = 0 /\ nc = 0

(* ---- The user in Holon ---- *)
UserInHolon(b, v) ==
    /\ nh < MaxHolon /\ store[b] \notin {0, Cut} /\ v \in {0, next}
    /\ store' = [store EXCEPT ![b] = v] /\ replaced' = replaced \cup {store[b]}
    /\ typed' = typed \cup ({v} \ {0}) /\ gone' = gone \cup {store[b]}
    /\ next' = (IF v = 0 THEN next ELSE next + 1) /\ nh' = nh + 1
    /\ UNCHANGED <<saved, disk, rec, drec, need, phase, out, kept, nf, nc>>

(* ---- Another program. It works on the text that it sees now; when the page is away or not *)
(* complete, also on the last whole text that it saw.                                    ---- *)
Known == {rec.base, rec.new}
Seen == IF ~there THEN (IF rec.open THEN {buf} ELSE {})
        ELSE IF rec.open /\ page \notin Known THEN {page, buf} ELSE {page}
Edit(c, b, v) == [c EXCEPT ![b] = IF v = 0 THEN {} ELSE {v}]
Outside(v) ==
    /\ fd = "none" /\ nf < MaxFile /\ nf' = nf + 1
    /\ next' = (IF v = 0 THEN next ELSE next + 1)
    /\ mixed' = (mixed \/ Cut \in Vals(page) \cup Vals(buf) \/ phase \in {"write1", "write2"}
                       \/ (rec.open /\ there /\ page \notin Known))
    /\ stale' = (stale \/ (rec.open /\ (~there \/ page \notin Known)))
    /\ UNCHANGED <<store, saved, slot, slotThere, rec, drec, need, phase, kept, gone, typed, nh, nc>>

SaveByRename(b, v) ==
    /\ Outside(v) /\ v \in {0, next}
    /\ \E c \in Seen :
        /\ c[b] # {}
        /\ page' = Edit(c, b, v) /\ buf' = Edit(c, b, v) /\ replaced' = replaced \cup c[b]
    /\ there' = TRUE /\ own' = FALSE /\ UNCHANGED <<fd, how, pend>>

OpenAndEmpty(b, v) ==
    /\ Outside(v) /\ v \in {0, next}
    /\ \E c \in Seen :
        /\ c[b] # {}
        /\ pend' = Edit(c, b, v) /\ buf' = Edit(c, b, v) /\ replaced' = replaced \cup c[b]
    /\ page' = Empty /\ there' = TRUE /\ own' = (own /\ there) /\ fd' = "page" /\ how' = "emptied"

Open(b, v) ==
    /\ Outside(v) /\ v \in {0, next} /\ there /\ page[b] # {} /\ Cut \notin Vals(page) /\ (rec.open => page \in Known)
    /\ pend' = Edit(page, b, v) /\ buf' = Edit(page, b, v) /\ replaced' = replaced \cup page[b]
    /\ fd' = "page" /\ how' = "whole" /\ UNCHANGED <<page, there, own>>

Written(old) == IF how = "emptied" THEN Over(pend, old) ELSE pend
Writes ==
    /\ fd # "none"
    /\ page' = (IF fd = "page" THEN Written(page) ELSE page)
    /\ slot' = [k \in Slots |-> IF fd = k THEN Written(slot[k]) ELSE slot[k]]
    /\ UNCHANGED <<store, saved, there, own, slotThere, rec, drec, need, phase, mixed, stale, kept, gone, typed, nh, nc>>
WriteOpened ==
    /\ Writes /\ fd' = "none" /\ how' = "emptied" /\ pend' = Empty
    /\ UNCHANGED <<buf, replaced, next, nf>>
(* It writes, and it keeps the file open for its next text *)
WriteAndGoOn(b, v) ==
    /\ Writes /\ how = "whole" /\ nf < MaxFile /\ nf' = nf + 1 /\ v \in {0, next} /\ pend[b] # {}
    /\ next' = (IF v = 0 THEN next ELSE next + 1)
    /\ pend' = Edit(pend, b, v) /\ buf' = Edit(pend, b, v) /\ replaced' = replaced \cup pend[b]
    /\ UNCHANGED <<fd, how>>

AddLine(b) ==
    /\ Outside(next)
    /\ page' = [page EXCEPT ![b] = @ \cup {next}]
    /\ buf' = (IF there THEN page' ELSE [buf EXCEPT ![b] = @ \cup {next}])
    /\ there' = TRUE /\ own' = (own /\ there) /\ UNCHANGED <<fd, how, pend, replaced>>

Delete ==
    /\ Outside(0) /\ there /\ page # Empty
    /\ page' = Empty /\ there' = FALSE /\ own' = FALSE /\ replaced' = replaced \cup Vals(page)
    /\ UNCHANGED <<fd, how, pend, buf>>

(* ---- Taking an outside text c into the store; o = the text before it, i = Holon's open text ---- *)
New(c, o, i, b) == c[b] \ (o[b] \cup i[b])
Stays(c, o, i, b) == c[b] \cap (o[b] \cup i[b]) # {}
\* Models: crates/holon-file-sync/src/lines.rs:meaning
Taken(c, o, i, keeps) == [b \in Blocks |->
    IF New(c, o, i, b) # {}
    THEN IF Stays(c, o, i, b) THEN store[b] ELSE Max(New(c, o, i, b))
    ELSE IF c[b] = {} /\ o[b] # {} /\ {store[b]} = o[b] /\ ~keeps THEN 0 ELSE store[b]]
Copies(c, o, i, copies) == UNION {
    LET n == New(c, o, i, b) IN
    IF n = {} THEN {}
    ELSE IF Stays(c, o, i, b) THEN n
    ELSE (n \ {Max(n)}) \cup (IF copies \/ {store[b]} # o[b] THEN {store[b]} \ ({0} \cup n) ELSE {})
    : b \in Blocks}
Take(c, o, i, keeps, copies) ==
    /\ store' = Taken(c, o, i, keeps) /\ kept' = kept \cup Copies(c, o, i, copies)
    /\ need' = (need \/ store' # store)

(* ---- The saves. A record is saved after the store change that it tells about ---- *)
MaySaveStore == saved # store \/ need
SaveStore ==
    /\ MaySaveStore /\ saved' = store /\ need' = FALSE
    /\ UNCHANGED <<store, disk, rec, drec, phase, out, kept, replaced, cnt>>
SaveRecord ==
    /\ rec # drec /\ ~need
    /\ \/ drec' = rec
       \/ ~OneSave /\ drec' \in {[drec EXCEPT !.base = rec.base], [rec EXCEPT !.base = drec.base]} /\ drec' # drec
    /\ UNCHANGED <<store, saved, disk, rec, need, phase, out, kept, replaced, cnt>>

(* ---- Holon writes ---- *)
Decided(k) == slotThere[k] => slot[k] = rec.mark[k].seen
Unused(k) == ~slotThere[k] /\ rec.mark[k] = NoMark
MayWrite == phase = "none" /\ ~rec.open /\ page = rec.base /\ R(store) # rec.base /\ \E k \in Slots : Unused(k)
\* Models: crates/holon-file-sync/src/decide/write.rs:write_case
\*   crates/holon-file-sync/src/net.rs:row_of_open_write
\*   crates/holon-file-sync-ports/src/disk.rs:free_slot
DecideWrite ==
    /\ MayWrite /\ ~MaySaveStore
    /\ LET k == IF Unused("s1") THEN "s1" ELSE "s2" IN
        rec' = [rec EXCEPT !.new = R(store), !.open = TRUE, !.at = k, !.mark[k] = [old |-> rec.base, seen |-> rec.base]]
    /\ drec' = (IF W1 THEN rec' ELSE drec)
    /\ phase' = (IF there THEN "take" ELSE "create")
    /\ UNCHANGED <<store, saved, disk, need, out, kept, replaced, cnt>>

ToSlot ==
    /\ slot' = [slot EXCEPT ![rec.at] = page] /\ slotThere' = [slotThere EXCEPT ![rec.at] = TRUE]
    /\ fd' = (IF fd = "page" THEN rec.at ELSE fd)
    /\ buf' = (IF fd = "page" THEN buf ELSE page)
    /\ UNCHANGED <<store, saved, rec, drec, need, how, pend, mixed, stale, kept, replaced, cnt>>
Refused == phase' = "none" /\ rec' = [rec EXCEPT !.open = FALSE]
           /\ UNCHANGED <<store, saved, disk, drec, need, out, kept, replaced, cnt>>
\* Models: crates/holon-file-sync-ports/src/disk.rs:change
TakeOff ==
    /\ phase = "take"
    /\ IF ~there THEN Refused
       ELSE IF Swap /\ rec.new # Empty
       THEN ToSlot /\ page' = rec.new /\ there' = TRUE /\ own' = TRUE /\ phase' = "settle"
       ELSE ToSlot /\ page' = Empty /\ there' = FALSE /\ own' = FALSE
            /\ phase' = (IF rec.new = Empty THEN "settle" ELSE "create")

Create ==
    /\ phase = "create"
    /\ IF there /\ OExcl
       THEN phase' = "settle" /\ UNCHANGED <<page, there, own>>
       ELSE page' = Empty /\ there' = TRUE /\ own' = TRUE /\ phase' = "write1"
    /\ UNCHANGED <<store, saved, slot, slotThere, rec, drec, need, out, kept, replaced, cnt>>
Write1 ==
    /\ phase = "write1" /\ phase' = "write2"
    /\ page' = (IF ~own THEN page
                ELSE IF Append THEN Both(page, FirstPart(rec.new)) ELSE Over(FirstPart(rec.new), page))
    /\ UNCHANGED <<store, saved, there, own, slot, slotThere, rec, drec, need, out, kept, replaced, cnt>>
Write2 ==
    /\ phase = "write2" /\ phase' = "settle"
    /\ page' = (IF ~own \/ rec.new[2] = {} THEN page
                ELSE [page EXCEPT ![2] = IF Cut \in @ THEN (@ \ {Cut}) \cup rec.new[2] ELSE @ \cup {Cut}])
    /\ UNCHANGED <<store, saved, there, own, slot, slotThere, rec, drec, need, out, kept, replaced, cnt>>

(* The job ends here in each case. A write that is not done stays open, and a later read ends it. *)
\* Models: crates/holon-file-sync/src/decide/write.rs:conclude_write
Settle ==
    /\ phase = "settle" /\ phase' = "none"
    /\ rec' = (IF (page = rec.new \/ ~W2) /\ (W7 => ~Emptied("page"))
               THEN [rec EXCEPT !.base = rec.new, !.open = FALSE] ELSE rec)
    /\ UNCHANGED <<store, saved, disk, drec, need, out, kept, replaced, cnt>>

(* ---- After the write, and at a start ---- *)
\* Models: crates/holon-file-sync-ports/src/disk.rs:look_at_slot
\*   crates/holon-file-sync/src/net.rs:slot_in
MayTakeSlot(k) == phase = "none" /\ slotThere[k] /\ slot[k] # rec.mark[k].seen
\* Models: crates/holon-file-sync/src/decide/take.rs:take_case
\*   crates/holon-file-sync/src/decide/take.rs:slot_old
TakeSlot(k) ==
    /\ MayTakeSlot(k)
    /\ LET o == rec.mark[IF OwnOld THEN k ELSE rec.at].old
           whole == Over(slot[k], o)   \* a line that is missing in the slot stays in the text to compare with
       IN  /\ Take(slot[k], o, Empty, SlotKeeps, FALSE)
           /\ rec' = [rec EXCEPT !.mark[k] = [old |-> IF OldMoves THEN whole ELSE @.old, seen |-> slot[k]],
                                  !.base = IF rec.open /\ k = rec.at THEN whole ELSE @]
    /\ UNCHANGED <<saved, disk, drec, phase, out, replaced, cnt>>
MayRemoveSlot(k) ==
    /\ phase = "none" /\ ~Unused(k) /\ Decided(k)
    /\ (IF W8 THEN fd # k ELSE ~Emptied(k)) /\ (SlotLast => rec = drec /\ ~need)
\* Models: crates/holon-file-sync-ports/src/disk.rs:remove_slot
RemoveSlot(k) ==
    /\ MayRemoveSlot(k) /\ slotThere' = [slotThere EXCEPT ![k] = FALSE] /\ slot' = [slot EXCEPT ![k] = Empty]
    /\ rec' = [rec EXCEPT !.mark[k] = NoMark] /\ fd' = (IF fd = k THEN "lost" ELSE fd)
    /\ UNCHANGED <<store, saved, page, there, own, drec, need, phase, how, pend, buf, mixed, stale, kept, replaced, cnt>>

MayRead == phase = "none" /\ (W4 => \A k \in Slots : Decided(k)) /\ ~Emptied("page") /\ (rec.open \/ page # rec.base)
\* Models: crates/holon-file-sync/src/decide/take.rs:half_written
Read ==
    /\ MayRead
    /\ LET i == IF rec.open THEN rec.new ELSE rec.base
           mine == W6 /\ rec.open /\ there /\ page \in {Empty, FirstPart(rec.new)}
       IN  IF mine THEN UNCHANGED <<store, kept, need>> ELSE Take(page, rec.base, i, W3 /\ rec.open, W3 /\ rec.open)
    /\ rec' = [rec EXCEPT !.base = page, !.open = FALSE]
    /\ UNCHANGED <<saved, disk, drec, phase, out, replaced, cnt>>

(* What was typed in Holon and is not on the disk yet is gone with the process: named here *)
Crash ==
    /\ nc < MaxCrash /\ (phase # "none" \/ rec.open \/ (\E k \in Slots : slotThere[k]) \/ rec # drec \/ MaySaveStore) /\ nc' = nc + 1
    /\ phase' = "none" /\ own' = FALSE /\ store' = saved /\ rec' = drec /\ need' = FALSE
    /\ replaced' = replaced \cup (typed \cap (Vals(R(store)) \ Vals(R(saved))))
    /\ UNCHANGED <<saved, page, there, slot, slotThere, drec, out, kept, gone, typed, next, nh, nf>>

Holon == \/ SaveStore \/ SaveRecord \/ DecideWrite \/ TakeOff \/ Create \/ Write1 \/ Write2 \/ Settle
         \/ (\E k \in Slots : TakeSlot(k) \/ RemoveSlot(k)) \/ Read
Quiet == /\ phase = "none" /\ fd = "none" /\ rec = drec
         /\ ~MaySaveStore /\ ~MayWrite /\ ~MayRead /\ \A k \in Slots : ~MayTakeSlot(k) /\ ~MayRemoveSlot(k)
User == \/ \E b \in Blocks, v \in {0, next} : UserInHolon(b, v) \/ SaveByRename(b, v) \/ OpenAndEmpty(b, v)
                                              \/ Open(b, v) \/ WriteAndGoOn(b, v)
        \/ \E b \in Blocks : AddLine(b)
        \/ Delete
Next == Holon \/ User \/ WriteOpened \/ Crash \/ (Quiet /\ UNCHANGED vars)
(* Only the saves of a program that keeps the file open, and changes in Holon *)
GoesOn == Holon \/ WriteOpened \/ (Quiet /\ UNCHANGED vars)
          \/ \E b \in Blocks : UserInHolon(b, next) \/ Open(b, next) \/ WriteAndGoOn(b, next)
SpecGoOn == Init /\ [][GoesOn]_vars
Spec == Init /\ [][Next]_vars /\ WF_vars(Holon) /\ WF_vars(WriteOpened)

(* Every text that a user made is somewhere, or a user who saw it replaced it *)
NoLoss == \A v \in 1..(next - 1) :
    v \in replaced \cup Vals(R(store)) \cup kept \cup Vals(page) \cup Vals(pend)
         \cup UNION {Vals(slot[k]) : k \in Slots}
(* At rest the page and the store hold the same text and no slot is left *)
NothingWaits == Quiet => page = R(store) /\ ~rec.open /\ \A k \in Slots : Unused(k)
(* A half line of Holon is never taken as a text of the user, except when a program worked on the half page *)
NoHalfLine == mixed \/ Cut \notin (Vals(R(store)) \cup kept)
(* As long as no other program touched the file, there is no copy *)
NoNeedlessCopy == nf = 0 => kept = {}
(* A slot never brings back a text that the user replaced in Holon. Two exceptions: after a stop it can, beside *)
(* a copy; and a program can save an old text while the page is away or not whole.                              *)
NoComeBack == [][nc = 0 /\ ~stale /\ (\E k \in Slots : TakeSlot(k)) =>
    \A b \in Blocks : store'[b] # store[b] => store'[b] \notin gone]_vars
=============================================================================
