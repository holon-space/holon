---------------------------- MODULE FileMoveSeen ----------------------------
(* FileMove with one forced order: a file is refused, Holon moves a line of it to the other page, and the person *)
(* corrects the file and changes this line in the same save. `at` counts how far a history came in this order *)
EXTENDS FileMove
CONSTANT Changes    \* Holon changes the words of the line too, after the move
VARIABLE at
varsSeen == <<vars, at>>
Moved == \E b \in Blocks : /\ store[b] # Gone /\ bad[store[b].home] /\ rec[store[b].home][b].val # 0 /\ stamp[store[b].home][b] = 1
                           /\ store'[b].val = store[b].val /\ store'[b].home = Other(store[b].home)
Words == \E b \in Blocks : store'[b].home = store[b].home /\ store'[b].val = next
Fixed == \E f \in Files, b \in Blocks : bad[f] /\ ~bad'[f] /\ store[b].home = Other(f) /\ file'[f][b] = next /\ file[f][b] # 0
NextSeen == /\ Next
            /\ at' = CASE at = 0 /\ nb' = 1 -> 1
                       [] at = 1 /\ nh' = nh + 1 /\ Moved -> IF Changes THEN 2 ELSE 3
                       [] at = 2 /\ nh' = nh + 1 /\ Words -> 3
                       [] at = 3 /\ nf' = nf + 1 /\ Fixed -> 4
                       [] OTHER -> at
SpecSeen == Init /\ at = 0 /\ [][NextSeen]_varsSeen
LostInOrder == at = 4 => NoLoss
=============================================================================
