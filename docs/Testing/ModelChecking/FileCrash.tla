------------------------------ MODULE FileCrash -----------------------------
(***************************************************************************)
(* The rule of the file sync for one page file and its page in the store.  *)
(* A decision and its effect are two       *)
(* steps; the user can act in Holon or in another editor between them.     *)
(* Values are unique numbers: every user edit makes a new one, 0 = the     *)
(* block is not there. Each rule is a switch, so that a run shows what is  *)
(* lost without it.                                                        *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS
    Blocks, MaxHolon, MaxFile, MaxCrash,
    StoreCAS,        \* the store changes only if each touched block has the value decided on, in one commit
    FileCAS,         \* the file is written or removed only if it has the text decided on
    StampLate,       \* a file counts as read only after its change is in the store
    Intent,          \* the text to be written is recorded before the write
    SavedFirst,      \* Holon records and writes out only a store state that is on the disk
    MaxBack,         \* how often the store goes back to an older saved state (a backup, a power loss)
    KnowsOlder,      \* the record holds the version of the store; an older store takes the file, with a copy
    IntentVersion,   \* the text to be written is recorded with the version of the store too
    Undo,            \* the user can bring an earlier text of a block back, in Holon and in the editor
    MaxRecBack,      \* how often the RECORD goes back to an earlier saved state at a start
    Together,        \* ... and the store with it (one database for both)
    RecRule,         \* "none"; "mark": a number beside the record store shows at the start that the record went back;
                     \* "copies": nobody knows it, so the first job after each start keeps a copy of all that it replaces;
                     \* "whole": at the first look after each start a page or a file goes only with a copy (and a notice);
                     \* "early": the same, but if a whole page goes is asked at the decision and not in the store change;
                     \* "today": as "none", but the first look is marked, so that WholeKept can judge it
    BothGone,        \* a write finds that the file changed after the decision, and a line of it shows what was to be written:
                     \* "today": the write is refused; "gone": a line that was to go and is gone counts as written, the rest is refused;
                     \* "each": the same for each line with the text of the write
    Marked,          \* the record says that a file is being taken in, before the store changes
    EqualLook,       \* a line of the reading is new and the store shows the same value already: the file is looked at again,
                     \* and when it is not the same one, the read starts again
    OpenCounts,      \* an open write tells the text that Holon had saved: a store that shows the base again was changed by the person
    OnItsWay,        \* the jobs during which a text that comes back in Holon to the one of a record that is not saved yet is not judged either
    UnsavedBack,     \* not judged either: a text that comes back in Holon to the one of an open write, and a crash before it is saved
    TypedCounts      \* also judged: a text that the person types while Holon is about to write the same one

VARIABLES disk, unsaved, store, file, base, intent, seen, job, next, replaced, kept, nh, nf, nc,
          ver, dver, recver, \* the version of the store, of its state on the disk, and the one of the record
          bak, bakver,   \* the older state of the store that can come back
          older, nb,     \* the store does not contain the version of the record
          had, tbase,    \* ghosts: the texts of each block; the base as it was saved last
          rbak, nr,      \* the earlier record that can come back
          doubt,         \* the record can be an older one: the next job is careful
          tk, amb        \* the mark in the record; a start found it, and no read has answered it yet
mark == <<tk, amb>>
rec == <<had, tbase, rbak, nr, doubt, mark>>
back == <<ver, dver, recver, bak, bakver, older, nb>>
vars == <<disk, unsaved, store, file, base, intent, seen, job, next, replaced, kept, nh, nf, nc, back, rec>>

Zero == [b \in Blocks |-> 0]
NoJob == [kind |-> "none", f |-> Zero, exp |-> Zero, w |-> Zero, todo |-> {}, keep |-> {}, v |-> 0]
Vals(m) == {m[b] : b \in Blocks} \ {0}
Start == CHOOSE m \in [Blocks -> 1..Cardinality(Blocks)] :
            \A x, y \in Blocks : x # y => m[x] # m[y]

Init ==
    /\ disk = Start /\ unsaved = {} /\ store = Start /\ file = Start /\ base = Start /\ intent = Start /\ seen = Start
    /\ job = NoJob /\ next = Cardinality(Blocks) + 1
    /\ replaced = {} /\ kept = {} /\ nh = 0 /\ nf = 0 /\ nc = 0
    /\ ver = 0 /\ dver = 0 /\ recver = 0 /\ bak = Start /\ bakver = 0 /\ older = FALSE /\ nb = 0
    /\ had = [b \in Blocks |-> IF Undo THEN {Start[b]} ELSE {}] /\ tbase = Start /\ nr = 0 /\ doubt = FALSE
    /\ tk = FALSE /\ amb = FALSE
    /\ rbak = [base |-> Start, intent |-> Start, recver |-> 0, disk |-> Start, dver |-> 0, tk |-> FALSE]

(* The user. An earlier text that comes back is to stay like a new one. Not judged: a text that comes back *)
(* to the base while the other side has a new text, because the sync sees no change there.                 *)
Had(b, v) == /\ had' = [had EXCEPT ![b] = IF Undo THEN @ \cup ({v} \ {0}) ELSE @] /\ UNCHANGED <<tbase, rbak, nr, doubt, mark>>
Seen(b, v, blind) == IF v = 0 \/ blind THEN {} ELSE {v}
AboutToWrite == TypedCounts /\ job.kind = "write"
\* The file has a text that the person typed, also when it is the one that Holon is about to write
TypedInFile(b) == AboutToWrite /\ file[b] \notin {0, tbase[b]}
\* The text of the record that is about to be saved, and the file has another one: as with a saved record
BackToComing(b, v) == job.kind \in OnItsWay /\ v = job.f[b] /\ file[b] # v
UserInHolon(b, v) ==
    /\ nh < MaxHolon /\ v # store[b] /\ ((store[b] # 0 /\ v \in {0, next}) \/ v \in had[b]) /\ Had(b, v)
    /\ store' = [store EXCEPT ![b] = v]
    /\ replaced' = (replaced \cup {store[b]}) \ Seen(b, v, BackToComing(b, v) \/ (v = tbase[b] /\ (file[b] \notin {tbase[b], intent[b]} \/ TypedInFile(b))))
    /\ next' = IF v = next THEN next + 1 ELSE next
    /\ nh' = nh + 1 /\ ver' = ver + 1
    /\ UNCHANGED <<disk, unsaved, file, base, intent, seen, job, kept, nf, nc, dver, recver, bak, bakver, older, nb>>

UserInEditor(b, v) ==
    /\ nf < MaxFile /\ v # file[b] /\ ((file[b] # 0 /\ v \in {0, next}) \/ v \in had[b]) /\ Had(b, v)
    /\ file' = [file EXCEPT ![b] = v]
    /\ replaced' = (replaced \cup {file[b]}) \ Seen(b, v, store[b] # v /\ (v = tbase[b] \/ (v = intent[b] /\ ~AboutToWrite)))
    /\ next' = IF v = next THEN next + 1 ELSE next
    /\ nf' = nf + 1
    /\ UNCHANGED <<disk, unsaved, store, base, intent, seen, job, kept, nh, nc, back>>

(* Reading a changed file in *)
Older == older /\ KnowsOlder
Careful == doubt /\ RecRule = "mark"
MayRead == job.kind = "none" /\ (Older \/ Careful \/ amb \/ (file # base /\ (StampLate \/ file # seen)))
\* Models: crates/holon-file-sync/src/decide/take.rs:in_doubt
Read ==
    /\ MayRead
    /\ job' = [NoJob EXCEPT !.kind = "read", !.f = file]
    /\ seen' = file
    /\ UNCHANGED <<disk, unsaved, store, file, base, intent, next, replaced, kept, nh, nf, nc, back>>

(* The recorded intent proves that a text in the file came from Holon. It    *)
(* does not prove that the file ever held it, so the store side uses the base. *)
FileMoved(b) == job.f[b] \notin {base[b], intent[b]}
StoreMoved(b) == store[b] # base[b] \/ (OpenCounts /\ intent[b] # base[b])
(* No base that one can trust: a block that one side has stays; of two texts the one of the file stands, with a copy *)
Both(b) == IF job.f[b] = 0 THEN store[b] ELSE job.f[b]
Copies == IF doubt /\ RecRule = "copies" THEN Blocks ELSE {}
Whole(old, new) == doubt /\ old # Zero /\ new = Zero
KeepWhole(old, new) == IF RecRule \in {"whole", "early"} /\ Whole(old, new) THEN Vals(old) ELSE {}
\* After a stop during a take-in: the store can have the text of that take-in, and the person can have put the old one back
PutBack(b) == amb /\ ~FileMoved(b) /\ job.f[b] \notin {0, store[b]}
Send(b) == IF Careful THEN Both(b) # store[b] ELSE IF Older THEN job.f[b] # store[b] ELSE
           \/ /\ FileMoved(b) /\ job.f[b] # store[b]
              /\ ~(StoreMoved(b) /\ job.f[b] = 0)
           \/ PutBack(b) /\ store[b] = 0
ReadAgain == EqualLook /\ file # job.f /\ \E b \in Blocks : job.f[b] # base[b] /\ store[b] = job.f[b]
\* Models: crates/holon-file-sync/src/decide/take.rs:take_case
\*   crates/holon-file-sync/src/lines.rs:meaning
Decide ==
    /\ job.kind = "read"
    /\ IF ReadAgain THEN job' = NoJob ELSE
       LET todo == {b \in Blocks : Send(b)}
           w == [b \in Blocks |-> IF Careful THEN Both(b) ELSE IF Older \/ FileMoved(b) \/ (PutBack(b) /\ store[b] = 0) THEN job.f[b] ELSE store[b]]
       IN  job' = [job EXCEPT !.kind = "apply", !.exp = store, !.todo = todo, !.w = w,
                     !.keep = ({store[b] : b \in {x \in todo : Careful \/ amb \/ x \in Copies \/ ((Older \/ FileMoved(x)) /\ StoreMoved(x))}} \ {0})
                                \cup {job.f[b] : b \in {x \in Blocks : PutBack(x)}}
                                \cup IF RecRule = "early" THEN KeepWhole(store, [b \in Blocks |-> IF b \in todo THEN w[b] ELSE store[b]]) ELSE {}]
    /\ UNCHANGED <<disk, unsaved, store, file, base, intent, seen, next, replaced, kept, nh, nf, nc, back>>

(* The record is a commit of its own, after the save of the store change *)
Record(f) == UNCHANGED <<base, intent, recver, older>> /\ job' = [NoJob EXCEPT !.kind = "stamp", !.f = f, !.v = ver']

\* Models: crates/holon-file-sync/src/run.rs:mark
\*   crates/holon-file-sync/src/run.rs:apply_decided
ApplyChecked ==
    /\ StoreCAS /\ job.kind = "apply"
    /\ IF \A b \in job.todo : store[b] = job.exp[b]
       THEN /\ store' = [b \in Blocks |-> IF b \in job.todo THEN job.w[b] ELSE store[b]]
            /\ kept' = kept \cup job.keep \cup (IF RecRule = "whole" THEN KeepWhole(store, store') ELSE {})
            /\ ver' = IF store' = store THEN ver ELSE ver + 1
            /\ Record(job.f)
       ELSE /\ job' = NoJob
            /\ UNCHANGED <<store, kept, base, intent, ver, recver, older>>
    /\ UNCHANGED <<disk, dver, unsaved, file, seen, next, replaced, nh, nf, nc, bak, bakver, nb>>

