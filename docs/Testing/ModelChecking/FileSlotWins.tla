---------------------------- MODULE FileSlotWins ----------------------------
(***************************************************************************)
(* Which text stands when a line changed on two sides. In FileSlot the     *)
(* text of the file always stands. Here a text of Holon stands, and only a *)
(* store value that a slot brought gives way to a later save. The configs  *)
(* put TakenNow and CopiesNow in the place of Taken and Copies.            *)
(***************************************************************************)
EXTENDS FileSlotOrder
CONSTANTS StoreStands, \* both sides changed a line: the text of the store stands, the text of the file goes to a copy
          FromSlot,    \* a store value that a slot brought is no change of Holon
          Exact,       \* only a text that the take-in of a slot changed; without it each text in `old` of a slot that was taken in
          MovedOnly    \* only the `old` text of a slot that a take-in moved tells about such a value
VARIABLES moved, brought   \* brought: for each slot, the texts that its take-in put into the store
varsW == <<varsO, moved, brought>>
InitW == InitO /\ moved = [k \in Slots |-> FALSE] /\ brought = [k \in Slots |-> {}]
NextW == /\ NextO
         /\ moved' = [k \in Slots |-> rec'.mark[k] # NoMark /\ (moved[k] \/ TakeSlot(k))]
         /\ brought' = [k \in Slots |-> IF rec'.mark[k] = NoMark THEN {}
                                       ELSE brought[k] \cup (IF TakeSlot(k) THEN Vals(R(store')) \ Vals(R(store)) ELSE {})]
SpecW == InitW /\ [][NextW]_varsW

Brought(b) == FromSlot /\ \E k \in Slots : (moved[k] \/ ~MovedOnly) /\ (Exact => store[b] \in brought[k]) /\ store[b] \in rec.mark[k].old[b]
Conflict(c, o, i, b) == /\ StoreStands /\ store[b] # 0 /\ o[b] # {} /\ store[b] \notin o[b] /\ ~Brought(b)
                        /\ New(c, o, i, b) # {} /\ store[b] \notin c[b]
TakenNow(c, o, i, keeps) == [b \in Blocks |->
    IF Conflict(c, o, i, b) THEN store[b]
    ELSE IF New(c, o, i, b) # {}
    THEN IF Stays(c, o, i, b) THEN store[b] ELSE Max(New(c, o, i, b))
    ELSE IF c[b] = {} /\ o[b] # {} /\ {store[b]} = o[b] /\ ~keeps THEN 0 ELSE store[b]]
CopiesNow(c, o, i, copies) == UNION {
    LET n == New(c, o, i, b) IN
    IF n = {} THEN {}
    ELSE IF Conflict(c, o, i, b) \/ Stays(c, o, i, b) THEN n
    ELSE (n \ {Max(n)}) \cup (IF copies \/ {store[b]} # o[b] THEN {store[b]} \ ({0} \cup n) ELSE {})
    : b \in Blocks}

(* The store has the text of slot k. A text of the same line that was saved after it takes its place, when it is taken in *)
Takes(c, b, k) == store[b] \in rec.mark[k].seen[b] /\ moved[k] /\ Decided(k)
                  /\ Cardinality(c[b]) = 1 /\ c[b] \subseteq later[k] => store'[b] \in c[b]
LaterStands == [][nc = 0 /\ ~stale => \A b \in Blocks, k \in Slots :
    /\ Read => Takes(page, b, k)
    /\ \A j \in Slots \ {k} : TakeSlot(j) => Takes(slot[j], b, k)]_varsW
(* A text of Holon that the file never had as its base gives way to no text of a slot. A line without a base is left out: *)
(* there the text of the file stands, and the text of Holon goes to a copy *)
HolonStands == [][\A b \in Blocks, k \in Slots : TakeSlot(k) /\ store[b] \in typed /\ rec.mark[k].old[b] # {}
        /\ store[b] \notin rec.mark[k].old[b]
    => store'[b] = store[b]]_varsW
=============================================================================
