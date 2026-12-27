------------------------------ MODULE FileCrash -----------------------------
(***************************************************************************)
(* The rule of the file sync (#1987), one page                             *)
(* file and its page in the store. A decision and its effect are two       *)
(* steps; the user can act in Holon or in another editor between them.     *)
(* Values are unique numbers: every user edit makes a new one, 0 = the     *)
(* block is not there. Each rule is a switch, so that a run shows what is  *)
(* lost without it.                                                        *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS
    Blocks, MaxHolon, MaxFile, MaxCrash,
    StoreCAS,        \* the store changes only if each touched block has the value decided on, in one commit
    SendOnlyChanged, \* a read sends nothing for a block that the file did not change
    FileCAS,         \* the file is written or removed only if it has the text decided on
    StampLate,       \* a file counts as read only after its change is in the store
    Intent,          \* the text to be written is recorded before the write
    SavedFirst,      \* Holon records and writes out only a store state that is on the disk
    MaxBack,         \* how often the store goes back to an older saved state (a backup, a power loss)
    KnowsOlder,      \* the record holds the version of the store; an older store takes the file, with a copy
    IntentVersion    \* the text to be written is recorded with the version of the store too

VARIABLES disk, unsaved, store, file, base, intent, seen, job, next, replaced, kept, nh, nf, nc,
          ver, dver, recver, \* the version of the store, of its state on the disk, and the one of the record
          bak, bakver,   \* the older state of the store that can come back
          older, nb      \* the store does not contain the version of the record
back == <<ver, dver, recver, bak, bakver, older, nb>>
vars == <<disk, unsaved, store, file, base, intent, seen, job, next, replaced, kept, nh, nf, nc, back>>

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

(* The user *)
UserInHolon(b, v) ==
    /\ nh < MaxHolon /\ store[b] # 0 /\ v \in {0, next}
    /\ store' = [store EXCEPT ![b] = v]
    /\ replaced' = replaced \cup {store[b]}
    /\ next' = IF v = 0 THEN next ELSE next + 1
    /\ nh' = nh + 1 /\ ver' = ver + 1
    /\ UNCHANGED <<disk, unsaved, file, base, intent, seen, job, kept, nf, nc, dver, recver, bak, bakver, older, nb>>

UserInEditor(b, v) ==
    /\ nf < MaxFile /\ file[b] # 0 /\ v \in {0, next}
    /\ file' = [file EXCEPT ![b] = v]
    /\ replaced' = replaced \cup {file[b]}
    /\ next' = IF v = 0 THEN next ELSE next + 1
    /\ nf' = nf + 1
    /\ UNCHANGED <<disk, unsaved, store, base, intent, seen, job, kept, nh, nc, back>>

(* Reading a changed file in *)
Older == older /\ KnowsOlder
MayRead == job.kind = "none" /\ (Older \/ (file # base /\ (StampLate \/ file # seen)))
Read ==
    /\ MayRead
    /\ job' = [NoJob EXCEPT !.kind = "read", !.f = file]
    /\ seen' = file
    /\ UNCHANGED <<disk, unsaved, store, file, base, intent, next, replaced, kept, nh, nf, nc, back>>

(* The recorded intent proves that a text in the file came from Holon. It    *)
(* does not prove that the file ever held it, so the store side uses the base. *)
FileMoved(b) == job.f[b] \notin {base[b], intent[b]}
StoreMoved(b) == store[b] # base[b]
Send(b) == IF Older THEN job.f[b] # store[b] ELSE
           \/ /\ FileMoved(b) /\ job.f[b] # store[b]
              /\ ~(StoreMoved(b) /\ job.f[b] = 0)
           \/ ~SendOnlyChanged /\ ~FileMoved(b) /\ store[b] # 0
Decide ==
    /\ job.kind = "read"
    /\ LET todo == {b \in Blocks : Send(b)}
       IN  job' = [job EXCEPT !.kind = "apply", !.exp = store, !.todo = todo,
                     !.w = [b \in Blocks |-> IF Older \/ FileMoved(b) THEN job.f[b] ELSE store[b]],
                     !.keep = {store[b] : b \in {x \in todo : (Older \/ FileMoved(x)) /\ StoreMoved(x)}} \ {0}]
    /\ UNCHANGED <<disk, unsaved, store, file, base, intent, seen, next, replaced, kept, nh, nf, nc, back>>

(* The record is a commit of its own, after the save of the store change *)
Record(f) == UNCHANGED <<base, intent, recver, older>> /\ job' = [NoJob EXCEPT !.kind = "stamp", !.f = f, !.v = ver']

ApplyChecked ==
    /\ StoreCAS /\ job.kind = "apply"
    /\ IF \A b \in job.todo : store[b] = job.exp[b]
       THEN /\ store' = [b \in Blocks |-> IF b \in job.todo THEN job.w[b] ELSE store[b]]
            /\ kept' = kept \cup job.keep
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

Stamp ==
    /\ job.kind = "stamp" /\ (SavedFirst => dver >= job.v)
    /\ base' = job.f /\ intent' = job.f /\ job' = NoJob /\ recver' = job.v /\ older' = FALSE
    /\ UNCHANGED <<disk, unsaved, store, file, seen, next, replaced, kept, nh, nf, nc, ver, dver, bak, bakver, nb>>

(* Writing the page to its file; an empty page removes the file *)
MayWrite == job.kind = "none" /\ ~Older /\ file = base /\ store # base /\ (SavedFirst => dver = ver)
DecideWrite ==
    /\ MayWrite
    /\ job' = [NoJob EXCEPT !.kind = "write", !.f = store, !.exp = file, !.v = ver]
    /\ intent' = IF Intent THEN store ELSE intent
    /\ recver' = IF Intent /\ IntentVersion THEN ver ELSE recver
    /\ UNCHANGED <<disk, unsaved, store, file, base, seen, next, replaced, kept, nh, nf, nc, ver, dver, bak, bakver, older, nb>>
WriteFile ==
    /\ job.kind = "write"
    /\ IF ~FileCAS \/ file = job.exp
       THEN file' = job.f /\ job' = [NoJob EXCEPT !.kind = "stamp", !.f = job.f, !.v = job.v] /\ UNCHANGED intent
       ELSE job' = NoJob /\ intent' = base /\ UNCHANGED file
    /\ UNCHANGED <<disk, unsaved, store, base, seen, next, replaced, kept, nh, nf, nc, back>>

(* The save of the store is a step of its own, and a crash loses what was not saved yet. *)
(* What the user typed in Holon and no file has is lost with it: named here. *)
Save ==
    /\ dver # ver /\ disk' = store /\ dver' = ver
    /\ UNCHANGED <<unsaved, store, file, base, intent, seen, job, next, replaced, kept, nh, nf, nc, ver, recver, bak, bakver, older, nb>>
Crash ==
    /\ nc < MaxCrash /\ (job.kind # "none" \/ dver # ver)
    /\ job' = NoJob /\ seen' = base /\ nc' = nc + 1 /\ store' = disk /\ ver' = dver
    /\ unsaved' = unsaved \cup (Vals(store) \ (Vals(disk) \cup Vals(file)))
    /\ UNCHANGED <<disk, file, base, intent, next, replaced, kept, nh, nf, dver, recver, bak, bakver, older, nb>>

(* A state that was on the disk once comes back: the user restores a backup, or  *)
(* the drive had only said that it saved. The files and the records stay.        *)
Backup ==
    /\ MaxBack > 0 /\ nb = 0 /\ bak # disk /\ bak' = disk /\ bakver' = dver
    /\ UNCHANGED <<disk, unsaved, store, file, base, intent, seen, job, next, replaced, kept, nh, nf, nc, ver, dver, recver, older, nb>>
GoBack ==
    /\ nb < MaxBack /\ bak # store /\ nb' = nb + 1
    /\ store' = bak /\ disk' = bak /\ ver' = bakver /\ dver' = bakver /\ job' = NoJob /\ seen' = base
    /\ older' = (bakver < recver)
    /\ unsaved' = unsaved \cup (Vals(store) \ (Vals(bak) \cup Vals(file)))
    /\ UNCHANGED <<file, base, intent, next, replaced, kept, nh, nf, nc, recver, bak, bakver>>

System == Save \/ Read \/ Decide \/ ApplyChecked \/ (\E b \in Blocks : ApplyBlock(b)) \/ ApplyEnd
          \/ Stamp \/ DecideWrite \/ WriteFile
Quiet == job.kind = "none" /\ dver = ver /\ ~MayRead /\ ~MayWrite
Rest == Quiet /\ UNCHANGED vars
User == \E b \in Blocks, v \in {0, next} : UserInHolon(b, v) \/ UserInEditor(b, v)
Next == System \/ User \/ Crash \/ Backup \/ GoBack \/ Rest
Spec == Init /\ [][Next]_vars /\ WF_vars(System)

(* Every text that a user made is somewhere, or a user replaced it who saw it *)
NoLoss == \A v \in 1..(next - 1) : v \in replaced \cup unsaved \cup Vals(store) \cup Vals(file) \cup kept
(* At rest the file and the store hold the same text: no outside edit waits *)
NothingWaits == Quiet => file = store
(* A text that a user replaced does not come back, not as a copy either *)
NoComeBack == Quiet => (Vals(store) \cup kept) \cap replaced = {}
(* The work ends when the user stops *)
Ends == <>[]Quiet
=============================================================================