ApplyBlock(b) ==
    /\ ~StoreCAS /\ job.kind = "apply" /\ b \in job.todo
    /\ IF store[b] = 0 /\ job.exp[b] # 0 /\ job.w[b] # 0
       THEN job' = NoJob /\ UNCHANGED <<store, kept>>          \* the block left the store: the read fails
       ELSE /\ store' = [store EXCEPT ![b] = job.w[b]]
            /\ kept' = kept \cup job.keep
            /\ job' = [job EXCEPT !.todo = @ \ {b}]
    /\ ver' = IF store' = store THEN ver ELSE ver + 1
    /\ UNCHANGED <<disk, unsaved, file, base, intent, seen, next, replaced, nh, nf, nc, dver, recver, bak, bakver, older, nb>>
ApplyEnd ==
    /\ ~StoreCAS /\ job.kind = "apply" /\ job.todo = {}
    /\ ver' = ver /\ Record(job.f)
    /\ UNCHANGED <<disk, unsaved, store, file, seen, next, replaced, kept, nh, nf, nc, dver, bak, bakver, nb>>

\* Models: crates/holon-file-sync/src/decide/take.rs:conclude_take
\*   crates/holon-file-sync/src/decide/write.rs:conclude_write
Stamp ==
    /\ job.kind = "stamp" /\ (SavedFirst => dver >= job.v)
    /\ base' = job.f /\ intent' = job.f /\ job' = NoJob /\ recver' = job.v /\ older' = FALSE
    /\ tbase' = job.f /\ doubt' = FALSE /\ tk' = FALSE /\ amb' = FALSE /\ UNCHANGED <<had, rbak, nr>>
    /\ UNCHANGED <<disk, unsaved, store, file, seen, next, replaced, kept, nh, nf, nc, ver, dver, bak, bakver, nb>>

