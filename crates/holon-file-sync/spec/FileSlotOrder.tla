--------------------------- MODULE FileSlotOrder ---------------------------
(***************************************************************************)
(* The order of two saves by other programs: one in a slot, and after it   *)
(* one in the page. No text is lost without these rules, but the older     *)
(* text can take the place of the newer one, which then is only a copy.    *)
(***************************************************************************)
EXTENDS FileSlot
CONSTANT OldestFirst  \* of two slots with a new text, the one that was saved first is taken in first
VARIABLE later        \* for each slot: the new texts that a program saved into the page after the last save into this slot
varsO == <<vars, later>>
InitO == Init /\ later = [k \in Slots |-> {}]
SavedInPage == Vals(page') \ (Vals(page) \cup Vals(rec.base) \cup Vals(rec.new))
(* Each step of Holon that changes the page changes the phase too *)
NextO ==
    /\ Next
    /\ OldestFirst => \A k, j \in Slots : (k # j /\ ~Decided(j) /\ TakeSlot(k)) => Vals(slot[k]) \cap later[j] = {}
    /\ later' = [k \in Slots |-> IF ~slotThere'[k] \/ slot'[k] # slot[k] THEN {}
                                 ELSE IF page' # page /\ phase' = phase THEN later[k] \cup SavedInPage ELSE later[k]]
SpecO == InitO /\ [][NextO]_varsO
(* The same two exceptions as in NoComeBack *)
LastSaveWins == [][nc = 0 /\ ~stale => \A k \in Slots : TakeSlot(k) =>
    \A b \in Blocks : store'[b] # store[b] => store[b] \notin later[k]]_varsO
=============================================================================
