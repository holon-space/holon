------------------------------ MODULE FileHang ------------------------------
(***************************************************************************)
(* A job that hangs: one page,         some lines, one file. Each call of  *)
(* a write or of a take-in that changes something can pass the time limit  *)
(* of the job. The call can still land, at any later time or never, and    *)
(* until then no job of this file starts (Blocks). A text is a tuple: one  *)
(* value for each line, 0 = the line is not there. Values are unique       *)
(* numbers; an undo brings an old one back. No crash (FileCrash has it).   *)
(* A Change puts its text into the page without a look at the page, and    *)
(* what was there goes into a slot (FileSlot has the steps inside it).     *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets
CONSTANTS N, MaxHolon, MaxFile, MaxHang,
    UndoInHolon,  \* the person can bring back the text before the last change in Holon too
    Strict,       \* the properties without the exceptions of MayBack and BackAgain
    NoNewCall,    \* a job that passed its limit starts no further call
    MarksHang,    \* a job that passed its limit in its Apply leaves the mark in the record in memory
    KnowsText,    \* the mark knows its text: the same text again is not in doubt
    LateCloses,   \* a Change that answers late closes its open write in memory: the base is its text
    LateTakes,    \* an Apply that answers late and good ends its take-in in memory: base, mark and slot as after a good end.
    RefusedMark,  \* an Apply that was refused late did nothing: the mark from before the job comes back
    Blocks        \* no job of this file starts while one of its calls hangs. The person goes on
VARIABLES store, file,
          slots,             \* what came off and no take-in has read yet: [old, t]
          base, mark, open,  \* the record in memory. mark: None, Unknown or a text; open: the text of the open write
          dirty, again,      \* the file may have news; a job passed its limit or answered late: a take-in is due
          job, cur,          \* jobs below cur passed their limit
          next, kept, replaced, nh, nf,
          ps, pf,            \* [l, v]: the line and its value before the last change of the person in Holon, in the file
          goneH, goneF,      \* ghost: texts of a line that the person deleted in Holon, in the file
          back,              \* ghost: what a take-in in doubt, or beside an open write, let stand
          mine,              \* ghost, for each line: the person made its last change of the store in Holon
          known              \* ghost: the text of the file that Holon read or wrote last
vars == <<store, file, slots, base, mark, open, dirty, again, job, cur, next, kept, replaced, nh, nf, ps, pf, goneH, goneF, back, mine, known>>
sync == <<slots, base, mark, open, again, job, cur, kept, back, known>>
L == 1..N
None == <<>>
Unknown == <<98>>
First == [l \in L |-> l]
Vals(t) == {t[l] : l \in L}
NoJob == [pc |-> "none", kind |-> "take", old |-> None, t |-> None, s |-> None, to |-> None, keep |-> {}, was |-> None]
Init == /\ slots = {} /\ store = First /\ file = First /\ base = First /\ mark = None /\ open = None /\ dirty = FALSE /\ again = FALSE
        /\ job = [i \in 1..(MaxHang + 1) |-> NoJob] /\ cur = 1 /\ next = N + 1 /\ kept = {} /\ replaced = {}
        /\ nh = 0 /\ nf = 0 /\ ps = [l |-> 1, v |-> 1] /\ pf = [l |-> 1, v |-> 1] /\ goneH = {} /\ goneF = {} /\ back = {} /\ known = First
        /\ mine = [l \in L |-> FALSE]

Drop(old, new) == (replaced \cup ({old} \ {0})) \ {new}
(* Back to the text of the base, and no Apply that landed is without its end: a merge sees no edit in Holon. The same for *)
(* the text from which a slot started *)
HolonNoEdit(l, v) == \/ \E x \in slots : v = x.old[l]
                     \/ \E i \in 1..cur : job[i].kind = "slot" /\ job[i].pc # "none" /\ v = job[i].old[l]
                     \/ v = base[l] /\ (mark = None \/ \E i \in 1..(cur - 1) : job[i].pc = "apply")
Holon(l, v) ==
    /\ nh < MaxHolon /\ nh' = nh + 1 /\ v # store[l] /\ store' = [store EXCEPT ![l] = v] /\ ps' = [l |-> l, v |-> store[l]]
    /\ mine' = [mine EXCEPT ![l] = TRUE] /\ replaced' = (IF HolonNoEdit(l, v) THEN replaced \cup ({store[l]} \ {0}) ELSE Drop(store[l], v))
    /\ next' = (IF v = next THEN next + 1 ELSE next)
    /\ goneH' = (IF v # 0 THEN goneH \ {v} ELSE IF HolonNoEdit(l, v) THEN goneH ELSE goneH \cup {store[l]}) /\ goneF' = goneF \ {v}
    /\ UNCHANGED <<file, dirty, nf, pf, sync>>
(* A text that comes back before Holon read the other one is no edit: Holon cannot see it. And the text of the base is *)
(* none beside an edit in Holon *)
NoEdit(l, v) == v = known[l] \/ (v = base[l] /\ mine[l] /\ store[l] # base[l])
Editor(l, v) ==
    /\ nf < MaxFile /\ nf' = nf + 1 /\ v # file[l] /\ file' = [file EXCEPT ![l] = v] /\ pf' = [l |-> l, v |-> file[l]] /\ dirty' = TRUE
    /\ replaced' = (IF NoEdit(l, v) THEN replaced \cup ({file[l]} \ {0}) ELSE Drop(file[l], v))
    /\ next' = (IF v = next THEN next + 1 ELSE next)
    /\ goneF' = (IF v # 0 THEN goneF \ {v} ELSE IF NoEdit(l, v) THEN goneF ELSE goneF \cup {file[l]}) /\ goneH' = goneH \ {v}
    /\ UNCHANGED <<store, nh, ps, mine, sync>>
User == \E l \in L, v \in {0, next} : (store[l] # 0 /\ Holon(l, v)) \/ (file[l] # 0 /\ Editor(l, v))
Undo == (UndoInHolon /\ Holon(ps.l, ps.v)) \/ Editor(pf.l, pf.v)
person == <<next, nh, nf, ps, pf, goneH, goneF>>
rest == <<next, nh, nf, ps, pf, goneH>>

InDoubt(t) == mark # None /\ (~KnowsText \/ mark # t)
(* What the line l of the text t of the file means for the store *)
M(to, keep) == [to |-> to, keep |-> keep]
\* Models: crates/holon-file-sync/src/lines.rs:meaning
Meaning(tt, l) == LET t == tt[l]  s == store[l]  b == base[l] IN
    CASE t = s -> M(s, {})
      [] open # None /\ tt = open -> M(s, {})             \* the write of Holon has landed
      [] InDoubt(tt) \/ open # None ->                      \* nothing is deleted, a text that goes is kept
            IF t = 0 THEN M(s, {})
            ELSE IF s = 0 /\ (InDoubt(tt) \/ t # b) THEN M(t, {})
            ELSE IF t = b /\ ~InDoubt(tt) THEN M(s, {})
            ELSE IF s = b THEN M(t, {}) ELSE M(s, {t})
      [] t = b -> M(s, {})
      [] s = b -> M(t, {})
      [] t = 0 -> M(s, {})
      [] s = 0 -> M(t, {})
      [] OTHER -> M(s, {t})                                 \* both changed it: the store stands, the text of the file is kept
AllBack == \A i \in 1..(cur - 1) : job[i].pc = "none"
Idle == job[cur].pc = "none" /\ (Blocks => AllBack)
MaySlot == Idle /\ slots # {}
MayTake == Idle /\ slots = {} /\ (dirty \/ again)
\* Models: crates/holon-file-sync/src/decide/take.rs:take_case
Start(kind, old, t, m) ==
    LET to == [l \in L |-> m[l].to]  keep == UNION {m[l].keep : l \in L} IN
    job' = [job EXCEPT ![cur] = [pc |-> IF to = store /\ keep = {} THEN "end" ELSE "mark", kind |-> kind,
                                 old |-> old, t |-> t, s |-> store, to |-> to, keep |-> keep, was |-> mark]]
(* Lines that a take-in of the text t may bring back: an open write, or a mark in doubt. Strict: each call answered before this job, so no mark is an excuse *)
(* The exception without Strict: the first try of this text landed, the person deleted a line in Holon that the text changed, and the same text comes again *)
MayBack(t, b) == {l \in L : open # None \/ (~Strict /\ mark # None /\ (mark # t \/ t[l] # b[l]))}
(* The exception without Strict: the first try of this text deleted a line, the person brought it back in Holon, and the same text comes again *)
BackAgain == {store[l] : l \in {k \in L : ~Strict /\ mark = file /\ file[k] = 0 /\ mine[k] /\ store[k] = base[k]}}
Take ==
    /\ MayTake /\ Start("take", base, file, [l \in L |-> Meaning(file, l)]) /\ dirty' = FALSE /\ again' = FALSE /\ known' = file
    /\ back' = back \cup {job'[cur].to[l] : l \in MayBack(file, base)} /\ replaced' = replaced \cup (BackAgain \ {0})
    /\ UNCHANGED <<store, file, slots, base, mark, open, cur, kept, mine, person>>
(* A slot is compared with the text that the Change was decided on. A line that it lacks is no deletion *)
TakeSlot == \E x \in slots :
    /\ MaySlot
    /\ LET F(l) == LET s == store[l]  t == x.t[l]  o == x.old[l] IN
                   IF t = s \/ t = 0 \/ t = o THEN M(s, {}) ELSE IF s \in {o, 0} THEN M(t, {}) ELSE M(s, {t})
       IN Start("slot", x.old, x.t, [l \in L |-> F(l)])
    /\ slots' = slots \ {x}      \* a job that ends in another way puts it back
    /\ back' = back \cup {job'[cur].to[l] : l \in MayBack(x.t, x.old) \cap {k \in L : mark # None}}
    /\ UNCHANGED <<store, file, base, mark, open, dirty, again, cur, kept, replaced, known, mine, person>>
Back(j) == IF j.kind = "slot" THEN {[old |-> j.old, t |-> j.t]} ELSE {}
MayWrite == Idle /\ slots = {} /\ ~dirty /\ ~again /\ store # base
Write ==
    /\ MayWrite
    /\ job' = [job EXCEPT ![cur] = [NoJob EXCEPT !.pc = "saveStore", !.kind = "write", !.t = base, !.to = store]]
    /\ UNCHANGED <<store, file, slots, base, mark, open, dirty, again, cur, kept, replaced, back, known, mine, person>>

(* The call of job i lands. A job that passed its limit starts no further call and says only that it is back *)
Goes(i, pc) == IF i < cur /\ NoNewCall THEN job' = [job EXCEPT ![i] = NoJob] /\ again' = TRUE
               ELSE job' = [job EXCEPT ![i].pc = pc] /\ UNCHANGED again
\* Models: crates/holon-file-sync/src/run.rs:mark
\*   crates/holon-file-sync/src/run.rs:apply_decided
\*   crates/holon-file-sync/src/decide/take.rs:conclude_take
\*   crates/holon-file-sync/src/decide/write.rs:conclude_write
\*   crates/holon-file-sync-ports/src/disk.rs:change
Land(i) == LET j == job[i]  late == i < cur IN
    \/ /\ j.pc = "mark" /\ Goes(i, "keep") /\ UNCHANGED <<store, file, slots, base, mark, open, dirty, kept>>
    \/ /\ j.pc = "keep" /\ kept' = kept \cup j.keep /\ Goes(i, "apply")
       /\ UNCHANGED <<store, file, slots, base, mark, open, dirty>>
    \/ /\ j.pc = "apply" /\ UNCHANGED <<file, dirty, kept>>
       /\ LET told == late /\ NoNewCall /\ LateTakes  ends == told /\ store = j.s  take == j.kind = "take" IN
          /\ slots' = (IF ends THEN slots \ Back(j) ELSE IF store # j.s /\ ~late THEN slots \cup Back(j) ELSE slots)
          /\ base' = (IF ends /\ take THEN j.t ELSE base) /\ open' = (IF ends /\ take THEN None ELSE open)
          /\ mark' = (IF ends /\ (take \/ j.was = j.t) THEN None ELSE IF told /\ (ends \/ RefusedMark) THEN j.was ELSE mark)
       /\ IF store = j.s THEN store' = j.to /\ Goes(i, "end")
          ELSE store' = store /\ job' = [job EXCEPT ![i] = NoJob] /\ again' = TRUE
    \/ /\ j.pc = "saveStore" /\ Goes(i, "saveOpen") /\ UNCHANGED <<store, file, slots, base, mark, dirty, kept>>
       /\ open' = (IF late /\ NoNewCall THEN open ELSE j.to)
    \/ /\ j.pc = "saveOpen" /\ Goes(i, "change") /\ UNCHANGED <<store, file, slots, base, mark, open, dirty, kept>>
    \/ /\ j.pc = "change" /\ UNCHANGED <<store, mark, kept>>
       /\ IF late /\ NoNewCall /\ LateCloses THEN base' = j.to /\ open' = None ELSE UNCHANGED <<base, open>>
       /\ slots' = (IF file # j.t THEN slots \cup {[old |-> j.t, t |-> file]} ELSE slots)
       /\ file' = j.to /\ Goes(i, "end") /\ dirty' = (dirty /\ late)
    \/ /\ j.pc = "end" /\ job' = [job EXCEPT ![i] = NoJob] /\ UNCHANGED <<store, file, slots, dirty, again, kept>>
       /\ base' = (CASE j.kind = "take" -> j.t [] j.kind = "write" -> j.to [] OTHER -> base)
       /\ mark' = (IF j.kind = "take" \/ (j.kind = "slot" /\ mark = j.t) THEN None ELSE mark)
       /\ open' = (IF j.kind = "slot" THEN open ELSE None)
(* A deletion in the page that a Change puts into a slot is no deletion *)
Rest(i) == /\ UNCHANGED <<cur, back, replaced, rest>>
           /\ goneF' = (IF job[i].pc = "change" THEN goneF \ {job[i].t[l] : l \in {k \in L : file[k] = 0}} ELSE goneF) /\ mine' = [l \in L |-> mine[l] /\ store'[l] = store[l]]
           /\ known' = (IF job[i].pc = "change" THEN file' ELSE known)
Step == \E i \in 1..cur : Land(i) /\ Rest(i)
Calls == {"mark", "keep", "apply", "saveStore", "saveOpen", "change"}
Limit ==
    /\ cur <= MaxHang /\ job[cur].pc \in Calls /\ cur' = cur + 1 /\ again' = TRUE
    /\ slots' = slots \cup Back(job[cur])
    /\ mark' = (IF job[cur].pc = "apply" /\ MarksHang THEN IF mark \in {None, job[cur].t} THEN job[cur].t ELSE Unknown ELSE mark)
    /\ UNCHANGED <<store, file, base, open, dirty, job, kept, replaced, back, known, mine, person>>

Quiet == Idle /\ ~MaySlot /\ ~MayTake /\ ~MayWrite
Next == Take \/ TakeSlot \/ Write \/ Step \/ Limit \/ User \/ Undo \/ (Quiet /\ UNCHANGED vars)
System == Take \/ TakeSlot \/ Write \/ (Land(cur) /\ Rest(cur))
Spec == Init /\ [][Next]_vars /\ WF_vars(System)

NoLoss == \A v \in 1..(next - 1) : v \in replaced \cup kept \cup Vals(store) \cup Vals(file) \cup UNION {Vals(x.t) : x \in slots}
                                        \cup UNION {Vals(job[i].t) : i \in {k \in 1..cur : job[k].kind = "slot" /\ job[k].pc # "none"}}
(* A deleted line comes back only when a take-in in doubt, or beside an open write, decided it. An outside text that the person set after the *)
(* deletion is no such text. A slot that lacks a line is no deletion either *)
StaysGone == [][\A l \in L : /\ store[l] = 0 /\ store'[l] \in goneH' => store'[l] \in back
                             /\ file[l] = 0 /\ file'[l] \in goneF' => file'[l] \in back]_vars
Agree == Quiet /\ AllBack => store = file /\ mark = None /\ open = None
=============================================================================