(* Writing the page to its file; an empty page removes the file *)
MayWrite == job.kind = "none" /\ ~Older /\ ~Careful /\ ~amb /\ file = base /\ store # base /\ (SavedFirst => dver = ver)
\* Models: crates/holon-file-sync/src/decide/write.rs:write_case
DecideWrite ==
    /\ MayWrite
    /\ job' = [NoJob EXCEPT !.kind = "write", !.f = store, !.exp = file, !.v = ver]
    /\ intent' = IF Intent THEN store ELSE intent
    /\ recver' = IF Intent /\ IntentVersion THEN ver ELSE recver
    /\ kept' = kept \cup ({file[b] : b \in {x \in Copies : file[x] # store[x]}} \ {0}) \cup KeepWhole(file, store)
    /\ UNCHANGED <<disk, unsaved, store, file, base, seen, next, replaced, nh, nf, nc, ver, dver, bak, bakver, older, nb>>
Found(b) == file[b] = job.f[b] /\ (BothGone = "each" \/ (BothGone = "gone" /\ file[b] = 0))
\* Models: crates/holon-file-sync-ports/src/disk.rs:change
WriteFile ==
    /\ job.kind = "write"
    /\ IF ~FileCAS \/ file = job.exp
       THEN file' = job.f /\ job' = [NoJob EXCEPT !.kind = "stamp", !.f = job.f, !.v = job.v] /\ UNCHANGED <<base, intent, tbase>>
       ELSE /\ job' = NoJob /\ UNCHANGED file
            /\ base' = [b \in Blocks |-> IF Found(b) THEN job.f[b] ELSE base[b]] /\ intent' = base'
            /\ tbase' = [b \in Blocks |-> IF Found(b) THEN job.f[b] ELSE tbase[b]]
    /\ UNCHANGED <<disk, unsaved, store, seen, next, replaced, kept, nh, nf, nc, back, had, rbak, nr, doubt, mark>>

