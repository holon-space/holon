------------------------------ MODULE FileMove ------------------------------
(***************************************************************************)
(* Lines that go from one page file to another: several lines, two         *)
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
    Marked,       \* the saved record says that a file is being taken in, before the store changes
    Spare,        \* ids that no line has at the start: a copy that becomes a line of its own gets one
    OwnWaits,     \* a copy becomes a line of its own only while the original is in its file and no save there is unread
    MaxBad,       \* how often a save makes a text that Holon must refuse: the file is not taken in and not written
    EditFollows,  \* the new text of a line that lives on the other page is compared with the record, and goes to the line
    RefusedBase,  \* a refusal leaves the record as it is: the base is the text of the last sync
    RefusedUnread,\* a refused text counts as a save that is not read: nothing is written over it
    RefusedNames, \* Holon knows which lines stand in a refused text, and not only which stood there at the last sync
    RefusedOnlyNamed, \* a line waits for a refused file only when its text holds the line, or held it at the last sync
    LateCheck,    \* a store change that deletes a line is given up when a look that ended after the decision found the line in the other file
    SlowLook,     \* this look can also end after the store change: then the check sees nothing
    Hidden,       \* a line has a value in the store that no file shows, and Holon can change it
    HiddenBack    \* a take-in that deletes a line keeps this value in the record of its file, and a take-in that makes the line again
                  \* gives it back: "no"; "record": saved with the record, after the store change; "mark": with the mark, before it

Files == {"A", "B"}
Other(f) == IF f = "A" THEN "B" ELSE "A"
Gone == [val |-> 0, home |-> "none"]
Lines == Blocks \ Spare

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
          own,      \* file -> id written in it -> the line it stands for: another one until Holon wrote the new id
          split,    \* ghost: a line that was cut and pasted became another line
          fresh,    \* file -> the store change below its record is saved
          bad,      \* file -> its text is refused
          nb,
          boot,     \* what the start found in the saved records and no read has answered yet:
                    \* file -> amb: lines that the store may have taken in; open: as above
          hid, dhid,    \* line -> its hidden value in the store and in the saved store, 0 = none
          hold,     \* file -> line -> the hidden value of a line that a take-in of this file deleted. The newest one counts; no end after a day here
          want, dwant   \* ghost: the hidden value that the person set last, 0 = no demand: they deleted the line in Holon; and at the last save
hv == <<hid, dhid, hold, want, dwant>>
vars == <<hv, store, file, rec, stamp, job, clip, cut, twin, next, replaced, kept, nh, nf, nc, dstore, drec, boot, fresh, own, split, bad, nb>>
refusal == <<bad, nb>>

Zero == [b \in Blocks |-> 0]
NoOpen == [bs |-> {}, t |-> Zero]
NoBoot == [amb |-> {}, open |-> NoOpen]
Rec(v, cp) == [val |-> v, copy |-> cp]
NoRec == [b \in Blocks |-> Rec(0, FALSE)]
NoJob == [kind |-> "none", f |-> "A", bs |-> {}, c |-> Zero, st |-> [b \in Blocks |-> Gone],
          to |-> [b \in Blocks |-> Gone], r |-> NoRec, keep |-> {}, reborn |-> {}, hid |-> Zero]
Start == CHOOSE m \in [Lines -> 1..Cardinality(Lines)] : \A x, y \in Lines : x # y => m[x] # m[y]
Homes == CHOOSE m \in [Lines -> Files] : Cardinality(Lines) = 1 \/ \E x, y \in Lines : m[x] # m[y]
Same == [f \in Files |-> [b \in Blocks |-> b]]

