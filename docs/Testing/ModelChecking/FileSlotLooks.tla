--------------------------- MODULE FileSlotLooks ---------------------------
(***************************************************************************)
(* FileSlotTime with looks that can fail. Holon does not                   *)
(* know that the other slot has news: it has to look, and the look can     *)
(* find nothing, or fail, or pass its time limit (the same here). LookAll  *)
(* of FileSlotTime is off: it knows more than Holon.                       *)
(***************************************************************************)
EXTENDS FileSlotTime
CONSTANTS CanFail,   \* a look at the other slot can fail, each time
          LookOther, \* a slot with news goes in only after a look at the other slot that started after this news was seen
          Again      \* ... and a new save into the slot asks for a new look at the other one
VARIABLES checked,   \* for each slot: the look at the other slot ended since the news of this one was seen
          failed     \* ghost: a look failed
varsL == <<varsT, checked, failed>>
InitL == InitT /\ checked = [k \in Slots |-> FALSE] /\ failed = FALSE
Ready(k) == LookOther => checked[k] \/ \A j \in Slots \ {k} : ~slotThere[j]
MoveL == /\ Move /\ \A k \in Slots : TakeSlot(k) => Ready(k)
         /\ checked' = [k \in Slots |-> found'[k] # 0 /\ checked[k] /\ (Again => slot'[k] = slot[k])]
         /\ UNCHANGED failed
Asked(j) == LookOther /\ slotThere[j] /\ phase = "none" /\ \E k \in Slots \ {j} : In(k) /\ ~checked[k]
Ended(j) == checked' = [k \in Slots |-> checked[k] \/ (LookOther /\ k # j /\ In(k))]
News(j) == MayTakeSlot(j) /\ ~In(j)
LookL(j) == /\ IF News(j) THEN Look(j) ELSE Asked(j) /\ UNCHANGED varsT
            /\ Ended(j) /\ UNCHANGED failed
FailL(j) == CanFail /\ Asked(j) /\ Ended(j) /\ failed' = TRUE /\ UNCHANGED varsT
NextL == MoveL \/ \E j \in Slots : LookL(j) \/ FailL(j)
(* Each change by a person makes a new text: no line is deleted *)
SpecNew == InitL /\ [][NextL /\ next' = 3 + nh' + nf']_varsL
(* As LastSaveWins, as long as no look failed *)
LastSaveWinsL == [][nc = 0 /\ ~stale /\ ~failed => \A k \in Slots : TakeSlot(k) =>
    \A b \in Blocks : store'[b] # store[b] => store[b] \notin later[k]]_varsL
=============================================================================