(* The save of the store is a step of its own, and a crash loses what was not saved yet. *)
(* What the user typed in Holon and no file has is lost with it: named here. *)
Save ==
    /\ dver # ver /\ disk' = store /\ dver' = ver
    /\ UNCHANGED <<unsaved, store, file, base, intent, seen, job, next, replaced, kept, nh, nf, nc, ver, recver, bak, bakver, older, nb>>
\* A text that the user brought back in Holon and that is not saved is lost too, also when the file still shows it
LostWith(d) == (Vals(store) \ (Vals(d) \cup Vals(file))) \cup
               (IF Undo THEN {store[b] : b \in {x \in Blocks : store[x] # d[x] /\ (store[x] = tbase[x] \/ (UnsavedBack /\ store[x] = intent[x]))}} \ {0} ELSE {})
Starts(d) == doubt' = (doubt \/ d) /\ amb' = tk /\ UNCHANGED <<had, tbase, rbak, nr, tk>>
\* The record of a write that a stop cut off cannot tell the text of Holon from the same text typed by the person
SameText == IF AboutToWrite THEN {file[b] : b \in {x \in Blocks : file[x] = intent[x] /\ file[x] \notin {base[x], disk[x]}}} \ {0} ELSE {}
Crash ==
    /\ nc < MaxCrash /\ (job.kind # "none" \/ dver # ver)
    /\ job' = NoJob /\ seen' = base /\ nc' = nc + 1 /\ store' = disk /\ ver' = dver
    /\ unsaved' = unsaved \cup LostWith(disk)
    /\ replaced' = replaced \cup SameText
    /\ Starts(RecRule \in {"copies", "whole", "early", "today"})
    /\ UNCHANGED <<disk, file, base, intent, next, kept, nh, nf, dver, recver, bak, bakver, older, nb>>

(* A state that was on the disk once comes back: the user restores a backup, or  *)
(* the drive had only said that it saved. The files and the records stay.        *)
Backup ==
    /\ MaxBack > 0 /\ nb = 0 /\ bak # disk /\ bak' = disk /\ bakver' = dver
    /\ UNCHANGED <<disk, unsaved, store, file, base, intent, seen, job, next, replaced, kept, nh, nf, nc, ver, dver, recver, older, nb>>
GoBack ==
    /\ nb < MaxBack /\ bak # store /\ nb' = nb + 1
    /\ store' = bak /\ disk' = bak /\ ver' = bakver /\ dver' = bakver /\ job' = NoJob /\ seen' = base
    /\ older' = (bakver < recver)
    /\ unsaved' = unsaved \cup LostWith(bak)
    /\ Starts(RecRule \in {"copies", "whole", "early", "today"})
    /\ UNCHANGED <<file, base, intent, next, replaced, kept, nh, nf, nc, recver, bak, bakver>>
(* Commits of the record store that were reported as done are gone at the next start. The files and *)
(* the kept copies stay. The record that comes back can also be the last one: then the mark gives a false alarm.   *)
RecSave ==
    /\ MaxRecBack > 0 /\ nr = 0
    /\ rbak' = [base |-> base, intent |-> intent, recver |-> recver, disk |-> disk, dver |-> dver, tk |-> tk] /\ rbak' # rbak
    /\ UNCHANGED <<disk, unsaved, store, file, base, intent, seen, job, next, replaced, kept, nh, nf, nc, back, had, tbase, nr, doubt, mark>>
RecBack ==
    /\ nr < MaxRecBack /\ nr' = nr + 1 /\ base' = rbak.base /\ intent' = rbak.intent /\ recver' = rbak.recver
    /\ disk' = (IF Together THEN rbak.disk ELSE disk) /\ dver' = (IF Together THEN rbak.dver ELSE dver)
    /\ store' = disk' /\ ver' = dver' /\ job' = NoJob /\ seen' = base' /\ older' = (dver' < recver') /\ doubt' = (RecRule # "none")
    /\ tk' = rbak.tk /\ amb' = rbak.tk
    /\ unsaved' = unsaved \cup LostWith(disk')
    /\ UNCHANGED <<file, next, replaced, kept, nh, nf, nc, bak, bakver, nb, had, tbase, rbak>>

\* the first look after a start found nothing to do
FirstLookEnds == /\ doubt /\ RecRule \in {"whole", "early", "today"} /\ job.kind = "none" /\ dver = ver /\ ~MayRead /\ ~MayWrite /\ doubt' = FALSE
                 /\ UNCHANGED <<disk, unsaved, store, file, base, intent, seen, job, next, replaced, kept, nh, nf, nc, back, had, tbase, rbak, nr, mark>>
System == \/ Stamp \/ FirstLookEnds \/ WriteFile
          \/ Decide /\ tk' = (IF ReadAgain THEN tk ELSE Marked) /\ UNCHANGED <<had, tbase, rbak, nr, doubt, amb>>
          \/ DecideWrite /\ tk' = (tk /\ ~Intent) /\ UNCHANGED <<had, tbase, rbak, nr, doubt, amb>>
          \/ /\ Save \/ Read \/ ApplyChecked \/ (\E b \in Blocks : ApplyBlock(b)) \/ ApplyEnd
             /\ UNCHANGED rec
Quiet == job.kind = "none" /\ dver = ver /\ ~MayRead /\ ~MayWrite
Rest == Quiet /\ UNCHANGED vars
User == \E b \in Blocks : \E v \in {0, next} \cup had[b] : UserInHolon(b, v) \/ UserInEditor(b, v)
Next == System \/ User \/ Crash \/ (Backup /\ UNCHANGED rec) \/ GoBack \/ RecSave \/ RecBack \/ Rest
Spec == Init /\ [][Next]_vars /\ WF_vars(System)

(* Every text that a user made is somewhere, or a user replaced it who saw it *)
NoLoss == \A v \in 1..(next - 1) : v \in replaced \cup unsaved \cup Vals(store) \cup Vals(file) \cup kept
(* At rest the file and the store hold the same text: no outside edit waits *)
NothingWaits == Quiet => file = store
(* At the first look after a start Holon takes no whole page and no whole file away without a copy. Only the step *)
(* that carries a job out counts: the person can delete the page or the file too while a job is under way         *)
Done(k) == job.kind = k /\ job'.kind = "stamp"
WholeKept == [][/\ Done("apply") /\ Whole(store, store') => Vals(store) \subseteq kept'
                /\ Done("write") /\ Whole(file, file') => Vals(file) \subseteq kept']_vars
(* A take-in changes nothing as long as nobody saved the file in an editor *)
OnlyTyped == [][Done("apply") /\ nf = 0 => store' = store]_vars
=============================================================================