Init ==
    /\ store = [b \in Blocks |-> IF b \in Spare THEN Gone ELSE [val |-> Start[b], home |-> Homes[b]]]
    /\ file = [f \in Files |-> [b \in Blocks |-> IF store[b].home = f THEN store[b].val ELSE 0]]
    /\ rec = [f \in Files |-> [b \in Blocks |-> Rec(file[f][b], FALSE)]]
    /\ stamp = [f \in Files |-> Zero]
    /\ job = NoJob /\ clip = Zero /\ cut = Zero /\ twin = [b \in Blocks |-> FALSE]
    /\ next = Cardinality(Lines) + 1 /\ replaced = {} /\ kept = {}
    /\ bad = [f \in Files |-> FALSE] /\ nb = 0
    /\ nh = 0 /\ nf = 0 /\ nc = 0 /\ own = Same /\ split = FALSE
    /\ dstore = store /\ boot = [f \in Files |-> NoBoot] /\ fresh = [f \in Files |-> TRUE]
    /\ drec = [r |-> rec, cur |-> [f \in Files |-> TRUE], tk |-> [f \in Files |-> FALSE], open |-> [f \in Files |-> NoOpen], own |-> Same, hold |-> [f \in Files |-> Zero]]
    /\ hid = [b \in Blocks |-> IF Hidden /\ b \in Lines THEN 1 ELSE 0] /\ dhid = hid /\ want = hid /\ dwant = hid /\ hold = [f \in Files |-> Zero]

(* The user in Holon: new text, delete, move to the other page *)
HolonDo(b, st) ==
    /\ nh < MaxHolon /\ store[b] # Gone
    /\ store' = [store EXCEPT ![b] = st] /\ nh' = nh + 1
    /\ replaced' = IF st.val = store[b].val THEN replaced ELSE replaced \cup {store[b].val}
    /\ next' = IF st.val = next THEN next + 1 ELSE next
    /\ cut' = IF st.val # store[b].val /\ cut[b] = store[b].val THEN [cut EXCEPT ![b] = 0] ELSE cut
    /\ hid' = (IF st = Gone THEN [hid EXCEPT ![b] = 0] ELSE hid) /\ want' = (IF st = Gone THEN [want EXCEPT ![b] = 0] ELSE want)
    /\ UNCHANGED <<file, rec, stamp, job, clip, twin, kept, nf, nc, dstore, drec, boot, fresh, own, split, dhid, hold, dwant>>
HolonHidden(b) ==
    /\ Hidden /\ nh < MaxHolon /\ store[b] # Gone /\ nh' = nh + 1
    /\ hid' = [hid EXCEPT ![b] = nh + 2] /\ want' = [want EXCEPT ![b] = nh + 2]
    /\ UNCHANGED <<store, file, rec, stamp, job, clip, cut, twin, next, replaced, kept, nf, nc, dstore, drec, boot, fresh, own, split, dhid, hold, dwant>>
Holon == \E b \in Blocks :
    \/ HolonHidden(b)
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
                   /\ stamp[Other(f)][b] = 0 /\ own[Other(f)][b] = b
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
    \* the save of a refused file corrects its text, or leaves the fault in it
    /\ \E x \in {FALSE, bad[f]} : bad' = [bad EXCEPT ![f] = x]
    /\ UNCHANGED <<store, rec, job, kept, nh, nc, dstore, boot, fresh, own, split, nb, hv>>
(* A save that puts a fault into the text and leaves the lines as they are, or takes the fault out *)
Spoil(f) ==
    /\ nb < MaxBad /\ ~bad[f] /\ nb' = nb + 1 /\ bad' = [bad EXCEPT ![f] = TRUE]
    /\ stamp' = [stamp EXCEPT ![f] = [x \in Blocks |-> 1]] /\ drec' = [drec EXCEPT !.cur[f] = FALSE]
    /\ UNCHANGED <<store, file, rec, job, clip, cut, twin, next, replaced, kept, nh, nf, nc, dstore, boot, fresh, own, split, hv>>
