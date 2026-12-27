------------------------------ MODULE FileMove ------------------------------
(***************************************************************************)
(* Lines that go from one page file to another (#1987): several lines, two *)
(* files. Per file ONE record: for each line the text of the last sync and *)
(* whether the file holds it as a copy. A store change and a file write go *)
(* through only if the values that they were decided on are still current. *)
(* The store and the records are saved later than they change: a crash     *)
(* brings back the saved state of both.                                    *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS Blocks, MaxHolon, MaxFile, MaxCrash,
    Checked,      \* store and file change only when the decision is still right
    CopyNoBase,   \* the record of a copy says nothing about the line: no merge base, no deletion
    SeeStamp,     \* the record holds the stamp of the file too: a save with the same text is seen
    LastOne,      \* a line that is gone from its file stays when the other file still has it
    ReadFirst,    \* a copy becomes one with the line only when no save of the old file is unread
    SameIsCopy,   \* the old file of a moved line shows the text of the new one: the person copied it
    CopyRecorded, \* the record of a file says that it holds the line as a copy
    ReadAllFirst, \* a line that is gone from its file is not deleted while an unread file holds it
    LineWaits,    \* only the line waits for the other file, not the whole file
    SavedFirst,   \* a record is saved, and a file written, only when the store change before it is saved
    Intent,       \* the text to be written is in the saved record before the write
    UnsureKeeps,  \* after a crash in the middle of a read or a write, a replaced text is kept as a copy
    Marked        \* the saved record says that a file is being taken in, before the store changes

Files == {"A", "B"}
Other(f) == IF f = "A" THEN "B" ELSE "A"
Gone == [val |-> 0, home |-> "none"]

VARIABLES store,    \* line -> [val, home]
          file,     \* file -> line -> value of the line in it, 0 = not in it
          rec,      \* file -> line -> [val, copy]: the record of the last sync
          stamp,    \* file -> line -> 0: read, 1: a save since then, 2: that save is being read
          job, clip,
          cut,      \* ghost: the text that only the last cut took away, and no edit; a paste brings it back
          twin,     \* ghost: the person made the second copy; else it is Holon's own, on its way out
          next, replaced, kept, nh, nf, nc,
          dstore,   \* the saved store
          drec,     \* the saved records. cur: the saved stamp is the stamp of the file. tk: the
                    \* record of the file changes with a store change that may be saved before it. open: a write whose end is not saved: its text and its lines
          fresh,    \* file -> the store change below its record is saved
          boot      \* what the start found in the saved records and no read has answered yet:
                    \* file -> amb: lines that the store may have taken in; open: as above
vars == <<store, file, rec, stamp, job, clip, cut, twin, next, replaced, kept, nh, nf, nc, dstore, drec, boot, fresh>>

Zero == [b \in Blocks |-> 0]
NoOpen == [bs |-> {}, t |-> Zero]
NoBoot == [amb |-> {}, open |-> NoOpen]
Rec(v, cp) == [val |-> v, copy |-> cp]
NoRec == [b \in Blocks |-> Rec(0, FALSE)]
NoJob == [kind |-> "none", f |-> "A", bs |-> {}, c |-> Zero, st |-> [b \in Blocks |-> Gone],
          to |-> [b \in Blocks |-> Gone], r |-> NoRec, keep |-> {}, reborn |-> {}]
Start == CHOOSE m \in [Blocks -> 1..Cardinality(Blocks)] : \A x, y \in Blocks : x # y => m[x] # m[y]
Homes == CHOOSE m \in [Blocks -> Files] : Cardinality(Blocks) = 1 \/ \E x, y \in Blocks : m[x] # m[y]

Init ==
    /\ store = [b \in Blocks |-> [val |-> Start[b], home |-> Homes[b]]]
    /\ file = [f \in Files |-> [b \in Blocks |-> IF Homes[b] = f THEN Start[b] ELSE 0]]
    /\ rec = [f \in Files |-> [b \in Blocks |-> Rec(IF Homes[b] = f THEN Start[b] ELSE 0, FALSE)]]
    /\ stamp = [f \in Files |-> Zero]
    /\ job = NoJob /\ clip = Zero /\ cut = Zero /\ twin = [b \in Blocks |-> FALSE]
    /\ next = Cardinality(Blocks) + 1 /\ replaced = {} /\ kept = {}
    /\ nh = 0 /\ nf = 0 /\ nc = 0
    /\ dstore = store /\ boot = [f \in Files |-> NoBoot] /\ fresh = [f \in Files |-> TRUE]
    /\ drec = [r |-> rec, cur |-> [f \in Files |-> TRUE], tk |-> [f \in Files |-> FALSE], open |-> [f \in Files |-> NoOpen]]

(* The user in Holon: new text, delete, move to the other page *)
HolonDo(b, st) ==
    /\ nh < MaxHolon /\ store[b] # Gone
    /\ store' = [store EXCEPT ![b] = st] /\ nh' = nh + 1
    /\ replaced' = IF st.val = store[b].val THEN replaced ELSE replaced \cup {store[b].val}
    /\ next' = IF st.val = next THEN next + 1 ELSE next
    /\ cut' = IF st.val # store[b].val /\ cut[b] = store[b].val THEN [cut EXCEPT ![b] = 0] ELSE cut
    /\ UNCHANGED <<file, rec, stamp, job, clip, twin, kept, nf, nc, dstore, drec, boot, fresh>>
Holon == \E b \in Blocks :
    \/ HolonDo(b, [store[b] EXCEPT !.val = next])
    \/ HolonDo(b, Gone)
    \/ HolonDo(b, [store[b] EXCEPT !.home = Other(store[b].home)])

(* An edit in f is an edit of the line itself, not of a copy: the other file holds it   *)
(* only because a move is in progress, and f is the line's file now or was it before.    *)
(* A line with the same text is one with the line as soon as Holon moves the line to it. *)
Known(g, b) == (rec[g][b].val = file[g][b] /\ ~rec[g][b].copy) \/ store[b] = [val |-> file[g][b], home |-> g]
OfTheLine(f, b) == Known(Other(f), b) /\ (store[b].home = f \/ Known(f, b))
(* Holon is taking it out of the other file at this moment: the move counts as finished *)
GoesThere(f, b) == /\ job.kind = "write" /\ job.f = Other(f) /\ b \in job.bs /\ job.r[b].val = 0
                   /\ stamp[Other(f)][b] = 0
(* A cut and a paste back with no read between: the file is as at the last sync, and the line changed since *)
AsRead(f, b, v) == v = rec[f][b].val /\ store[b].val # v
(* The user in the editor, one save each: new text, cut, copy, paste *)
Save(f, b, v) ==
    /\ nf < MaxFile /\ nf' = nf + 1
    /\ file' = [file EXCEPT ![f][b] = v]
    /\ next' = IF v = next THEN next + 1 ELSE next
    /\ stamp' = [stamp EXCEPT ![f] = [x \in Blocks |-> 1]]
    /\ LET ends == file[f][b] # 0 /\ (file[Other(f)][b] # file[f][b] \/ (v = 0 /\ GoesThere(f, b))
                                      \/ (v # 0 /\ (~twin[b] \/ OfTheLine(f, b))))
       IN /\ replaced' = (IF ends THEN replaced \cup {file[f][b]} ELSE replaced)
                              \ (IF AsRead(f, b, v) THEN {} ELSE {v} \cap {cut[b]})
          /\ cut' = [cut EXCEPT ![b] = IF v = 0 /\ ends /\ file[f][b] \notin replaced THEN file[f][b]
                                       ELSE IF v = @ \/ (v # 0 /\ ends /\ file[f][b] = @) THEN 0 ELSE @]
    /\ twin' = [twin EXCEPT ![b] = (v # 0 /\ v = file[Other(f)][b])]
    /\ drec' = [drec EXCEPT !.cur[f] = FALSE]
    /\ UNCHANGED <<store, rec, job, kept, nh, nc, dstore, boot, fresh>>
Editor == \E f \in Files, b \in Blocks :
    \/ file[f][b] # 0 /\ Save(f, b, next) /\ UNCHANGED clip
    \/ file[f][b] # 0 /\ Save(f, b, 0) /\ clip' = [clip EXCEPT ![b] = file[f][b]]
    \/ file[f][b] = 0 /\ file[Other(f)][b] # 0 /\ Save(f, b, file[Other(f)][b]) /\ UNCHANGED clip
    \/ file[f][b] = 0 /\ clip[b] # 0 /\ file[Other(f)][b] = 0 /\ Save(f, b, clip[b]) /\ UNCHANGED clip

(* What a line of a file that was read means. c = its text on disk, r = its record, *)
(* st = the store, o = its record in the other file, w = the text of an open write  *)
(* amb = the store may have taken this line in after its record was saved           *)
Meaning(f, c, r, st, o, amb) ==
    LET same == [to |-> st, keep |-> {}, r |-> Rec(c, c # 0 /\ r.copy)]
        g == Other(f)
        \* text that both sides changed: the text of the file stands, the other one is kept beside it
        Merge(v, b, s) == IF v = b \/ v = s THEN [v |-> s, k |-> {}]
                          ELSE IF s = b THEN [v |-> v, k |-> {}] ELSE [v |-> v, k |-> {s}]
    IN
    CASE amb /\ c # 0 /\ c = r.val /\ st = Gone ->                   \* deleted in Holon, or cut here and pasted back: it stays
            [to |-> [val |-> c, home |-> f], keep |-> {}, r |-> Rec(c, FALSE)]
      [] amb /\ c # 0 /\ c = r.val /\ st.home = g -> [same EXCEPT !.r = Rec(c, TRUE)]   \* the rest of a move, or a copy: a copy
      [] amb /\ c # 0 /\ c = r.val /\ st.val # c -> [same EXCEPT !.keep = {c}]
      [] c = 0 /\ r.val # 0 /\ st.home = f /\ ~(r.copy /\ CopyNoBase) ->   \* cut from its own file; a copy that goes is only a copy
            IF o.val # 0 /\ o.copy                                  \*  the other file has it: a move
            THEN LET m == Merge(o.val, r.val, st.val)
                 IN [to |-> [val |-> m.v, home |-> g], keep |-> m.k, r |-> Rec(0, FALSE)]
            ELSE IF LastOne /\ o.val # 0                            \*  the move to f is not finished: back to g
            THEN [to |-> [st EXCEPT !.home = g], keep |-> {}, r |-> Rec(0, FALSE)]
            ELSE IF st.val # r.val THEN [same EXCEPT !.r = Rec(0, FALSE)]  \* Holon changed it: it stays
            ELSE [to |-> Gone, keep |-> {}, r |-> Rec(0, FALSE)]
      [] c # 0 /\ st = Gone ->
            IF r.val # 0 /\ c = r.val THEN same                     \* Holon deleted it, the file did not change it
            ELSE [to |-> [val |-> c, home |-> f], keep |-> {}, r |-> Rec(c, FALSE)]
      [] c # 0 /\ st.home = f ->
            LET m == Merge(c, IF r.copy /\ CopyNoBase THEN 0 ELSE r.val, st.val)  \* a copy is no base for the line
            IN [to |-> [val |-> m.v, home |-> f], keep |-> m.k, r |-> Rec(c, FALSE)]
      [] c # 0 /\ st.home = g                                       \* pasted here, its page is elsewhere
         /\ (r.val = 0 \/ r.copy \/ (SameIsCopy /\ c # r.val /\ c = st.val)) ->
            [to |-> st, keep |-> {}, r |-> Rec(c, TRUE)]
      [] c # 0 /\ st.home = g ->                                    \* Holon moved it away, the file changed its text
            LET m == Merge(c, r.val, st.val)
            IN [to |-> [val |-> m.v, home |-> g], keep |-> m.k, r |-> Rec(c, FALSE)]
      [] OTHER -> same

(* The text that a file must have *)
Owed(f, b) == IF store[b].home = f THEN store[b].val
              ELSE IF rec[f][b].copy /\ CopyRecorded /\ store[b] # Gone THEN rec[f][b].val ELSE 0

Changed(f, b) == IF SeeStamp THEN stamp[f][b] # 0 ELSE file[f][b] # rec[f][b].val
\* the old file of the line first
Waits(f, b) == /\ store[b].home = f /\ Changed(Other(f), b)
               /\ \/ ReadFirst /\ rec[Other(f)][b].val # 0
                  \/ ReadAllFirst /\ file[f][b] = 0 /\ file[Other(f)][b] # 0
ToRead(f) == {b \in Blocks : Changed(f, b) /\ ~Waits(f, b)}
MayRead(f) == job.kind = "none" /\ ToRead(f) # {} /\ (LineWaits \/ \A b \in Blocks : Changed(f, b) => ~Waits(f, b))
MayAdopt(f, b) == job.kind = "none" /\ store[b] = Gone /\ rec[f][b].copy /\ ~Changed(f, b)
               /\ (ReadFirst => ~Changed(Other(f), b) /\ (rec[Other(f)][b].val = 0 \/ rec[Other(f)][b].copy))   \* the original has left its file
\* the page of the copy: Holon moved the line here, or deleted the original
Settle(f, b) == job.kind = "none" /\ rec[f][b].copy /\ store[b].home = f /\ ~Changed(f, b)
             /\ (ReadFirst => ~Changed(Other(f), b))
\* the record after a write that a crash cut off: a line that shows the text of that write was written by Holon
Base(f, b) == IF b \in boot[f].open.bs /\ file[f][b] = boot[f].open.t[b] THEN Rec(file[f][b], FALSE) ELSE rec[f][b]
Unsure(f, b) == b \in boot[f].amb \cup boot[f].open.bs
Read(f) ==
    /\ MayRead(f)
    /\ LET g == Other(f)
           m0 == [b \in Blocks |-> Meaning(f, file[f][b], Base(f, b), store[b], rec[g][b], Unsure(f, b))]
           \* after a crash with a mark or an open write the record can be older than the file: a text of the store goes only with a copy
           unsure(b) == UnsureKeeps /\ Unsure(f, b) /\ m0[b].to.val # store[b].val /\ store[b] # Gone
           m == [b \in Blocks |-> IF unsure(b) THEN [m0[b] EXCEPT !.keep = @ \cup {store[b].val}] ELSE m0[b]]
           bs == ToRead(f)
       IN /\ drec' = IF Marked THEN [drec EXCEPT !.tk[f] = TRUE] ELSE drec
          /\ job' = [kind |-> "apply", f |-> f, bs |-> bs, c |-> file[f], st |-> store,
                  to |-> [b \in Blocks |-> IF b \in bs THEN m[b].to ELSE Gone],
                  r |-> [b \in Blocks |-> IF b \in bs THEN m[b].r ELSE Rec(0, FALSE)],
                  keep |-> UNION {m[b].keep : b \in bs},
                  reborn |-> {b \in bs : m[b].to = Gone /\ store[b] # Gone /\ file[g][b] # 0}]
          /\ stamp' = [stamp EXCEPT ![f] = [b \in Blocks |-> IF b \in bs THEN 2 ELSE @[b]]]
    /\ UNCHANGED <<store, file, rec, clip, cut, twin, next, replaced, kept, nh, nf, nc, dstore, boot, fresh>>
Apply ==
    /\ job.kind = "apply"
    /\ LET f == job.f IN
       IF ~Checked \/ \A b \in job.bs : store[b] = job.st[b]
       THEN /\ store' = [b \in Blocks |-> IF b \in job.bs THEN job.to[b] ELSE store[b]]
            /\ kept' = kept \cup job.keep
            /\ rec' = [rec EXCEPT ![f] = [b \in Blocks |-> IF b \in job.bs THEN job.r[b] ELSE @[b]]]
            /\ stamp' = [stamp EXCEPT ![f] = [b \in Blocks |-> IF @[b] = 2 THEN 0 ELSE @[b]]]
            /\ boot' = [boot EXCEPT ![f] = [amb |-> @.amb \ job.bs, open |-> [@.open EXCEPT !.bs = @ \ job.bs]]]
       ELSE stamp' = [stamp EXCEPT ![f] = [b \in Blocks |-> IF b \in job.bs THEN 1 ELSE @[b]]]
            /\ UNCHANGED <<store, kept, rec, boot>>
    /\ fresh' = [fresh EXCEPT ![job.f] = @ /\ (rec' = rec \/ dstore = store')]
    /\ job' = NoJob
    /\ UNCHANGED <<file, clip, cut, twin, next, replaced, nh, nf, nc, dstore, drec>>

(* The original was deleted: the file with the copy owns the line from now on *)
Adopt(f, b) ==
    /\ MayAdopt(f, b)
    /\ store' = [store EXCEPT ![b] = [val |-> rec[f][b].val, home |-> f]]
    /\ rec' = [rec EXCEPT ![f][b].copy = FALSE] /\ fresh' = [fresh EXCEPT ![f] = FALSE]
    /\ UNCHANGED <<file, stamp, job, clip, cut, twin, next, replaced, kept, nh, nf, nc, dstore, drec, boot>>
(* Holon moved the line to the page that holds a copy of it *)
SettleHere(f, b) ==
    /\ Settle(f, b)
    /\ rec' = [rec EXCEPT ![f][b].copy = FALSE] /\ fresh' = [fresh EXCEPT ![f] = @ /\ dstore = store]
    /\ kept' = IF rec[f][b].val # store[b].val THEN kept \cup {rec[f][b].val} ELSE kept
    /\ UNCHANGED <<store, file, stamp, job, clip, cut, twin, next, replaced, nh, nf, nc, dstore, drec, boot>>

\* a moved line leaves its old file only when the new file holds it now
HeldThere(f, b) == ~LastOne \/ store[b].home # Other(f) \/ (rec[Other(f)][b].val # 0 /\ ~Changed(Other(f), b))
ToWrite(f) == {b \in Blocks : /\ ~Changed(f, b) /\ Owed(f, b) # rec[f][b].val
                              /\ (Owed(f, b) # 0 \/ HeldThere(f, b))
                              /\ ~(rec[f][b].copy /\ (store[b] = Gone \/ store[b].home = f))}   \* it takes over soon
Unread(f) == \E b \in Blocks : Changed(f, b) /\ (LineWaits => ~Waits(f, b))
StoreSaved == ~SavedFirst \/ dstore = store
MayWrite(f) == job.kind = "none" /\ ~Unread(f) /\ ToWrite(f) # {}
CurNow == [f \in Files |-> \A b \in Blocks : stamp[f][b] = 0]
\* a mark or an open write of a start that no read has answered yet stays in the saved record
Saved == [r |-> rec, cur |-> CurNow, tk |-> [f \in Files |-> boot[f].amb # {}], open |-> [f \in Files |-> boot[f].open]]
\* a save writes the record of one file
SaveOne(f) == [r |-> [drec.r EXCEPT ![f] = Saved.r[f]], cur |-> [drec.cur EXCEPT ![f] = Saved.cur[f]],
               tk |-> [drec.tk EXCEPT ![f] = Saved.tk[f]], open |-> [drec.open EXCEPT ![f] = Saved.open[f]]]
(* The write is decided on the saved store, and its text is in the saved record of its file before it starts *)
Decide(f) ==
    /\ MayWrite(f) /\ StoreSaved
    /\ LET bs == ToWrite(f)  t == [b \in Blocks |-> IF b \in bs THEN Owed(f, b) ELSE file[f][b]] IN
       /\ job' = [NoJob EXCEPT !.kind = "write", !.f = f, !.bs = bs, !.c = file[f],
                    !.r = [b \in Blocks |-> IF b \in bs THEN Rec(t[b], FALSE) ELSE Rec(0, FALSE)]]
       /\ drec' = IF Intent THEN [SaveOne(f) EXCEPT !.open[f] = [bs |-> bs, t |-> [b \in Blocks |-> IF b \in bs THEN t[b] ELSE 0]]] ELSE SaveOne(f)
    /\ UNCHANGED <<dstore, fresh, boot, store, file, rec, stamp, clip, cut, twin, next, replaced, kept, nh, nf, nc>>
Write ==
    /\ job.kind = "write"
    /\ LET f == job.f IN
       IF ~Checked \/ (file[f] = job.c /\ ~\E b \in job.bs : Changed(f, b))
       THEN /\ file' = [file EXCEPT ![f] = [b \in Blocks |-> IF b \in job.bs THEN job.r[b].val ELSE @[b]]]
            /\ rec' = [rec EXCEPT ![f] = [b \in Blocks |-> IF b \in job.bs THEN job.r[b] ELSE @[b]]]
            /\ drec' = [drec EXCEPT !.cur[f] = FALSE]
       ELSE UNCHANGED <<file, rec, drec>>
    /\ job' = NoJob
    /\ UNCHANGED <<store, stamp, clip, cut, twin, next, replaced, kept, nh, nf, nc, dstore, boot, fresh>>

(* The save of the store, then of the records. It is due when a change was made since the last save, also when the *)
(* store holds the same again: the net compares numbers of changes *)
SaveStore ==
    /\ (dstore # store \/ \E f \in Files : ~fresh[f]) /\ dstore' = store /\ fresh' = [f \in Files |-> TRUE]
    /\ UNCHANGED <<store, file, rec, stamp, job, clip, cut, twin, next, replaced, kept, nh, nf, nc, drec, boot>>
\* a record is saved as soon as its own store change is saved, also while the store goes on to change
SaveRecords == \E f \in Files :
    /\ (job.kind = "none" \/ job.f # f) /\ (SavedFirst => fresh[f])
    /\ drec # SaveOne(f) /\ drec' = SaveOne(f)
    /\ UNCHANGED <<store, file, rec, stamp, job, clip, cut, twin, next, replaced, kept, nh, nf, nc, dstore, boot, fresh>>
(* What the user typed in Holon and nothing saved is lost with the crash: counted as replaced *)
Crash ==
    /\ nc < MaxCrash /\ (job.kind # "none" \/ dstore # store \/ drec # Saved) /\ job' = NoJob /\ nc' = nc + 1
    /\ store' = dstore /\ rec' = drec.r /\ fresh' = [f \in Files |-> TRUE]
    /\ replaced' = replaced \cup ({store[b].val : b \in Blocks} \
                       ({0} \cup kept \cup {dstore[b].val : b \in Blocks} \cup {file[f][b] : f \in Files, b \in Blocks}))
    /\ stamp' = [f \in Files |-> [b \in Blocks |-> IF drec.cur[f] /\ ~drec.tk[f] THEN 0 ELSE 1]]
    /\ boot' = [f \in Files |-> [amb |-> IF drec.tk[f] THEN Blocks ELSE {}, open |-> IF drec.cur[f] THEN NoOpen ELSE drec.open[f]]]
    /\ UNCHANGED <<file, clip, cut, twin, next, kept, nh, nf, dstore, drec>>

System == Apply \/ Write \/ SaveStore \/ SaveRecords
          \/ \E f \in Files : Read(f) \/ Decide(f) \/ \E b \in Blocks : Adopt(f, b) \/ SettleHere(f, b)
Quiet == /\ job.kind = "none"
         /\ \A f \in Files : ~MayRead(f) /\ ~MayWrite(f) /\ \A b \in Blocks : ~MayAdopt(f, b) /\ ~Settle(f, b)
Rest == Quiet /\ dstore = store /\ drec = Saved
Next == System \/ Holon \/ Editor \/ Crash \/ (Rest /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(System)

Texts == {store[b].val : b \in Blocks} \cup {file[f][b] : f \in Files, b \in Blocks} \cup kept
NoLoss == \A v \in 1..(next - 1) : v \in replaced \cup Texts
NothingWaits == Quiet => \A f \in Files, b \in Blocks : file[f][b] = Owed(f, b)
(* At rest the line is in the file of its page, and a second file only as a recorded copy *)
OneHome == Quiet => \A f \in Files, b \in Blocks : file[f][b] # 0 => store[b].home = f \/ rec[f][b].copy
(* No line is deleted from the store that another file holds: it would come back without what only the store has *)
NotReborn == job.reborn = {}
Ends == <>[]Quiet
=============================================================================
