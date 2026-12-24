---------------------------- MODULE FileOpenGone ----------------------------
(***************************************************************************)
(* An open write of a page whose file is not at its path any more: may     *)
(* Holon make the file again, or does the page wait? Between the exchange  *)
(* of the file and the save of the end Holon can stop, and the person can  *)
(* edit, rename or delete the file. Listings and lost events: FilePages.   *)
(* The exchange itself and what a slot has: FileSlotOrder.                 *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS a, b, c, d, P, Q, Files, Pages,   \* a has P, c has Q, b is free or has another file, d is free
    MaxPerson, MaxBlock, MaxStop,
    Typed,        \* the pages in which the user types one word in Holon
    OnlyDown,     \* the person changes files only while Holon is off
    TakesOver,    \* the person can move a file to a path whose last record names another page
    OnlyListing,  \* only a listing proves that no file has the page; FALSE: the old file in a slot is a proof too
    WhoWaits,     \* a file that cannot be read makes a page with an open write wait: "could": when it has no record or its
                  \* last record names the page; "each": always; "named", "norecord": only one half of "could"
    WaitNotice,   \* a page that waits without a file has a notice of its own
    ListedAfter   \* a listing is a proof only when it began after the look that found the file gone

Gone == [pg |-> "gone", w |-> {}, ok |-> TRUE]
NoList == [on |-> FALSE, todo |-> {}, newer |-> {}, clean |-> TRUE]

VARIABLES up, boot,       \* Holon runs; the listing of the start is due
    disk,                 \* file -> page, words of the text, can it be read
    seen, stale,          \* what the last look at a file found; files with an event that waits
    rec,                  \* file -> the page of its last record
    live, store, home, base,   \* page -> is it in the store, its words, its path, the words of the last sync
    open, slot,           \* saved: the write of the page is open; a slot has its old file
    list, proof,          \* the running listing; the pages for which a listing is a proof
    note,                 \* page -> the unreadable file that its own notice names
    news, double,         \* ghosts: pages with a word of the person that the person did not delete; a second file was made
    np, nb, ns
vars == <<up, boot, disk, seen, stale, rec, live, store, home, base, open, slot, list, proof, note, news, double, np, nb, ns>>
counts == <<np, nb, ns>>

FileOf(p, w) == [pg |-> p, w |-> w, ok |-> TRUE]
Init ==
    /\ disk \in {[f \in Files |-> IF f = a THEN FileOf(P, {}) ELSE IF f = c /\ Q \in Pages THEN FileOf(Q, {}) ELSE IF f = b THEN x ELSE Gone]
                 : x \in {Gone, FileOf("other", {}), FileOf(P, {})}}   \* a refused copy of P has a record too
    /\ seen = [f \in Files |-> disk[f].pg] /\ stale = {}
    /\ rec \in {[f \in Files |-> IF disk[f] = Gone \/ (f = b /\ new) THEN "none" ELSE disk[f].pg] : new \in BOOLEAN}
    /\ up = TRUE /\ boot = FALSE /\ live = Pages /\ store = [p \in Pages |-> {}] /\ base = store
    /\ home = [p \in Pages |-> IF p = P THEN a ELSE c]
    /\ open = {} /\ slot = {} /\ list = NoList /\ proof = {} /\ note = [p \in Pages |-> "none"]
    /\ news = {} /\ double = FALSE /\ np = 0 /\ nb = 0 /\ ns = 0

Has(f, p) == disk[f].pg = p /\ disk[f].ok
HomeGone(p) == seen[home[p]] = "gone"   Found(p) == {f \in Files : seen[f] = p}
Blocks(p) == {f \in Files \ {home[p]} : seen[f] = "bad" /\
                 \/ WhoWaits = "each" \/ (rec[f] = p /\ WhoWaits # "norecord")
                 \/ (rec[f] = "none" /\ p \in open /\ WhoWaits # "named")}   \* a page that ends does not wait for a file without a record
Proven(p) == p \in live /\ HomeGone(p) /\ Found(p) = {} /\ p \in proof
----------------------------------------------------------------------------
(* The person and the world *)
Moved(S, folder) == /\ stale' = (IF up THEN stale \cup S ELSE stale)
                    /\ list' = [list EXCEPT !.clean = @ /\ ~folder]
                    /\ UNCHANGED <<up, boot, seen, rec, live, store, home, base, open, slot, proof, note, double, ns>>
MayMoveTo(f, g) == /\ disk[g] = Gone /\ \A p \in live : home[p] = g => disk[f].pg = p
                   /\ TakesOver \/ rec[g] \in {"none", disk[f].pg}
Person == /\ np < MaxPerson /\ np' = np + 1 /\ UNCHANGED nb /\ (OnlyDown => ~up)
          /\ \E f \in Files : disk[f] # Gone /\
             \/ /\ disk[f].pg \in Pages /\ disk[f].ok /\ "person" \notin disk[f].w /\ news' = news \cup {disk[f].pg}
                /\ disk' = [disk EXCEPT ![f].w = @ \cup {"person"}] /\ Moved({f}, FALSE)
             \/ disk' = [disk EXCEPT ![f] = Gone] /\ news' = (IF "person" \in disk[f].w THEN news \ {disk[f].pg} ELSE news) /\ Moved({f}, TRUE)
             \/ \E g \in Files \ {f} : /\ MayMoveTo(f, g) /\ UNCHANGED news
                                       /\ disk' = [disk EXCEPT ![f] = Gone, ![g] = disk[f]] /\ Moved({f, g}, TRUE)
Block == /\ nb < MaxBlock /\ nb' = nb + 1 /\ UNCHANGED <<np, news>>
         /\ \E f \in Files : disk[f] # Gone /\ disk[f].ok /\ disk' = [disk EXCEPT ![f].ok = FALSE] /\ Moved({f}, FALSE)
Unblock == /\ UNCHANGED <<np, nb, news>>   \* it need not come: no fairness
           /\ \E f \in Files : ~disk[f].ok /\ disk' = [disk EXCEPT ![f].ok = TRUE] /\ Moved({f}, FALSE)
Types == \E p \in Typed : /\ up /\ p \in live /\ "holon" \notin store[p] /\ store' = [store EXCEPT ![p] = @ \cup {"holon"}]
            /\ UNCHANGED <<up, boot, disk, seen, stale, rec, live, home, base, open, slot, list, proof, note, news, double, counts>>
Stop == /\ up /\ ns < MaxStop /\ ns' = ns + 1 /\ up' = FALSE /\ stale' = {} /\ seen' = [f \in Files |-> "unread"]
        /\ list' = NoList /\ proof' = {} /\ note' = [p \in Pages |-> "none"]
        /\ UNCHANGED <<boot, disk, rec, live, store, home, base, open, slot, news, double, np, nb>>
Start == /\ ~up /\ up' = TRUE /\ boot' = TRUE /\ stale' = {home[p] : p \in open}
         /\ UNCHANGED <<disk, seen, rec, live, store, home, base, open, slot, list, proof, note, news, double, counts>>
----------------------------------------------------------------------------
(* Holon *)
Read(f) == LET s == IF disk[f].ok THEN disk[f].pg ELSE "bad" IN
    /\ seen' = [seen EXCEPT ![f] = s]
    /\ rec' = [rec EXCEPT ![f] = IF s = "bad" \/ (s = "gone" /\ \E p \in live : home[p] = f) THEN @ ELSE IF s = "gone" THEN "none" ELSE s]
    /\ note' = [p \in Pages |-> IF note[p] = f /\ s # "bad" THEN "none" ELSE note[p]]
Look(f) == /\ f \in stale /\ stale' = stale \ {f} /\ Read(f)
           /\ LET left == IF ListedAfter /\ disk[f] = Gone THEN Pages ELSE {} IN
              proof' = proof \ left /\ list' = [list EXCEPT !.newer = @ \ left]
           /\ UNCHANGED <<up, boot, disk, live, store, home, base, open, slot, news, double, counts>>
StartList == /\ ~list.on /\ (boot \/ \E p \in live : HomeGone(p) /\ Found(p) = {} /\ p \notin proof)
             /\ boot' = FALSE /\ list' = [on |-> TRUE, todo |-> Files, newer |-> Pages, clean |-> TRUE]
             /\ UNCHANGED <<up, disk, seen, stale, rec, live, store, home, base, open, slot, proof, note, news, double, counts>>
\* a file that the listing does not find is no look: the look comes after it
ListFile(f) == /\ f \in list.todo /\ list' = [list EXCEPT !.todo = @ \ {f}]
               /\ IF disk[f] = Gone THEN stale' = (IF seen[f] = "gone" THEN stale ELSE stale \cup {f}) /\ UNCHANGED <<seen, rec, note>>
                  ELSE Read(f) /\ UNCHANGED stale
               /\ UNCHANGED <<up, boot, disk, live, store, home, base, open, slot, proof, news, double, counts>>
EndList == /\ list.on /\ list.todo = {} /\ list' = NoList /\ proof' = (IF list.clean THEN proof \cup list.newer ELSE proof)
           /\ UNCHANGED <<up, boot, disk, seen, stale, rec, live, store, home, base, open, slot, note, news, double, counts>>
OpenWrite(p) == /\ p \in live \ open /\ store[p] # base[p] /\ seen[home[p]] = p /\ open' = open \cup {p}
                /\ UNCHANGED <<up, boot, disk, seen, stale, rec, live, store, home, base, slot, list, proof, note, news, double, counts>>
Exchange(p) == /\ p \in open /\ Has(home[p], p) /\ disk[home[p]].w = base[p]
               /\ disk' = [disk EXCEPT ![home[p]].w = store[p]] /\ slot' = slot \cup {p}
               /\ UNCHANGED <<up, boot, seen, stale, rec, live, store, home, base, open, list, proof, note, news, double, counts>>
Synced(p, f, words) ==   \* the save: file, store and record agree, no write is open
    /\ home' = [home EXCEPT ![p] = f] /\ store' = [store EXCEPT ![p] = words] /\ base' = [base EXCEPT ![p] = disk'[f].w]
    /\ open' = open \ {p} /\ slot' = slot \ {p} /\ note' = [note EXCEPT ![p] = "none"] /\ seen' = [seen EXCEPT ![f] = p]
    /\ rec' = [g \in Files |-> IF g = f THEN p ELSE IF g = home[p] THEN "none" ELSE rec[g]]
\* the end of the write, or a text of the person at the path of the page
TakeIn(p) == /\ p \in live /\ Has(home[p], p) /\ disk[home[p]].w # base[p] /\ UNCHANGED disk
             /\ Synced(p, home[p], store[p] \cup disk[home[p]].w)
             /\ UNCHANGED <<up, boot, stale, live, list, proof, news, double, counts>>
Adopt(p, f) == /\ seen[f] = p /\ (p \in live => HomeGone(p)) /\ UNCHANGED <<up, boot, disk, list, proof, news, double, counts>>
               /\ IF Has(f, p) THEN /\ Synced(p, f, IF p \in live THEN store[p] \cup disk[f].w ELSE disk[f].w)
                                    /\ live' = live \cup {p} /\ UNCHANGED stale
                  ELSE f \notin stale /\ stale' = stale \cup {f} /\ UNCHANGED <<seen, rec, live, store, home, base, open, slot, note>>
\* Models: crates/holon-file-sync/src/decide/write.rs:unless_renamed
Make(p) == /\ p \in open /\ ((~OnlyListing /\ p \in slot /\ HomeGone(p)) \/ (Proven(p) /\ Blocks(p) = {}))
           /\ UNCHANGED <<up, boot, live, proof, news, counts>>
           /\ IF disk[home[p]] = Gone
              THEN /\ disk' = [disk EXCEPT ![home[p]] = FileOf(p, store[p])] /\ Synced(p, home[p], store[p])
                   /\ double' = (double \/ \E f \in Files : disk[f].pg = p) /\ list' = [list EXCEPT !.clean = FALSE] /\ UNCHANGED stale
              ELSE /\ home[p] \notin stale /\ stale' = stale \cup {home[p]}
                   /\ UNCHANGED <<disk, seen, rec, store, home, base, open, slot, list, note, double>>
Wait(p) == /\ WaitNotice /\ Proven(p) /\ note[p] \notin Blocks(p) /\ \E f \in Blocks(p) : note' = [note EXCEPT ![p] = f]
           /\ UNCHANGED <<up, boot, disk, seen, stale, rec, live, store, home, base, open, slot, list, proof, news, double, counts>>
\* no open write, nothing new in the store: the person deleted the page (FilePages has the rules)
PageEnds(p) == /\ p \notin open /\ store[p] = base[p] /\ Proven(p) /\ Blocks(p) = {} /\ live' = live \ {p}
               /\ rec' = [rec EXCEPT ![home[p]] = "none"] /\ note' = [note EXCEPT ![p] = "none"]
               /\ UNCHANGED <<up, boot, disk, seen, stale, store, home, base, open, slot, list, proof, news, double, counts>>
Net == up /\ (\/ StartList \/ EndList \/ \E f \in Files : Look(f) \/ ListFile(f)
              \/ \E p \in Pages : \/ OpenWrite(p) \/ Exchange(p) \/ TakeIn(p) \/ Make(p) \/ Wait(p) \/ PageEnds(p)
                                  \/ \E f \in Files : Adopt(p, f))
AtRest == up /\ ~ENABLED Net
Next == Person \/ Block \/ Unblock \/ Types \/ Stop \/ Start \/ Net \/ (AtRest /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Net) /\ WF_vars(Start)
----------------------------------------------------------------------------
NoSecondFile == ~double
WordKept == \A p \in news : (p \in live /\ "person" \in store[p]) \/ \E f \in Files : disk[f].pg = p /\ "person" \in disk[f].w
\* a file that cannot be read has its own notice; so has a second file beside the file of the page
WordArrives == AtRest => \A f \in Files : /\ ~disk[f].ok => seen[f] = "bad"
    /\ disk[f].ok /\ disk[f].pg \in Pages => LET p == disk[f].pg IN p \in live /\ (disk[f].w \subseteq store[p] \/ (home[p] # f /\ disk[home[p]] # Gone))
NoFile(p) == p \in live /\ disk[home[p]] = Gone
Asked(p) == p \notin open /\ store[p] # base[p]   \* the question of FilePages: Holon changed a page whose file is gone
Told == AtRest => \A p \in Pages : NoFile(p) => Asked(p) \/ (note[p] # "none" /\ ~disk[note[p]].ok)
WaitsOnlyFor == AtRest => \A p \in Pages : NoFile(p) /\ ~Asked(p) => \E f \in Files : ~disk[f].ok /\ rec[f] \in {"none", p}
Agrees == AtRest => \A p \in live : Has(home[p], p) => disk[home[p]].w = store[p] /\ p \notin open
Rests == <>[]AtRest
=============================================================================
