---------------------------- MODULE FileSlotTime ----------------------------
(***************************************************************************)
(* Two slots of one page with news. Holon does not see a save into a slot, *)
(* it finds it by a look, and each slot has its own looks. So the order of *)
(* the looks is not the order of the saves. OldestFirst of                 *)
(* FileSlotOrder is off here: it knows the true order.                     *)
(***************************************************************************)
EXTENDS FileSlotWins
CONSTANTS Order,     \* which of two slots with found news goes first: "none", "look" (found first), "stamp" (older time stamp of the file)
          LookAll    \* before the take-in of a slot Holon looks at the other slot too
VARIABLES found,     \* for each slot: 0 = no look found news, 1 = found first, 2 = found after the other one
          stamp      \* the time stamps of the page and of the slots, as ranks: only their order counts
varsT == <<varsW, found, stamp>>
Files == {"page"} \cup Slots
Now == Cardinality(Files)
InitT == InitW /\ found = [k \in Slots |-> 0] /\ stamp = [f \in Files |-> 0]
In(k) == found[k] # 0
Look(k) == MayTakeSlot(k) /\ ~In(k) /\ found' = [found EXCEPT ![k] = IF \E j \in Slots : In(j) THEN 2 ELSE 1] /\ UNCHANGED <<varsW, stamp>>
\* Models: crates/holon-file-sync/src/run.rs:newer_than_other_slot
First(k) == \A j \in Slots \ {k} : MayTakeSlot(j) =>
    /\ LookAll => In(j)
    /\ In(j) => CASE Order = "look" -> found[k] < found[j] [] Order = "stamp" -> stamp[k] <= stamp[j] [] OTHER -> TRUE
(* A file that comes off keeps its stamp *)
Raw == [f \in Files |-> IF f = "page" THEN IF page' # page THEN Now ELSE stamp[f]
                        ELSE IF ~slotThere'[f] THEN 0 ELSE IF ~slotThere[f] THEN stamp["page"]
                        ELSE IF slot'[f] # slot[f] THEN Now ELSE stamp[f]]
Move == /\ NextW /\ \A k \in Slots : TakeSlot(k) => In(k) /\ First(k)
        /\ stamp' = [f \in Files |-> Cardinality({Raw[g] : g \in {h \in Files : Raw[h] < Raw[f]}})]
        /\ LET news(k) == In(k) /\ slotThere'[k] /\ slot'[k] # rec'.mark[k].seen IN
           found' = [k \in Slots |-> IF ~news(k) THEN 0 ELSE IF \E j \in Slots \ {k} : news(j) THEN found[k] ELSE 1]
NextT == Move \/ \E k \in Slots : Look(k)
SpecT == InitT /\ [][NextT]_varsT
=============================================================================
