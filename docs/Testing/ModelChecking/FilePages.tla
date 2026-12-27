----------------------------- MODULE FilePages -----------------------------
(***************************************************************************)
(* Whole files of the vault: which file has which page, how Holon         *)
(* finds a change whose event was lost, and when a page may be deleted     *)
(* because its file is gone. A job is one step here; what happens inside a *)
(* job and with single lines is in FileCrash and FileMove.                 *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS Files, Pages, MaxFile, MaxHolon, MaxFail, MaxRestart,
    Typed,        \* the pages in which the user types in Holon without a pause
    SlowScan,     \* a full listing each period
    ListedAfter,  \* a listing is a proof only when it started after each look that found a file or a page gone
    StillFolder,  \* a listing is a proof only when no folder changed during it
    OwnWaits,     \* a listing that is to be a proof and Holon's own writes never run at the same time
    AllRead,      \* no page is deleted before each file that a listing found new or changed had a look that began later
    Unchanged,    \* a page that Holon changed since the last sync stays, with a question
    WaitEnds,     \* a refused file is decided again when the row that it waits for changed
    ReadOther,    \* the job that is to refuse a second file reads the first one itself
    OverStays,    \* a page whose file was replaced by another page stays in the store, with a notice
    LostOrder,    \* the steps when a page goes because its file is gone, with a stop between them. "atomic": one step;
                  \* "going": the record ends and `NoFile` says that the page is going, the page goes, `NoFile` ends;
                  \* "record": the record ends, the page goes; "store": the page goes, the record ends
    BasePage,     \* the base of a `NoFile` counts only while the store has the page
    Back          \* the user can put a file back that they removed

Gone   == [pg |-> "gone", v |-> 0]
Unread == [pg |-> "unread", v |-> 0]     \* not looked at since the start
Bad    == [pg |-> "bad", v |-> 0]        \* the last read failed
None   == [pg |-> "none", v |-> 0]
Idle   == [pg |-> "idle", v |-> 0]
IsText(x) == x.pg \in Pages
NoWait == [h |-> "nofile", held |-> "none", now |-> FALSE]
NoRec  == [t |-> None, ref |-> None, w |-> NoWait]
NoScan == [on |-> FALSE, proof |-> FALSE, todo |-> {}, newer |-> {}, clean |-> TRUE]

VARIABLES disk,      \* file -> its text: a page and a version
          hint,      \* FileHint
          owed,      \* file -> a listing found it new or changed: "yes" until a look begins, "run" until this look ends
          look,      \* file -> the text that a running look read
          seen,      \* OnDisk
          rec,       \* Record: the text of the last sync, the refused text, the row it waits for and what it held; now: no new look at one of the two files since the decision
          lost,      \* page -> the base of a page whose file has another page now
          store,     \* page -> version, 0 = not there
          scan, listed,  \* the running listing; the pages for which the last listing is a proof
          boot, per,     \* the listing of the start is due; the slow period
          next, replaced, kept, absent, reborn, lied,   \* ghosts. absent: since the last sync there was a moment without a file of the page
          over, dropped,   \* over: page -> the file that another page replaced, while this file is there
          nf, nh, nb, nr,
          going, inj,    \* page -> the base of a page that goes, 0 = none; the page whose job runs
          trash, inHolon, made,   \* ghosts: the last file that the user removed; the pages changed in Holon; Holon made a file again
          quiet, slack   \* the idle count: periods minus listings since the rest
vars == <<disk, hint, owed, look, seen, rec, lost, store, scan, listed, boot, per, next, replaced, kept, absent, reborn, lied, over, dropped,
          nf, nh, nb, nr, quiet, slack, going, inj, trash, inHolon, made>>
ends == <<going, inj>>
ghosts == <<trash, inHolon, made>>

First == CHOOSE m \in [Pages -> Files] : \A p, q \in Pages : p # q => m[p] # m[q]
Num   == CHOOSE m \in [Pages -> 1..Cardinality(Pages)] : \A p, q \in Pages : p # q => m[p] # m[q]
Text0(f) == IF \E p \in Pages : First[p] = f THEN LET q == CHOOSE p \in Pages : First[p] = f IN [pg |-> q, v |-> Num[q]] ELSE Gone

Init ==
    /\ disk = [f \in Files |-> Text0(f)] /\ seen = disk
    /\ rec = [f \in Files |-> [NoRec EXCEPT !.t = IF Text0(f) = Gone THEN None ELSE Text0(f)]]
    /\ store = Num /\ lost = [p \in Pages |-> 0]
    /\ hint = {} /\ owed = [f \in Files |-> "no"] /\ look = [f \in Files |-> Idle] /\ scan = NoScan /\ listed = Pages
    /\ boot = FALSE /\ per = "wait" /\ next = Cardinality(Pages) + 1 /\ replaced = {} /\ kept = {}
    /\ absent = [p \in Pages |-> FALSE] /\ reborn = FALSE /\ lied = FALSE
    /\ over = [p \in Pages |-> "no"] /\ dropped = FALSE
    /\ nf = 0 /\ nh = 0 /\ nb = 0 /\ nr = 0 /\ quiet = TRUE /\ slack = 0
    /\ going = [p \in Pages |-> 0] /\ inj = "none" /\ trash = Gone /\ inHolon = {} /\ made = FALSE

\* a new look at a file of S ends "now" of its own refusal, and of all that wait for it
Again(rc, S) == [g \in Files |-> IF rc[g].ref # None /\ (g \in S \/ rc[g].w.h \in S) THEN [rc[g] EXCEPT !.w.now = FALSE] ELSE rc[g]]

(* What the facts say *)
Homes(p) == {f \in Files : rec[f].t.pg = p}
HasHome(p) == Homes(p) # {}
Home(p) == CHOOSE f \in Homes(p) : TRUE
Base(p) == IF HasHome(p) THEN rec[Home(p)].t.v ELSE IF going[p] # 0 /\ (BasePage => store[p] # 0) THEN going[p] ELSE lost[p]
RowOf(p) == IF HasHome(p) THEN [h |-> Home(p), held |-> seen[Home(p)].pg, now |-> TRUE] ELSE NoWait
CanTake(f) == /\ IsText(seen[f])
              /\ IF rec[f].ref = None THEN seen[f] # rec[f].t
                 ELSE seen[f] # rec[f].ref \/ (WaitEnds /\ RowOf(rec[f].ref.pg) # rec[f].w)
CanForget(f) == seen[f] = Gone /\ rec[f].ref # None
CanWrite(p) == /\ HasHome(p)
               /\ ~(OwnWaits /\ scan.on /\ scan.proof)
               /\ LET f == Home(p) IN /\ rec[f].ref = None /\ seen[f] = rec[f].t /\ store[p] # rec[f].t.v
                                      /\ f \notin hint /\ look[f] = Idle
NoFile(p) == (lost[p] # 0 /\ (OverStays => store[p] = 0)) \/ (HasHome(p) /\ seen[Home(p)] = Gone) \/ (going[p] # 0 /\ store[p] # 0)
Nowhere(p) == \A g \in Files : seen[g].pg # p
NeedsProof(p) == NoFile(p) /\ Nowhere(p) /\ p \notin listed
CanGo(p) == /\ NoFile(p) /\ Nowhere(p) /\ p \in listed
            /\ (AllRead => \A f \in Files : owed[f] = "no")
            /\ (Unchanged => store[p] \in {0, Base(p)})
MayStep(p) == going[p] # 0 /\ (inj = p \/ store[p] \notin {going[p]} \/ CanGo(p))
MayMake(p) == /\ LostOrder # "atomic" /\ store[p] # 0 /\ ~HasHome(p) /\ lost[p] = 0 /\ going[p] = 0 /\ inj = "none" /\ ~made
              /\ Nowhere(p) /\ p \in listed /\ hint = {} /\ \A f \in Files : seen[f] # Bad /\ (seen[f] = Unread => rec[f] = NoRec) /\ owed[f] = "no"
ScanDue == boot \/ per = "due" \/ \E p \in Pages : NeedsProof(p)
AtRest == /\ hint = {} /\ ~scan.on /\ ~ScanDue
          /\ \A f \in Files : look[f] = Idle /\ seen[f] # Bad /\ ~CanTake(f) /\ ~CanForget(f)
          /\ \A p \in Pages : ~CanWrite(p) /\ ~CanGo(p) /\ ~MayStep(p)
\* must be the last conjunct of an action: it reads the next state
EnvStep == quiet' = AtRest' /\ slack' = 0
NetStep(d) == quiet' = (quiet \/ AtRest') /\ slack' = (IF ~quiet THEN 0 ELSE IF d = 1 /\ slack = 1 THEN 1 ELSE slack + d)

----------------------------------------------------------------------------
(* The user and the world *)
Outside(d2, S, folder, back) ==   \* the files of S change; the event of each can be lost
    /\ nf < MaxFile /\ nf' = nf + 1 /\ disk' = d2
    /\ \E D \in SUBSET S : hint' = hint \cup D
    /\ replaced' = (replaced \cup ({disk[f].v : f \in S} \ ({0} \cup {d2[f].v : f \in Files}))) \ back
    /\ absent' = [p \in Pages |-> absent[p] \/ \A f \in Files : d2[f].pg # p]
    /\ scan' = [scan EXCEPT !.clean = @ /\ ~(folder /\ scan.on)]
    /\ over' = [p \in Pages |-> LET G == {g \in Files : disk[g].pg = p /\ d2[g] # Gone /\ rec[g].t.pg = p} IN
                  IF \E f \in Files : d2[f].pg = p THEN "no" ELSE IF G # {} THEN CHOOSE g \in G : TRUE
                  ELSE IF over[p] \in Files /\ d2[over[p]] = Gone THEN "no" ELSE over[p]]
    /\ UNCHANGED <<owed, lied, dropped, look, seen, rec, lost, store, listed, boot, per, kept, reborn, nh, nb, nr>>
    /\ EnvStep
(* The file comes back. Not judged when the user changed or deleted the page in Holon *)
PutBack(f) == /\ Back /\ trash # Gone /\ disk[f] = Gone /\ UNCHANGED <<ends, ghosts>> /\ next' = next
              /\ Outside([disk EXCEPT ![f] = trash], {f}, TRUE, IF trash.pg \in inHolon THEN {} ELSE {trash.v})
User == \E f \in Files :
    \/ PutBack(f)
    \/ /\ IsText(disk[f]) /\ UNCHANGED <<ends, inHolon, made>>
       /\ \/ next' = next + 1 /\ UNCHANGED trash /\ Outside([disk EXCEPT ![f].v = next], {f}, FALSE, {})
          \/ next' = next /\ trash' = (IF Back THEN disk[f] ELSE trash) /\ Outside([disk EXCEPT ![f] = Gone], {f}, TRUE, {})
          \/ \E g \in Files \ {f} : next' = next /\ UNCHANGED trash /\ Outside([disk EXCEPT ![f] = Gone, ![g] = disk[f]], {f, g}, TRUE, {})
          \/ \E g \in Files \ {f} : next' = next /\ disk[g] # disk[f] /\ UNCHANGED trash /\ Outside([disk EXCEPT ![g] = disk[f]], {g}, TRUE, {})
Holon == \E p \in Pages :
    /\ nh < MaxHolon /\ nh' = nh + 1 /\ store[p] # 0 /\ UNCHANGED <<ends, trash, made>> /\ inHolon' = (IF Back THEN inHolon \cup {p} ELSE inHolon)
    /\ \/ store' = [store EXCEPT ![p] = next] /\ next' = next + 1
       \/ store' = [store EXCEPT ![p] = 0] /\ next' = next
    /\ replaced' = replaced \cup {store[p]}
    /\ UNCHANGED <<owed, lied, over, dropped, disk, hint, look, seen, rec, lost, scan, listed, boot, per, kept, absent, reborn, nf, nb, nr>>
    /\ EnvStep
\* The user types without a pause: two texts in turn, so that the states stay finite
Types == \E p \in Typed :
    /\ UNCHANGED <<ends, ghosts>> /\ store[p] # 0 /\ store' = [store EXCEPT ![p] = IF @ = 101 THEN 102 ELSE 101] /\ replaced' = replaced \cup {store[p]}
    /\ UNCHANGED <<owed, lied, over, dropped, disk, hint, look, seen, rec, lost, scan, listed, boot, per, next, kept, absent, reborn, nf, nh, nb, nr>>
    /\ EnvStep
Restart ==   \* all records are saved here; FileCrash and FileMove have the others
    /\ nr < MaxRestart /\ nr' = nr + 1 /\ inj' = "none" /\ UNCHANGED ghosts
    /\ going' = IF LostOrder = "record" THEN [p \in Pages |-> 0] ELSE going
    /\ hint' = {} /\ owed' = [f \in Files |-> "no"] /\ look' = [f \in Files |-> Idle] /\ seen' = [f \in Files |-> Unread]
    /\ scan' = NoScan /\ listed' = {} /\ boot' = TRUE /\ per' = "wait" /\ rec' = Again(rec, Files)
    /\ UNCHANGED <<lied, over, dropped, disk, lost, store, next, replaced, kept, absent, reborn, nf, nh, nb>>
    /\ EnvStep

----------------------------------------------------------------------------
(* The net *)
\* the pages for which a listing is no proof any more, because a look of f found c: the file is gone, also when it was
\* not known before (the listing saw it, now it has another name), or it has another page now
Left(f, c) == IF ~ListedAfter THEN (IF c.pg = seen[f].pg THEN {} ELSE {rec[f].t.pg})
              ELSE IF c = Gone \/ (IsText(seen[f]) /\ c.pg # seen[f].pg) \/ (seen[f] = Unread /\ rec[f] # NoRec /\ c.pg # rec[f].t.pg)
              THEN Pages ELSE {}
Saw(f, c) ==
    /\ seen' = [seen EXCEPT ![f] = c]
    /\ listed' = listed \ Left(f, c) /\ scan' = [scan EXCEPT !.newer = @ \ Left(f, c)]

StartLook(f) ==
    /\ f \in hint /\ look[f] = Idle /\ hint' = hint \ {f}
    /\ owed' = [owed EXCEPT ![f] = IF @ = "yes" THEN "run" ELSE @]
    /\ \/ look' = [look EXCEPT ![f] = disk[f]] /\ UNCHANGED nb
       \/ /\ nb < MaxFail /\ nb' = nb + 1 /\ IsText(disk[f]) /\ disk[f] # rec[f].t   \* the stamp of the record: no read
          /\ look' = [look EXCEPT ![f] = Bad]
    /\ UNCHANGED <<lied, over, dropped, disk, seen, rec, lost, store, scan, listed, boot, per, next, replaced, kept, absent, reborn, nf, nh, nr>>
    /\ IF nb' = nb THEN NetStep(0) ELSE EnvStep
\* Models: crates/holon-file-sync/src/decide.rs:page_for
EndLook(f) ==
    /\ look[f] # Idle /\ Saw(f, look[f]) /\ look' = [look EXCEPT ![f] = Idle]
    /\ owed' = [owed EXCEPT ![f] = IF @ = "run" THEN "no" ELSE @]
    /\ rec' = IF look[f] = seen[f] THEN rec ELSE Again(rec, {f})
    /\ UNCHANGED <<lied, over, dropped, disk, hint, lost, store, boot, per, next, replaced, kept, absent, reborn, nf, nh, nb, nr>>
    /\ NetStep(0)
LookAgain(f) ==
    /\ seen[f] = Bad /\ f \notin hint /\ look[f] = Idle /\ hint' = hint \cup {f}
    /\ UNCHANGED <<owed, lied, over, dropped, disk, look, seen, rec, lost, store, scan, listed, boot, per, next, replaced, kept, absent, reborn, nf, nh, nb, nr>>
    /\ NetStep(0)

\* One step for "read f, read the file h that has its page, see that the stamp of f is the same": at the read of h both facts hold
\* Models: crates/holon-file-sync/src/net.rs:page_has_file
TakeIn(f) ==
    /\ CanTake(f) /\ (disk[f].pg # inj \/ disk[f] = Gone) /\ UNCHANGED inj
    /\ going' = [p \in Pages |-> IF p = disk[f].pg THEN 0 ELSE going[p]]
    /\ LET c == disk[f]  p == c.pg  h == Home(p)  other == HasHome(p) /\ h # f
           base == Base(p)
           q == rec[f].t.pg
           asks == ReadOther /\ c # Gone /\ other
       IN \E o \in IF ~asks THEN {Idle} ELSE {disk[h]} \cup (IF nb < MaxFail /\ IsText(disk[h]) /\ disk[h] # rec[h].t THEN {Bad} ELSE {}) :
          LET held == other /\ (IF asks THEN o ELSE seen[h]).pg \in {p, "unread", "bad"}
              rc == Again(rec, (IF c = seen[f] THEN {} ELSE {f}) \cup (IF asks /\ o # seen[h] THEN {h} ELSE {}))
              left == Left(f, c) \cup (IF asks THEN Left(h, o) ELSE {})
          IN
          /\ nb' = IF o = Bad THEN nb + 1 ELSE nb
          /\ IF c = Gone
             THEN hint' = hint \cup {f} /\ UNCHANGED <<seen, listed, scan, rec, lost, store, kept, absent>>
             ELSE /\ seen' = [g \in Files |-> IF g = f THEN c ELSE IF asks /\ g = h THEN o ELSE seen[g]]
                  /\ listed' = listed \ left /\ scan' = [scan EXCEPT !.newer = @ \ left]
                  /\ IF held
                     THEN /\ rec' = [rc EXCEPT ![f].ref = c, ![f].w = [h |-> h, held |-> seen'[h].pg, now |-> TRUE]]
                          /\ hint' = IF ~ReadOther /\ IsText(seen[h]) THEN hint \cup {h} ELSE hint   \* is it still there?
                          /\ UNCHANGED <<lost, store, kept, absent>>
                     ELSE /\ rec' = [g \in Files |-> IF g = f THEN [NoRec EXCEPT !.t = c]
                                                     ELSE IF rc[g].t.pg = p THEN [rc[g] EXCEPT !.t = None] ELSE rc[g]]
                          /\ lost' = [x \in Pages |-> IF x = p THEN 0 ELSE IF x = q THEN rec[f].t.v ELSE lost[x]]
                          /\ store' = [store EXCEPT ![p] = IF c.v = base THEN @ ELSE c.v]
                          /\ kept' = IF c.v # base /\ store[p] \notin {0, base, c.v} THEN kept \cup {store[p]} ELSE kept
                          /\ absent' = [absent EXCEPT ![p] = FALSE]
                          /\ UNCHANGED hint
          /\ lied' = (lied \/ (held /\ rec'[f].w.held = p /\ disk[h].pg # p))   \* only here can the notice "two files" come: is it true now?
          /\ UNCHANGED <<owed, disk, look, boot, per, next, replaced, reborn, over, dropped, nf, nh, nr>>
          /\ IF o = Bad THEN EnvStep ELSE NetStep(0)
Forget(f) ==   \* a refused file is gone
    /\ CanForget(f) /\ rec' = [rec EXCEPT ![f].ref = None, ![f].w = NoWait]
    /\ UNCHANGED <<owed, lied, over, dropped, disk, hint, look, seen, lost, store, scan, listed, boot, per, next, replaced, kept, absent, reborn, nf, nh, nb, nr>>
    /\ NetStep(0)

\* the file of the page: a new text, or the page is deleted in Holon
WriteOut(p) ==
    /\ CanWrite(p)
    /\ LET f == Home(p)  t == IF store[p] = 0 THEN Gone ELSE [pg |-> p, v |-> store[p]] IN
       IF disk[f] # rec[f].t THEN hint' = hint \cup {f} /\ UNCHANGED <<disk, seen, rec, scan>>
       ELSE /\ disk' = [disk EXCEPT ![f] = t] /\ seen' = [seen EXCEPT ![f] = t]
            /\ rec' = [rec EXCEPT ![f] = IF t = Gone THEN NoRec ELSE [NoRec EXCEPT !.t = t]]
            /\ scan' = [scan EXCEPT !.clean = @ /\ ~scan.on]   \* the write changes the time of the folder
            /\ hint' \in {hint, hint \cup {f}}                   \* the event of Holon's own write
    /\ UNCHANGED <<owed, lied, over, dropped, look, lost, store, listed, boot, per, next, replaced, kept, absent, reborn, nf, nh, nb, nr>>
    /\ NetStep(0)
\* the file of the page is gone: the page leaves the store
\* Models: crates/holon-file-sync-ports/src/disk.rs:gone_proof
PageGone(p) ==
    /\ CanGo(p) /\ going[p] = 0
    /\ IF HasHome(p) /\ disk[Home(p)] # Gone
       THEN hint' = hint \cup {Home(p)} /\ UNCHANGED <<ends, rec, lost, store, absent, reborn, kept>>
       ELSE IF LostOrder \in {"going", "record"} /\ store[p] # 0   \* first the record
       THEN /\ going' = [going EXCEPT ![p] = Base(p)] /\ inj' = p /\ UNCHANGED <<hint, store, absent, reborn, kept>>
            /\ lost' = [lost EXCEPT ![p] = 0] /\ rec' = [g \in Files |-> IF rec[g].t.pg = p THEN [rec[g] EXCEPT !.t = None] ELSE rec[g]]
       ELSE LET unsure == store[p] # 0 /\ \E g \in Files : seen[g] = Bad   \* a file that cannot be read stops nobody: a kept copy and a notice
            IN /\ store' = [store EXCEPT ![p] = 0] /\ UNCHANGED ends
               /\ lost' = IF LostOrder = "store" /\ store[p] # 0 THEN lost ELSE [lost EXCEPT ![p] = 0]
               /\ rec' = [g \in Files |-> IF rec[g].t.pg = p /\ ~(LostOrder = "store" /\ store[p] # 0) THEN [rec[g] EXCEPT !.t = None] ELSE rec[g]]
               /\ absent' = [absent EXCEPT ![p] = FALSE]
               /\ kept' = IF unsure THEN kept \cup {store[p]} ELSE kept
               /\ reborn' = (reborn \/ (store[p] # 0 /\ ~absent[p] /\ ~unsure)) /\ UNCHANGED hint
    /\ dropped' = (dropped \/ (store[p] # 0 /\ store'[p] = 0 /\ over[p] # "no"))
    /\ UNCHANGED <<owed, lied, over, disk, look, seen, scan, listed, boot, per, next, replaced, nf, nh, nb, nr>>
    /\ NetStep(0)

\* the page goes after its record; the last step ends `NoFile`. A page that Holon changed in between stays, with the question
GoingStep(p) ==
    /\ MayStep(p)
    /\ LET unsure == \E g \in Files : seen[g] = Bad IN
       IF store[p] = going[p]
       THEN /\ store' = [store EXCEPT ![p] = 0] /\ UNCHANGED lost /\ absent' = [absent EXCEPT ![p] = FALSE]
            /\ going' = (IF LostOrder = "record" THEN [going EXCEPT ![p] = 0] ELSE going) /\ inj' = (IF LostOrder = "record" THEN "none" ELSE p)
            /\ kept' = (IF unsure THEN kept \cup {store[p]} ELSE kept) /\ reborn' = (reborn \/ (~absent[p] /\ ~unsure))
       ELSE /\ going' = [going EXCEPT ![p] = 0] /\ inj' = "none" /\ lost' = [lost EXCEPT ![p] = IF store[p] = 0 THEN 0 ELSE going[p]]
            /\ UNCHANGED <<store, absent, kept, reborn>>
    /\ UNCHANGED <<ghosts, owed, lied, over, dropped, disk, hint, look, seen, rec, scan, listed, boot, per, next, replaced, nf, nh, nb, nr>>
    /\ NetStep(0)
\* a page of the store without a record and without a word about its file: Holon writes the file (here only the mark)
MakeFile(p) ==
    /\ MayMake(p) /\ made' = TRUE
    /\ UNCHANGED <<ends, trash, inHolon, owed, lied, over, dropped, disk, hint, look, seen, rec, lost, store, scan, listed, boot, per, next, replaced, kept, absent, reborn, nf, nh, nb, nr>>
    /\ NetStep(0)

Elapse ==
    /\ SlowScan /\ per = "wait" /\ ~boot /\ per' = "due"
    /\ UNCHANGED <<owed, lied, over, dropped, disk, hint, look, seen, rec, lost, store, scan, listed, boot, next, replaced, kept, absent, reborn, nf, nh, nb, nr>>
    /\ NetStep(1)
\* Models: crates/holon-file-sync-ports/src/disk.rs:list
StartScan ==
    /\ ~scan.on /\ ScanDue
    /\ scan' = [on |-> TRUE, proof |-> \E p \in Pages : NeedsProof(p), todo |-> Files, newer |-> Pages, clean |-> TRUE]
    /\ boot' = FALSE /\ per' = "out"
    /\ UNCHANGED <<owed, lied, over, dropped, disk, hint, look, seen, rec, lost, store, listed, next, replaced, kept, absent, reborn, nf, nh, nb, nr>>
    /\ quiet' = quiet /\ slack' = (IF ~quiet THEN 0 ELSE IF slack = 0 THEN 9 ELSE slack - 1)
\* the listing goes from file to file; the user can rename between the steps
ScanFile(f) ==
    /\ scan.on /\ f \in scan.todo /\ scan' = [scan EXCEPT !.todo = @ \ {f}]
    /\ hint' = IF seen[f] # Bad /\ disk[f] # seen[f] /\ ~(seen[f] = Unread /\ disk[f] = Gone /\ rec[f] = NoRec)
               THEN hint \cup {f} ELSE hint
    /\ owed' = [owed EXCEPT ![f] = IF seen[f] # Bad /\ disk[f] # seen[f] /\ ~(seen[f] = Unread /\ disk[f] = Gone /\ rec[f] = NoRec)
                                   THEN "yes" ELSE @]
    /\ UNCHANGED <<lied, over, dropped, disk, look, seen, rec, lost, store, listed, boot, per, next, replaced, kept, absent, reborn, nf, nh, nb, nr>>
    /\ IF hint' = hint THEN NetStep(0) ELSE quiet' = FALSE /\ slack' = 0   \* a change that was not known: the rest is over
EndScan ==
    /\ scan.on /\ scan.todo = {} /\ scan' = NoScan /\ per' = "wait"
    /\ listed' = IF scan.clean \/ ~StillFolder THEN listed \cup scan.newer ELSE listed
    /\ UNCHANGED <<owed, lied, over, dropped, disk, hint, look, seen, rec, lost, store, boot, next, replaced, kept, absent, reborn, nf, nh, nb, nr>>
    /\ NetStep(0)

Same(A) == UNCHANGED <<ends, ghosts>> /\ A
OfFile(f) == Same(StartLook(f)) \/ Same(EndLook(f)) \/ Same(LookAgain(f)) \/ (UNCHANGED ghosts /\ TakeIn(f)) \/ Same(Forget(f)) \/ Same(ScanFile(f))
Goes(p) == (UNCHANGED ghosts /\ PageGone(p)) \/ GoingStep(p)
OfPage(p) == Same(WriteOut(p)) \/ Goes(p) \/ MakeFile(p)
\* Models: crates/holon-file-sync/src/net.rs:finish
Net == Same(Elapse) \/ Same(StartScan) \/ Same(EndScan) \/ (\E f \in Files : OfFile(f)) \/ (\E p \in Pages : OfPage(p))
Next == User \/ Holon \/ Types \/ Restart \/ Net \/ (~SlowScan /\ AtRest /\ UNCHANGED vars)
Fair == /\ WF_vars(Same(Elapse)) /\ WF_vars(Same(StartScan)) /\ WF_vars(Same(EndScan))
        /\ \A f \in Files : /\ WF_vars(Same(StartLook(f))) /\ WF_vars(Same(EndLook(f))) /\ WF_vars(Same(LookAgain(f)))
                            /\ WF_vars(UNCHANGED ghosts /\ TakeIn(f)) /\ WF_vars(Same(Forget(f))) /\ WF_vars(Same(ScanFile(f)))
        /\ \A p \in Pages : WF_vars(Same(WriteOut(p))) /\ WF_vars(Goes(p))
Spec == Init /\ [][Next]_vars /\ Fair

----------------------------------------------------------------------------
NoLoss == \A v \in 1..(next - 1) : v \in replaced \cup kept \cup {store[p] : p \in Pages} \cup {disk[f].v : f \in Files}
(* No page leaves the store when at each moment since the last sync a file had it, and all files could be read *)
NotReborn == ~reborn
(* The notice "two files have this page" stands while w.now and w.held = the page. When it comes, both files have the page at this moment *)
ToldIsTrue == ~lied
(* `mv b.org a.org`: the page of a.org does not leave the store while a.org is there. Only when Holon knew the page *)
(* there: a page that came to a.org and was replaced before any look left no trace, as after `rm`                   *)
ReplacedStays == ~dropped
(* Holon does not make a file again that the user removed *)
NotMade == ~made
OneFilePerPage == \A f, g \in Files : f # g /\ IsText(rec[f].t) => rec[f].t.pg # rec[g].t.pg
(* At rest a full listing runs one time for each period, and nothing else runs *)
IdleScans == quiet => slack \in {0, 1}
(* Files and store agree. A second file with the same page stays refused while the first one has it *)
FileFits(f) == IF disk[f] = Gone THEN rec[f] = NoRec \/ (rec[f].ref = None /\ store[rec[f].t.pg] # rec[f].t.v)   \* Holon changed the page after its file went: the person is asked
               ELSE \/ rec[f] = [NoRec EXCEPT !.t = disk[f]] /\ store[disk[f].pg] = disk[f].v
                    \/ rec[f].ref = disk[f] /\ HasHome(disk[f].pg) /\ Home(disk[f].pg) # f
                       /\ disk[Home(disk[f].pg)].pg = disk[f].pg
PageFits(p) == \/ store[p] = 0 \/ \E f \in Files : disk[f] = [pg |-> p, v |-> store[p]]
               \/ (HasHome(p) /\ rec[Home(p)].ref # None)      \* the user put a copy of another page over its file: the notice stands
               \/ /\ \A f \in Files : disk[f].pg # p              \* the page has no file: a notice with two answers stands
                  /\ \/ lost[p] # 0                               \* another page has its file
                     \/ HasHome(p) /\ store[p] # Base(p)          \* the file is gone, and Holon changed the page
Fits == (\A f \in Files : FileFits(f)) /\ \A p \in Pages : PageFits(p)
Agrees == <>[]Fits
(* The user types in one page without a pause: the deletion or rename of the file of another page arrives all the same *)
OthersAgree == <>[](\A p \in Pages \ Typed : PageFits(p))
=============================================================================
