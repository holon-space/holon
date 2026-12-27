----------------------------- MODULE FileParent -----------------------------
(***************************************************************************)
(* Lines with a parent, in two page files. A line stands below             *)
(* another line or at the top of a page, and it goes with its parent when  *)
(* Holon moves the parent. The person cuts, copies and pastes in the files *)
(* and adds, moves and deletes in Holon. Per file one record: where each   *)
(* line stood at the last sync, and whether it is a copy there. Texts, a   *)
(* stop and a save during a write are not here: they are in FileMove.      *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS Blocks, X, Y, C,   \* two lines and a child of X
    ChildAtStart,   \* C is there at the start, in the store and in the file; else Holon can add it
    HolonDoes,      \* what the person does in Holon: "add", "move", "del"
    MaxHolon, MaxFile,
    AtOnce,         \* a line pasted into f moves to f as soon as Holon sees that the other file does not hold it any more;
                    \* else it is a copy in f until the other file is taken in
    KeepsNew,       \* a line that is gone from its file is not deleted while a line that the file does not delete is below it
    ChildStays,     \* only the parent was cut: the child stays in its page, and gets its place there before the parent goes
    ParentWaits,    \* a line that is gone from its file waits as long as a line below it waits
    MarksOwn,       \* what a take-in decides about a line of the other file is in the record of that file too, in the same change:
                    \* its new place, that it moved away, or that it is no copy any more
    BelowChecked,   \* the store changes only when the same lines are below each line as at the decision
    ParentChecked,  \* and when each line that gets a place below another line finds this line where it was
    WithParent,     \* a line is not written into a file while a line above it waits for the other file
    NoRing,         \* a place in the text that would put a line below itself is not taken: the line goes to the top of the page
    MaxStop,        \* how often Holon stops after a store change or a file write, before the record of it is saved
    Opened,         \* the text of a write is saved before the write: after a stop, a line that shows it was written by Holon
    MarkKeeps,      \* after a stop in a take-in, a line that its file shows and that is gone from the store stays: it was cut and put back, or deleted in Holon
    DelCloses,      \* which lines a take-in closes in the open write of the other file: "no" none, "deleted" the lines that it deletes,
                    \* "gone" each line that is gone from the store afterwards. This is saved before the store changes;
                    \* "late": as "deleted", but saved with the record after the store change
    ChildMark,      \* the mark of a copy: "no" counts always, "counts" only while the page of the line is not this file,
                    \* "saved" also goes with the record that is saved after a line went with its parent to this file
    PlaceAgain      \* after a stop in a take-in, a line that its file did not change gets the place that it has in the store

Files == {"A", "B"}
Other(f) == IF f = "A" THEN "B" ELSE "A"

VARIABLES store,    \* line -> its parent: a page (named by its file), a line, or "gone"
          file,     \* file -> line -> its parent in the text: "top", a line, or "no" when it is not in the text
          rec,      \* file -> line -> [pl, at, cp]: the place in the text at the last sync, the place that the sync
                    \* gave the line in the store, and the mark of a copy
          unread,   \* file -> lines that are not taken in since the last save
          job, clip,
          nh, nf,
          born,     \* C was there at some time: it is added one time only
          moved,    \* ghost: the person moved or deleted something in Holon
          held,     \* ghost: file -> lines that its text held at some time
          ns,
          open,     \* file -> the record that a write without a known end was to give, or None for each line
          mark,     \* files that a take-in without a known end concerned
          deleted,  \* ghost: lines that the person deleted in Holon while each file showed them as Holon knew, and did not touch in a file since
          onto,     \* ghost: lines in `deleted` that were still marked as a copy in the page to which the person had moved them in Holon
          doubt,    \* ghost: files that had an open write or the mark of a take-in at some start
          want      \* ghost: line -> the file in which the person left it, "both", "none" when they took it out of all files,
                    \* "with" when no save in a file ever showed it: it goes with its parent,
                    \* "againA", "againB" when they took it out of all files, Holon put it into this file, and they gave it another place there
vars == <<store, file, rec, unread, job, clip, nh, nf, born, moved, held, want, ns, open, mark, doubt, deleted, onto>>
stops == <<ns, open, mark, doubt>>

\* one step up, in the store or in a text; a page, "top", "gone" and "no" are their own parents
Up(s, p) == IF p \in Blocks THEN s[p] ELSE p
Above(s, b) == {Up(s, b), Up(s, Up(s, b)), Up(s, Up(s, Up(s, b)))}
Home(s, b) == Up(s, Up(s, Up(s, b)))
\* the mark of a copy in a record of f. A line that is gone from the store has no page: its copy can become the line
Copy(r, f, b) == r[f][b].cp /\ (ChildMark # "no" => Home(store, b) # f)
Below(s, b) == {k \in Blocks \ {b} : b \in Above(s, k)}
Place(s, b) == IF s[b] \in Files THEN "top" ELSE s[b]

Rec(p, a, c) == [pl |-> p, at |-> IF MarksOwn THEN a ELSE p, cp |-> c]
None == Rec("no", "no", FALSE)
Empty == [b \in Blocks |-> "no"]
NoJob == [f |-> "none", bs |-> {}, c |-> Empty, st |-> Empty, to |-> Empty, r |-> [f \in Files |-> [b \in Blocks |-> None]], wrong |-> {}]

Init ==
    /\ store = [b \in Blocks |-> IF b = X THEN "A" ELSE IF b = Y THEN "B" ELSE IF ChildAtStart THEN X ELSE "gone"]
    /\ file = [f \in Files |-> [b \in Blocks |-> IF Home(store, b) = f THEN Place(store, b) ELSE "no"]]
    /\ rec = [f \in Files |-> [b \in Blocks |-> Rec(file[f][b], file[f][b], FALSE)]]
    /\ unread = [f \in Files |-> {}] /\ job = NoJob /\ clip = Empty /\ nh = 0 /\ nf = 0
    /\ born = ChildAtStart /\ moved = FALSE
    /\ ns = 0 /\ open = [f \in Files |-> [b \in Blocks |-> None]] /\ mark = {} /\ doubt = {} /\ deleted = {} /\ onto = {}
    /\ held = [f \in Files |-> {b \in Blocks : file[f][b] # "no"}]
    /\ want = [b \in Blocks |-> IF store[b] = "gone" THEN "with" ELSE Home(store, b)]

\* the record of a line; after a stop in a write, a line that shows the text of this write has the new record
NoOpen == [b \in Blocks |-> None]
\* Models: crates/holon-file-sync/src/decide/take.rs:text_before
Shown == [f \in Files |-> [b \in Blocks |-> IF b \in unread[f] /\ open[f] # NoOpen /\ file[f][b] = open[f][b].pl THEN open[f][b] ELSE rec[f][b]]]
R == IF Opened THEN Shown ELSE rec
\* each file shows the line as Holon knows it, and no file has a copy of it
Known(b) == \A f \in Files : file[f][b] = Shown[f][b].pl /\ (f # Home(store, b) => ~Copy(Shown, f, b))
(* The person in Holon *)
Holon == /\ nh < MaxHolon /\ nh' = nh + 1
         /\ \/ /\ "add" \in HolonDoes /\ ~born /\ store[X] # "gone"
               /\ store' = [store EXCEPT ![C] = X] /\ born' = TRUE /\ UNCHANGED <<moved, deleted, onto>>
            \/ /\ "move" \in HolonDoes /\ moved' = TRUE /\ UNCHANGED <<born, deleted, onto>>
               /\ \E b \in Blocks, p \in Files \cup Blocks :
                    /\ store[b] # "gone" /\ p # store[b] /\ p # b /\ p \notin Below(store, b)
                    /\ (p \in Blocks => store[p] # "gone") /\ store' = [store EXCEPT ![b] = p]
            \/ /\ "del" \in HolonDoes /\ moved' = TRUE /\ UNCHANGED born
               /\ \E b \in Blocks : /\ store[b] # "gone"
                                    /\ store' = [k \in Blocks |-> IF k = b \/ k \in Below(store, b) THEN "gone" ELSE store[k]]
                                    /\ LET ks == {k \in {b} \cup Below(store, b) : Known(k)} IN
                                       /\ deleted' = deleted \cup ks
                                       /\ onto' = onto \cup (IF moved THEN {k \in ks : Shown[Home(store, k)][k].cp} ELSE {})
         /\ UNCHANGED <<file, rec, unread, job, clip, nf, held, want>>

(* The person in an editor, one save each *)
Again(f) == IF f = "A" THEN "againA" ELSE "againB"
Save(f, t) ==
    /\ nf < MaxFile /\ nf' = nf + 1 /\ file' = [file EXCEPT ![f] = t] /\ unread' = [unread EXCEPT ![f] = Blocks]
    /\ held' = [held EXCEPT ![f] = @ \cup {b \in Blocks : t[b] # "no"}]
    /\ want' = [b \in Blocks |-> LET there == file[Other(f)][b] # "no" IN
                  IF t[b] # "no" THEN (IF file[f][b] = "no" /\ there THEN "both"
                                        ELSE IF file[f][b] = "no" \/ want[b] = "with" THEN f
                                             ELSE IF want[b] = "none" /\ t[b] # file[f][b] /\ ~there THEN Again(f) ELSE want[b])
                  ELSE IF file[f][b] # "no" THEN (IF there THEN Other(f) ELSE "none") ELSE want[b]]
    /\ deleted' = {b \in deleted : t[b] = file[f][b]} /\ onto' = onto \cap deleted'
    /\ UNCHANGED <<store, rec, job, nh, born, moved>>
\* a line of a text, alone or with all below it, as it is pasted: at the top
Part(t, b, all) == [k \in Blocks |-> IF k = b THEN "top" ELSE IF all /\ k \in Below(t, b) THEN t[k] ELSE "no"]
Cut(f, b, all) ==
    /\ file[f][b] # "no" /\ (~all => Below(file[f], b) # {})
    /\ clip' = Part(file[f], b, all)
    /\ Save(f, [k \in Blocks |-> IF clip'[k] # "no" THEN "no" ELSE IF file[f][k] = b THEN file[f][b] ELSE file[f][k]])
Paste(f, p) ==
    /\ p # Empty /\ \A k \in Blocks : p[k] = "no" \/ file[f][k] = "no"
    /\ Save(f, [k \in Blocks |-> IF p[k] # "no" THEN p[k] ELSE file[f][k]]) /\ UNCHANGED clip
Editor == \E f \in Files :
    \/ Paste(f, clip)
    \/ \E b \in Blocks, all \in BOOLEAN :
         \/ Cut(f, b, all)
         \/ /\ file[Other(f)][b] # "no" /\ (~all => Below(file[Other(f)], b) # {}) /\ Paste(f, Part(file[Other(f)], b, all))

(* The rules for one line, as in FileMove: the old file of a line is read first, and a line that another unread *)
(* file holds is not deleted *)
WaitsSelf(f, b) == LET g == Other(f) IN
    /\ Home(store, b) = f /\ b \in unread[g]
    /\ rec[g][b].pl # "no" \/ (file[f][b] = "no" /\ file[g][b] # "no")
Waits(f, b) == WaitsSelf(f, b) \/ (ParentWaits /\ file[f][b] = "no" /\ \E k \in Below(store, b) : WaitsSelf(f, k))
ToRead(f) == {b \in unread[f] : ~Waits(f, b)}
MayRead(f) == job = NoJob /\ ToRead(f) # {}

(* What a line of the text of f means:                                                            *)
(*   go    it is gone here and pasted in the other file: it moves there                           *)
(*   back  it is gone here and the other file still has it: a move that was not finished ends     *)
(*   del   it is gone here                                                                        *)
(*   in    it is new here, or changed, and not in the store                                       *)
(*   take  it is pasted here, and the other file does not hold it any more: it moves here         *)
(*   copy  it is pasted here, and its page is the other one                                       *)
(*   put   it has another place in the text                                                       *)
\* Models: crates/holon-file-sync/src/lines.rs:holders
\*   crates/holon-file-sync/src/lines.rs:meaning
Means(f, b) ==
    LET g == Other(f)  p == file[f][b]  r == R[f][b]  o == R[g][b]  h == Home(store, b) IN
    IF b \notin ToRead(f) THEN "same"
    ELSE IF p = "no" THEN
         IF r.pl = "no" \/ Copy(R, f, b) \/ h # f THEN "same"
         ELSE IF o.pl # "no" THEN (IF Copy(R, g, b) THEN "go" ELSE "back")
         ELSE IF Place(store, b) # r.at THEN "same" ELSE "del"      \* the person moved it in Holon: it stays
    ELSE IF store[b] = "gone" THEN (IF r.pl = p /\ ~(MarkKeeps /\ f \in mark) THEN "same" ELSE "in")
    ELSE IF h = f THEN (IF p # r.pl /\ r.pl # "no" /\ Place(store, b) = r.at THEN "put" ELSE "same")
    ELSE IF r.pl = "no" \/ Copy(R, f, b)
         THEN (IF AtOnce /\ b \in unread[g] /\ file[g][b] = "no" /\ o.pl # "no" /\ ~Copy(R, g, b) THEN "take" ELSE "copy")
    ELSE "same"

\* Models: crates/holon-file-sync/src/decide/take.rs:take_case
\*   crates/holon-file-sync/src/lines.rs:meaning
Read(f) ==
    /\ MayRead(f)
    /\ LET g == Other(f)
           bs == ToRead(f)
           m == [b \in Blocks |-> IF Means(f, b) = "put" /\ ~ChildStays /\ R[f][b].pl \in Blocks /\ Means(f, R[f][b].pl) = "go"
                                  THEN "same" ELSE Means(f, b)]
           \* the parent that a text names, when this line is in the same page afterwards; else the top of the page
           InPage(h, p) == IF h = f THEN file[f][p] # "no" /\ (Home(store, p) = f \/ m[p] \in {"in", "take"}) /\ m[p] # "copy"
                           ELSE Home(store, p) = g \/ m[p] \in {"go", "back"}
           At(h, p) == IF p \in Blocks /\ InPage(h, p) THEN p ELSE h
           \* a line that the old page of its parent held and that does not come here itself: it stays in the old page
           stays == {k \in Blocks : /\ ChildStays /\ store[k] \in Blocks /\ m[store[k]] = "take"
                                    /\ R[g][k].pl # "no" /\ m[k] # "take"}
           s0 == [b \in Blocks |-> CASE m[b] \in {"go", "back"} -> At(g, R[g][b].pl)
                                     [] m[b] \in {"in", "put", "take"} -> At(f, file[f][b])
                                     [] b \in stays -> store[store[b]]
                                     [] OTHER -> store[b]]
           s1 == [b \in Blocks |-> IF NoRing /\ s0[b] # store[b] /\ b \in Above(s0, b) THEN Home(store, s0[b]) ELSE s0[b]]
           Follows(b, h) == b \notin stays /\ m[b] \in {"same", "copy"} /\ Home(store, b) # h /\ Home(s1, b) = h
           gone == {b \in bs : m[b] = "del"}
           del == IF KeepsNew THEN {b \in gone : Below(s1, b) \subseteq gone}
                  ELSE gone \cup UNION {Below(s1, b) : b \in gone}
       IN job' = [f |-> f, bs |-> bs, c |-> file[f], st |-> store,
                  to |-> [b \in Blocks |-> IF b \in del THEN "gone" ELSE s1[b]],
                  r |-> [h \in Files |-> [b \in Blocks |->
                          IF ChildMark = "saved" /\ h = f /\ Follows(b, f) /\ (m[b] = "copy" \/ (b \notin bs /\ R[f][b].cp)) THEN Rec(IF b \in bs THEN file[f][b] ELSE R[f][b].pl, Place(s1, b), FALSE)
                          ELSE IF h = f THEN (IF b \notin bs THEN R[f][b]
                                         ELSE Rec(file[f][b], IF m[b] \in {"in", "put", "take"} THEN Place(s1, b)
                                                               ELSE IF PlaceAgain /\ f \in mark /\ m[b] = "same" /\ Home(store, b) = f /\ file[f][b] = R[f][b].pl THEN Place(store, b)
                                                               ELSE IF m[b] = "same" /\ R[f][b].pl # "no" /\ file[f][b] # "no" THEN R[f][b].at
                                                               ELSE file[f][b],
                                                  m[b] = "copy" \/ (m[b] = "same" /\ file[f][b] # "no" /\ R[f][b].cp)))
                          ELSE IF ~MarksOwn THEN R[g][b]
                          ELSE IF b \in stays THEN [R[g][b] EXCEPT !.at = Place(s1, b)]
                          ELSE IF m[b] = "take" THEN None ELSE IF m[b] = "go" \/ (ChildMark = "saved" /\ Follows(b, g) /\ R[g][b].cp) THEN [R[g][b] EXCEPT !.cp = FALSE, !.at = Place(s1, b)] ELSE R[g][b]]],
                  wrong |-> {b \in del : b \notin held[f] \/ file["A"][b] # "no" \/ file["B"][b] # "no"}]
    /\ UNCHANGED <<store, file, rec, unread, clip, nh, nf, born, moved, held, want, deleted, onto>>
\* a save after the decision stays unread
Current(f) == job.c = file[f]
\* a line that a take-in has answered is closed: the open write says nothing about it any more, also when a new save is there
Closed == Rec("closed", "closed", FALSE)
OpenAfter(f, u, o) == IF u = {} THEN [o EXCEPT ![f] = NoOpen] ELSE IF o[f] = NoOpen THEN o ELSE [o EXCEPT ![f] = [b \in Blocks |-> IF b \in job.bs THEN Closed ELSE @[b]]]
DeletedCloses(o, g, rules) ==
    IF DelCloses \notin rules \/ o[g] = NoOpen THEN o
    ELSE [o EXCEPT ![g] = [b \in Blocks |-> IF job.to[b] = "gone" /\ (job.st[b] # "gone" \/ DelCloses = "gone") THEN Closed ELSE @[b]]]
\* what the records say about open writes from before the store change on
Before == DeletedCloses(open, Other(job.f), {"deleted", "gone"})
Read1(f, u) == /\ open' = DeletedCloses(OpenAfter(f, u, Before), Other(f), {"late"}) /\ mark' = (IF u = {} THEN mark \ {f} ELSE mark) /\ UNCHANGED <<ns, doubt>>
\* a take-in is three saves: what it is going to do, the store, the records. This step is all three, or a stop after the store change
\* Models: crates/holon-file-sync/src/run.rs:mark
\*   crates/holon-file-sync/src/run.rs:apply_decided
\*   crates/holon-file-sync/src/decide/take.rs:conclude_take
ApplyOr(stop) ==
    /\ job # NoJob /\ (stop => ns < MaxStop)
    /\ LET f == job.f
           touched == {b \in Blocks : job.to[b] # job.st[b]} \cup job.bs IN
       IF (\A b \in touched : store[b] = job.st[b] /\ (BelowChecked => Below(store, b) = Below(job.st, b)))
          /\ (ParentChecked => \A b \in touched : job.to[b] \in Blocks \ touched =>
                /\ store[job.to[b]] = job.st[job.to[b]] /\ Above(store, job.to[b]) = Above(job.st, job.to[b]))
       THEN /\ store' = [b \in Blocks |-> IF b \in touched THEN job.to[b] ELSE store[b]]
            /\ IF stop THEN /\ store' # store /\ UNCHANGED rec /\ open' = Before /\ unread' = [h \in Files |-> Blocks] /\ mark' = Files /\ doubt' = Files /\ ns' = ns + 1
               ELSE /\ rec' = job.r /\ unread' = [unread EXCEPT ![f] = IF Current(f) THEN @ \ job.bs ELSE @]
                    /\ Read1(f, unread'[f])
       ELSE ~stop /\ open' = Before /\ UNCHANGED <<store, rec, unread, ns, mark, doubt>>
    /\ job' = NoJob /\ UNCHANGED <<file, clip, nh, nf, born, moved, held, want, deleted, onto>>
\* a stop before the store change: after the start Holon does not know that the store did not change
StopBefore == /\ job # NoJob /\ ns < MaxStop /\ ns' = ns + 1 /\ job' = NoJob /\ open' = Before
              /\ unread' = [f \in Files |-> Blocks] /\ mark' = Files /\ doubt' = Files
              /\ UNCHANGED <<store, file, rec, clip, nh, nf, born, moved, held, want, deleted, onto>>

(* The original is gone from the store and from its file: the copy is the line from now on *)
MayAdopt(f, b) == LET g == Other(f) IN
    /\ job = NoJob /\ store[b] = "gone" /\ rec[f][b].cp /\ b \notin unread[f] \cup unread[g]
    /\ rec[g][b].pl = "no" \/ rec[g][b].cp
Adopt(f, b) ==
    /\ MayAdopt(f, b)
    /\ LET p == rec[f][b].pl IN store' = [store EXCEPT ![b] = IF p \in Blocks /\ Home(store, p) = f THEN p ELSE f]
    /\ rec' = [rec EXCEPT ![f][b] = Rec(@.pl, Place(store', b), FALSE)]
    /\ UNCHANGED <<file, unread, job, clip, nh, nf, born, moved, held, want, deleted, onto>>
(* Holon moved the line to the page that holds a copy of it *)
MaySettle(f, b) == job = NoJob /\ rec[f][b].cp /\ Home(store, b) = f /\ b \notin unread["A"] \cup unread["B"]
Settle(f, b) ==
    /\ MaySettle(f, b) /\ rec' = [rec EXCEPT ![f][b] = Rec(@.pl, Place(store, b), FALSE)]
    /\ UNCHANGED <<store, file, unread, job, clip, nh, nf, born, moved, held, want, deleted, onto>>

(* The place that a line must have in a file *)
Owed(f, b) == IF Home(store, b) = f THEN Place(store, b)
              ELSE IF Copy(rec, f, b) /\ store[b] # "gone"
              THEN (IF rec[f][b].pl \in Blocks /\ file[f][rec[f][b].pl] = "no" THEN "top" ELSE rec[f][b].pl) ELSE "no"
\* a moved line leaves its old file only when the new file holds it now
HeldThere(f, b) == LET g == Other(f) IN Home(store, b) # g \/ (rec[g][b].pl # "no" /\ b \notin unread[g])
Due(f, b) == /\ b \notin unread[f] /\ (WithParent => \A a \in Above(store, b) \cap unread[f] : file[f][b] # "no" \/ file[f][a] # "no") /\ Owed(f, b) # file[f][b] /\ (Owed(f, b) # "no" \/ HeldThere(f, b))
             /\ ~(Copy(rec, f, b) /\ (store[b] = "gone" \/ Home(store, b) = f))
\* the text after a write: a line whose parent is not in the text stands at the top
Written(f) == LET t == [b \in Blocks |-> IF Due(f, b) THEN Owed(f, b) ELSE file[f][b]] IN
              [b \in Blocks |-> IF t[b] \in Blocks /\ t[t[b]] = "no" THEN "top" ELSE t[b]]
MayWrite(f) == job = NoJob /\ ToRead(f) = {} /\ Written(f) # file[f]
\* Models: crates/holon-file-sync/src/decide/write.rs:write_case
\*   crates/holon-file-sync-ports/src/disk.rs:change
WriteOr(f, stop) ==
    /\ MayWrite(f) /\ (stop => ns < MaxStop)
    /\ LET t == Written(f)
           new == [b \in Blocks |-> IF b \in unread[f] THEN rec[f][b] ELSE IF t[b] = "no" THEN None
                                    ELSE Rec(t[b], IF Home(store, b) = f THEN Place(store, b) ELSE t[b], Copy(rec, f, b))] IN
       /\ file' = [file EXCEPT ![f] = t]
       /\ IF stop THEN UNCHANGED <<rec, mark>> /\ open' = [open EXCEPT ![f] = new] /\ unread' = [unread EXCEPT ![f] = Blocks] /\ ns' = ns + 1 /\ doubt' = doubt \cup {f}
          ELSE rec' = [rec EXCEPT ![f] = new] /\ UNCHANGED <<stops, unread>>
       /\ held' = [held EXCEPT ![f] = @ \cup {b \in Blocks : t[b] # "no"}]
       \* a line that the person took out and that comes back because of a new line below it: for the person it is there again
       /\ want' = [b \in Blocks |-> IF t[b] # "no" /\ file[f][b] = "no" /\ \E k \in Below(store, b) : want[k] = "with"
                                     THEN (IF want[b] = "none" THEN f ELSE IF want[b] = Other(f) THEN "both" ELSE want[b]) ELSE want[b]]
    /\ UNCHANGED <<store, job, clip, nh, nf, born, moved, deleted, onto>>

System == \/ ApplyOr(FALSE) \/ \E f \in Files : WriteOr(f, FALSE)
          \/ UNCHANGED stops /\ \E f \in Files : Read(f) \/ \E b \in Blocks : Adopt(f, b) \/ Settle(f, b)
\* a stop with no write and no take-in under way: a decision that was not carried out is forgotten, and all files are read again
PlainStop == /\ ns < MaxStop /\ ns' = ns + 1 /\ job' = NoJob /\ unread' = [f \in Files |-> Blocks]
             /\ UNCHANGED <<store, file, rec, clip, nh, nf, born, moved, held, want, open, mark, doubt, deleted, onto>>
Stop == ApplyOr(TRUE) \/ StopBefore \/ PlainStop \/ \E f \in Files : WriteOr(f, TRUE)
Quiet == job = NoJob /\ \A f \in Files : ~MayRead(f) /\ ~MayWrite(f) /\ \A b \in Blocks : ~MayAdopt(f, b) /\ ~MaySettle(f, b)
Next == System \/ Stop \/ (UNCHANGED stops /\ (Holon \/ Editor)) \/ (Quiet /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(System)

(* Each line of the store is below a page, through lines that are there *)
Tree == \A b \in Blocks : store[b] # "gone" => Home(store, b) \in Files
(* A take-in deletes only a line that the text of this file held, and that is in no file any more *)
NotTaken == job.wrong = {}
(* At rest each file shows the store, and a line stands in a second file only as a copy *)
NothingWaits == Quiet => \A f \in Files, b \in Blocks : file[f][b] = Owed(f, b)
(* At rest each line is where the person left it, as long as they moved and deleted nothing in Holon. A line that they *)
(* took out of all files may be there because of a line below it that they did not take out *)
AsLeft == Quiet /\ ~moved => LET w == [b \in Blocks |-> IF want[b] \in {"againA", "againB"} THEN "none" ELSE want[b]] IN \A b \in Blocks :
    CASE w[b] \in Files -> Home(store, b) = w[b]
      [] w[b] = "both" -> store[b] # "gone" /\ \A f \in Files : file[f][b] # "no"
      [] w[b] = "none" -> store[b] = "gone" \/ \E k \in Below(store, b) : w[k] # "none"
      [] OTHER -> (b = C /\ ~born) \/ store[b] # "gone"
(* Also when the person moves lines in Holon: a line goes from the store only when they took it out of all files *)
NotLost == Quiet /\ "del" \notin HolonDoes => \A b \in Blocks : store[b] = "gone" => want[b] = "none" \/ (b = C /\ ~born)
(* A line that the person deleted in Holon and touched in no file stays deleted. After a stop in a take-in this is not so: MarkKeeps *)
DeletedStays == Quiet /\ doubt # Files => \A b \in deleted : store[b] = "gone"
(* As DeletedStays, but not for a line that the person moved in Holon to the page of its copy and deleted before Holon made the copy the line *)
DeletedSettled == Quiet /\ doubt # Files => \A b \in deleted \ onto : store[b] = "gone"
(* A line that a take-in deletes is not in the record of the other file: only its open write can name it *)
OnlyOpenNames == job # NoJob => \A b \in Blocks : job.to[b] = "gone" /\ job.st[b] # "gone" => rec[Other(job.f)][b].pl = "no"
(* A line that the person added in Holon is never shown in a file without its parent *)
ShownBelow == ~moved /\ want[C] = "with" => \A f \in Files : file[f][C] \in {"no", X}
=============================================================================