Correct(f) ==
    /\ bad[f] /\ bad' = [bad EXCEPT ![f] = FALSE]
    /\ stamp' = [stamp EXCEPT ![f] = [x \in Blocks |-> 1]] /\ drec' = [drec EXCEPT !.cur[f] = FALSE]
    /\ UNCHANGED <<store, file, rec, job, clip, cut, twin, next, replaced, kept, nh, nf, nc, dstore, boot, fresh, own, split, nb, hv>>
Editor == (\E f \in Files : Spoil(f) \/ Correct(f)) \/ \E f \in Files, b \in Blocks :
    \/ file[f][b] # 0 /\ Save(f, b, next) /\ UNCHANGED clip
    \/ file[f][b] # 0 /\ Save(f, b, 0) /\ clip' = [clip EXCEPT ![b] = file[f][b]]
    \/ file[f][b] = 0 /\ file[Other(f)][b] # 0 /\ Save(f, b, file[Other(f)][b]) /\ UNCHANGED clip
    \/ file[f][b] = 0 /\ clip[b] # 0 /\ file[Other(f)][b] = 0 /\ Save(f, b, clip[b]) /\ UNCHANGED clip

(* What a line of a file that was read means. c = its text on disk, r = its record, *)
(* st = the store, o = its record in the other file, w = the text of an open write  *)
(* amb = the store may have taken this line in after its record was saved           *)
\* Models: crates/holon-file-sync/src/lines.rs:meaning
\*   crates/holon-file-sync/src/lines.rs:merged_text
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
            IF ~EditFollows THEN [same EXCEPT !.r = Rec(c, FALSE)] ELSE
            LET m == Merge(c, r.val, st.val)
            IN [to |-> [val |-> m.v, home |-> g], keep |-> m.k, r |-> Rec(c, FALSE)]
      [] OTHER -> same

(* The text of a line in a file. A copy that became a line of its own is written with its old id until Holon writes *)
(* the new one *)
Shown(f, b) == IF \E a \in Blocks : a # b /\ own[f][a] = b /\ file[f][b] = 0
               THEN file[f][CHOOSE a \in Blocks : a # b /\ own[f][a] = b]
               ELSE IF own[f][b] # b /\ file[f][own[f][b]] = 0 THEN 0 ELSE file[f][b]

\* the ids that one line of the file concerns: the id written there and the line it stands for
Pair(f, b) == {a \in Blocks : a = b \/ own[f][a] = b \/ own[f][b] = a}

(* The text that a file must have *)
Owed(f, b) == IF store[b].home = f THEN store[b].val
              ELSE IF rec[f][b].copy /\ CopyRecorded /\ store[b] # Gone THEN rec[f][b].val ELSE 0

Changed(f, b) == IF SeeStamp THEN stamp[f][b] # 0 ELSE Shown(f, b) # rec[f][b].val
\* what Holon knows of a line in the other file
Seen(f, b) == IF bad[f] /\ ~RefusedNames THEN rec[f][b].val ELSE Shown(f, b)
\* a save of the other file that the line has to wait for
UnreadThere(g, b) == Changed(g, b) /\ (bad[g] /\ RefusedOnlyNamed => Seen(g, b) # 0 \/ rec[g][b].val # 0)
\* the old file of the line first
Waits(f, b) == /\ store[b].home = f /\ Changed(Other(f), b)
               /\ \/ ReadFirst /\ rec[Other(f)][b].val # 0
                  \/ ReadAllFirst /\ Shown(f, b) = 0 /\ Seen(Other(f), b) # 0
ToRead(f) == {b \in Blocks : Changed(f, b) /\ ~Waits(f, b)}
MayRead(f) == job.kind = "none" /\ ~bad[f] /\ ToRead(f) # {} /\ (LineWaits \/ \A b \in Blocks : Changed(f, b) => ~Waits(f, b))
MayAdopt(f, b) == job.kind = "none" /\ store[b] = Gone /\ rec[f][b].copy /\ ~Changed(f, b)
               /\ (ReadFirst => ~UnreadThere(Other(f), b) /\ (rec[Other(f)][b].val = 0 \/ rec[Other(f)][b].copy))   \* the original has left its file
\* the page of the copy: Holon moved the line here, or deleted the original
Settle(f, b) == job.kind = "none" /\ rec[f][b].copy /\ store[b].home = f /\ ~Changed(f, b)
             /\ (ReadFirst => ~UnreadThere(Other(f), b))
\* the record after a write that a crash cut off: a line that shows the text of that write was written by Holon
\* (a line of which that write changed only the id has the text of its record, and keeps the mark of a copy)
\* Models: crates/holon-file-sync/src/decide/take.rs:text_before
Base(f, b) == IF b \in boot[f].open.bs /\ Shown(f, b) = boot[f].open.t[b] /\ Shown(f, b) # rec[f][b].val
              THEN Rec(Shown(f, b), FALSE) ELSE rec[f][b]
Unsure(f, b) == b \in boot[f].amb \cup boot[f].open.bs
\* Models: crates/holon-file-sync/src/decide/take.rs:take_case
\*   crates/holon-file-sync/src/decide/take.rs:in_doubt
Read(f) ==
    /\ MayRead(f)
    /\ LET g == Other(f)
           m0 == [b \in Blocks |-> Meaning(f, Shown(f, b), Base(f, b), store[b], rec[g][b], Unsure(f, b))]
           \* after a crash with a mark or an open write the record can be older than the file: a text of the store goes only with a copy
           unsure(b) == UnsureKeeps /\ Unsure(f, b) /\ m0[b].to.val # store[b].val /\ store[b] # Gone
           m == [b \in Blocks |-> IF unsure(b) THEN [m0[b] EXCEPT !.keep = @ \cup {store[b].val}] ELSE m0[b]]
           bs == ToRead(f)
                  del == {b \in bs : m[b].to = Gone /\ store[b] # Gone}
       IN /\ drec' = LET d == IF Marked THEN [drec EXCEPT !.tk[f] = TRUE] ELSE drec IN
                     IF HiddenBack = "mark" THEN [d EXCEPT !.hold[f] = [b \in Blocks |-> IF b \in del THEN hid[b] ELSE @[b]]] ELSE d
          /\ job' = [kind |-> "apply", f |-> f, bs |-> bs, c |-> file[f], st |-> store,
                  to |-> [b \in Blocks |-> IF b \in bs THEN m[b].to ELSE Gone],
                  r |-> [b \in Blocks |-> IF b \in bs THEN m[b].r ELSE Rec(0, FALSE)],
                  keep |-> UNION {m[b].keep : b \in bs},
                  reborn |-> {b \in bs : m[b].to = Gone /\ store[b] # Gone /\ Shown(g, b) # 0},
                  hid |-> hid]
          /\ stamp' = [stamp EXCEPT ![f] = [b \in Blocks |-> IF b \in bs THEN 2 ELSE @[b]]]
    /\ UNCHANGED <<store, file, rec, clip, cut, twin, next, replaced, kept, nh, nf, nc, dstore, boot, fresh, own, split, hv>>
(* Holon reads the text and refuses it. This changes nothing of what the spec holds, as long as both rules are kept *)
Refuse(f) ==
    /\ job.kind = "none" /\ bad[f] /\ \E b \in Blocks : stamp[f][b] # 0
    /\ ~RefusedBase \/ ~RefusedUnread
    /\ rec' = IF RefusedBase THEN rec ELSE [rec EXCEPT ![f] = [b \in Blocks |-> Rec(Shown(f, b), FALSE)]]
    /\ stamp' = IF RefusedUnread THEN stamp ELSE [stamp EXCEPT ![f] = Zero]
    /\ <<rec', stamp'>> # <<rec, stamp>>
    /\ UNCHANGED <<store, file, job, clip, cut, twin, next, replaced, kept, nh, nf, nc, dstore, drec, boot, fresh, own, split, hv>>
\* lines that the job deletes, and that a new save of the other file holds
NamedLate == {b \in job.bs : /\ job.to[b] = Gone /\ job.st[b] # Gone /\ stamp[Other(job.f)][b] # 0 /\ Seen(Other(job.f), b) # 0}
HeldValue(b) == IF hold["A"][b] > hold["B"][b] THEN hold["A"][b] ELSE hold["B"][b]
\* Models: crates/holon-file-sync/src/run.rs:apply_decided
\*   crates/holon-file-sync/src/decide/take.rs:conclude_take
Apply ==
    /\ job.kind = "apply"
    /\ \E found \in {LateCheck} \cup (IF SlowLook THEN {FALSE} ELSE {}) : LET f == job.f IN
       IF (~Checked \/ \A b \in job.bs : store[b] = job.st[b] /\ hid[b] = job.hid[b]) /\ (found => NamedLate = {})
       THEN /\ store' = [b \in Blocks |-> IF b \in job.bs THEN job.to[b] ELSE store[b]]
            /\ kept' = kept \cup job.keep
            /\ hid' = [b \in Blocks |-> IF b \notin job.bs THEN hid[b] ELSE IF job.to[b] = Gone THEN 0
                                       ELSE IF store[b] = Gone THEN HeldValue(b) ELSE hid[b]]
            /\ hold' = IF HiddenBack = "no" THEN hold ELSE
                       [hold EXCEPT ![f] = [b \in Blocks |-> IF b \in job.bs /\ job.to[b] = Gone /\ store[b] # Gone THEN hid[b] ELSE @[b]]]
            /\ rec' = [rec EXCEPT ![f] = [b \in Blocks |-> IF b \in job.bs THEN job.r[b] ELSE @[b]]]
            /\ stamp' = [stamp EXCEPT ![f] = [b \in Blocks |-> IF @[b] = 2 THEN 0 ELSE @[b]]]
            /\ boot' = [boot EXCEPT ![f] = [amb |-> @.amb \ job.bs, open |-> [@.open EXCEPT !.bs = @ \ job.bs]]]
            \* the old id stands for the new line only while the file holds it and not the new one
            /\ own' = [own EXCEPT ![f] = [b \in Blocks |-> IF b \in job.bs /\ (job.c[b] = 0 \/ job.c[@[b]] # 0) THEN b ELSE @[b]]]
       ELSE stamp' = [stamp EXCEPT ![f] = [b \in Blocks |-> IF b \in job.bs THEN 1 ELSE @[b]]]
            /\ UNCHANGED <<store, kept, rec, boot, own, hid, hold>>
    /\ fresh' = [fresh EXCEPT ![job.f] = @ /\ (rec' = rec \/ (dstore = store' /\ dhid = hid'))]
    /\ job' = NoJob
    /\ UNCHANGED <<file, clip, cut, twin, next, replaced, nh, nf, nc, dstore, drec, split, dhid, want, dwant>>

(* The original was deleted: the file with the copy owns the line from now on *)
Adopt(f, b) ==
    /\ MayAdopt(f, b)
    /\ store' = [store EXCEPT ![b] = [val |-> rec[f][b].val, home |-> f]] /\ hid' = [hid EXCEPT ![b] = HeldValue(b)]
    /\ rec' = [rec EXCEPT ![f][b].copy = FALSE] /\ fresh' = [fresh EXCEPT ![f] = FALSE]
    /\ UNCHANGED <<file, stamp, job, clip, cut, twin, next, replaced, kept, nh, nf, nc, dstore, drec, boot, own, split, dhid, hold, want, dwant>>
(* Holon moved the line to the page that holds a copy of it *)
SettleHere(f, b) ==
    /\ Settle(f, b)
    /\ rec' = [rec EXCEPT ![f][b].copy = FALSE] /\ fresh' = [fresh EXCEPT ![f] = @ /\ dstore = store /\ dhid = hid]
    /\ kept' = IF rec[f][b].val # store[b].val THEN kept \cup {rec[f][b].val} ELSE kept
    /\ UNCHANGED <<store, file, stamp, job, clip, cut, twin, next, replaced, nh, nf, nc, dstore, drec, boot, own, split, hv>>
(* The person copied it: the copy becomes a line of its own, with a new id. This is due when the copy was edited or *)
(* after a time, so here it can come at each moment *)
Unused(n) == /\ store[n] = Gone /\ dstore[n] = Gone /\ clip[n] = 0 /\ cut[n] = 0
             /\ \A f \in Files : /\ file[f][n] = 0 /\ rec[f][n].val = 0 /\ drec.r[f][n].val = 0
                               /\ n \notin boot[f].open.bs \cup drec.open[f].bs
                               /\ \A b \in Blocks : b # n => own[f][b] # n /\ drec.own[f][b] # n
MayOwn(f, b) == LET g == Other(f) IN
    /\ job.kind = "none" /\ rec[f][b].copy /\ store[b].home = g /\ ~Changed(f, b) /\ \E n \in Spare : Unused(n)
    /\ OwnWaits => ~Changed(g, b) /\ rec[g][b].val # 0 /\ ~rec[g][b].copy
BecomeOwn(f, b) ==
    /\ MayOwn(f, b)
    /\ LET n == CHOOSE x \in Spare : Unused(x)
           w == IF \E a \in Blocks \ {b} : own[f][a] = b THEN CHOOSE a \in Blocks \ {b} : own[f][a] = b ELSE b IN   \* the id in the file
       /\ store' = [store EXCEPT ![n] = [val |-> rec[f][b].val, home |-> f]]
       /\ rec' = [rec EXCEPT ![f] = [@ EXCEPT ![b] = Rec(0, FALSE), ![n] = Rec(rec[f][b].val, FALSE)]]
       /\ own' = [own EXCEPT ![f][w] = n]
    /\ split' = (split \/ Shown(Other(f), b) = 0)
    /\ fresh' = [fresh EXCEPT ![f] = FALSE] /\ drec' = IF Marked THEN [drec EXCEPT !.tk[f] = TRUE] ELSE drec
    /\ UNCHANGED <<file, stamp, job, clip, cut, twin, next, replaced, kept, nh, nf, nc, dstore, boot, hv>>

\* a moved line leaves its old file only when the new file holds it now
HeldThere(f, b) == ~LastOne \/ store[b].home # Other(f) \/ (rec[Other(f)][b].val # 0 /\ ~Changed(Other(f), b))
Due(f, b) == /\ \A a \in Pair(f, b) : ~Changed(f, a)
             /\ Owed(f, b) # rec[f][b].val
             /\ (Owed(f, b) # 0 \/ HeldThere(f, b))
             /\ ~(rec[f][b].copy /\ (store[b] = Gone \/ store[b].home = f))   \* it takes over soon
\* a line that stands there with its old id gets the new one, also when its text may not change yet
NewId(f, b) == own[f][b] # b /\ \A a \in Pair(f, b) : ~Changed(f, a)
ToWrite(f) == UNION {Pair(f, b) : b \in {x \in Blocks : Due(f, x) \/ NewId(f, x)}}
Unread(f) == \E b \in Blocks : Changed(f, b) /\ (LineWaits => ~Waits(f, b))
StoreSaved == ~SavedFirst \/ (dstore = store /\ dhid = hid)
MayWrite(f) == job.kind = "none" /\ (RefusedUnread => ~bad[f]) /\ ~Unread(f) /\ ToWrite(f) # {}
CurNow == [f \in Files |-> \A b \in Blocks : stamp[f][b] = 0]
\* a mark or an open write of a start that no read has answered yet stays in the saved record
Saved == [r |-> rec, cur |-> CurNow, tk |-> [f \in Files |-> boot[f].amb # {}], open |-> [f \in Files |-> boot[f].open], own |-> own, hold |-> hold]
\* a save writes the record of one file
SaveOne(f) == [r |-> [drec.r EXCEPT ![f] = Saved.r[f]], cur |-> [drec.cur EXCEPT ![f] = Saved.cur[f]],
               tk |-> [drec.tk EXCEPT ![f] = Saved.tk[f]], open |-> [drec.open EXCEPT ![f] = Saved.open[f]],
               own |-> [drec.own EXCEPT ![f] = own[f]], hold |-> [drec.hold EXCEPT ![f] = hold[f]]]
(* The write is decided on the saved store, and its text is in the saved record of its file before it starts *)
\* Models: crates/holon-file-sync/src/decide/write.rs:write_case
\*   crates/holon-file-sync/src/decide.rs:marks_of
Decide(f) ==
    /\ MayWrite(f) /\ StoreSaved
    /\ LET bs == ToWrite(f)  t == [b \in Blocks |-> IF Due(f, b) THEN Owed(f, b) ELSE rec[f][b].val] IN
       /\ job' = [NoJob EXCEPT !.kind = "write", !.f = f, !.bs = bs, !.c = file[f],
                    !.r = [b \in Blocks |-> IF b \in bs THEN Rec(t[b], ~Due(f, b) /\ rec[f][b].copy) ELSE Rec(0, FALSE)]]
       /\ drec' = IF Intent THEN [SaveOne(f) EXCEPT !.open[f] = [bs |-> bs, t |-> [b \in Blocks |-> IF b \in bs THEN t[b] ELSE 0]]] ELSE SaveOne(f)
    /\ UNCHANGED <<dstore, fresh, boot, store, file, rec, stamp, clip, cut, twin, next, replaced, kept, nh, nf, nc, own, split, hv>>
\* Models: crates/holon-file-sync-ports/src/disk.rs:change
\*   crates/holon-file-sync/src/decide/write.rs:conclude_write
Write ==
    /\ job.kind = "write"
    /\ LET f == job.f IN
       IF ~Checked \/ (file[f] = job.c /\ ~\E b \in job.bs : Changed(f, b))
       THEN /\ file' = [file EXCEPT ![f] = [b \in Blocks |-> IF b \in job.bs THEN job.r[b].val ELSE @[b]]]
            /\ rec' = [rec EXCEPT ![f] = [b \in Blocks |-> IF b \in job.bs THEN job.r[b] ELSE @[b]]]
            /\ drec' = [drec EXCEPT !.cur[f] = FALSE]
            /\ own' = [own EXCEPT ![f] = [b \in Blocks |-> IF b \in job.bs THEN b ELSE @[b]]]
       ELSE UNCHANGED <<file, rec, drec, own>>
    /\ job' = NoJob
    /\ UNCHANGED <<store, stamp, clip, cut, twin, next, replaced, kept, nh, nf, nc, dstore, boot, fresh, split, hv>>

(* The save of the store, then of the records. It is due when a change was made since the last save, also when the *)
(* store holds the same again: the net compares numbers of changes *)
SaveStore ==
    /\ (dstore # store \/ dhid # hid \/ \E f \in Files : ~fresh[f]) /\ dstore' = store /\ dhid' = hid /\ dwant' = want /\ fresh' = [f \in Files |-> TRUE]
    /\ UNCHANGED <<store, file, rec, stamp, job, clip, cut, twin, next, replaced, kept, nh, nf, nc, drec, boot, own, split, hid, hold, want>>
\* a record is saved as soon as its own store change is saved, also while the store goes on to change
SaveRecords == \E f \in Files :
    /\ (job.kind = "none" \/ job.f # f) /\ (SavedFirst => fresh[f])
    /\ drec # SaveOne(f) /\ drec' = SaveOne(f)
    /\ UNCHANGED <<store, file, rec, stamp, job, clip, cut, twin, next, replaced, kept, nh, nf, nc, dstore, boot, fresh, own, split, hv>>
(* What the user typed in Holon and nothing saved is lost with the crash: counted as replaced *)
Crash ==
    /\ nc < MaxCrash /\ (job.kind # "none" \/ dstore # store \/ dhid # hid \/ drec # Saved) /\ job' = NoJob /\ nc' = nc + 1
    /\ store' = dstore /\ hid' = dhid /\ hold' = drec.hold /\ want' = dwant /\ rec' = drec.r /\ own' = drec.own /\ fresh' = [f \in Files |-> TRUE]
    /\ replaced' = replaced \cup ({store[b].val : b \in Blocks} \
                       ({0} \cup kept \cup {dstore[b].val : b \in Blocks} \cup {file[f][b] : f \in Files, b \in Blocks}))
    /\ stamp' = [f \in Files |-> [b \in Blocks |-> IF drec.cur[f] /\ ~drec.tk[f] THEN 0 ELSE 1]]
    /\ boot' = [f \in Files |-> [amb |-> IF drec.tk[f] THEN Blocks ELSE {}, open |-> IF drec.cur[f] THEN NoOpen ELSE drec.open[f]]]
    /\ UNCHANGED <<file, clip, cut, twin, next, kept, nh, nf, dstore, drec, split, dhid, dwant>>

System == /\ UNCHANGED refusal
          /\ \/ Apply \/ Write \/ SaveStore \/ SaveRecords
             \/ \E f \in Files : Read(f) \/ Refuse(f) \/ Decide(f) \/ \E b \in Blocks : Adopt(f, b) \/ SettleHere(f, b) \/ BecomeOwn(f, b)
Quiet == /\ job.kind = "none"
         /\ \A f \in Files : ~MayRead(f) /\ ~MayWrite(f) /\ \A b \in Blocks : ~MayAdopt(f, b) /\ ~Settle(f, b) /\ ~MayOwn(f, b)
Rest == Quiet /\ dstore = store /\ dhid = hid /\ drec = Saved
Next == System \/ (Holon /\ UNCHANGED refusal) \/ Editor \/ (Crash /\ UNCHANGED refusal) \/ (Rest /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(System)

Texts == {store[b].val : b \in Blocks} \cup {file[f][b] : f \in Files, b \in Blocks} \cup kept
NoLoss == \A v \in 1..(next - 1) : v \in replaced \cup Texts
(* A refused file waits for the person, and so does a line that it holds, held at the last sync, or is to get. No other line waits *)
ForThePerson(f, b) == LET g == Other(f) IN bad[f] \/ (bad[g] /\ (file[g][b] # 0 \/ rec[g][b].val # 0 \/ store[b].home = g))
NothingWaits == Quiet => \A f \in Files, b \in Blocks : ForThePerson(f, b) \/ file[f][b] = Owed(f, b)
(* At rest the line is in the file of its page, and a second file only as a recorded copy *)
OneHome == Quiet => \A f \in Files, b \in Blocks : file[f][b] # 0 => ForThePerson(f, b) \/ store[b].home = f \/ rec[f][b].copy
(* No line is deleted from the store that another file holds: it would come back without what only the store has *)
NotReborn == job.reborn = {}
(* The same at the store change itself: the line is in the other file now, the look at it has ended or not *)
NotRebornLate == [][Apply => \A b \in job.bs : store[b] # Gone /\ store'[b] = Gone => Shown(Other(job.f), b) = 0]_vars
(* A line that is there at rest has the hidden value that the person gave it *)
HiddenKept == Quiet => \A b \in Blocks : store[b] # Gone /\ want[b] # 0 => hid[b] = want[b]
(* A copy that the person made ends as a line of its own, as long as there is an id for it *)
TwoLines == Quiet /\ (\E n \in Spare : Unused(n)) => \A f \in Files, b \in Blocks : ForThePerson(f, b) \/ ~rec[f][b].copy
(* A line that was cut and pasted keeps its id *)
NotSplit == ~split
=============================================================================
