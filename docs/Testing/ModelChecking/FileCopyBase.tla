---------------------------- MODULE FileCopyBase ----------------------------
(***************************************************************************)
(* Which text a pasted line started from (beside FileMove).                *)
(* A line x and a line y below it. Their page is A. The person copies them *)
(* out of A, pastes them into B, and cuts the original; or Holon moves it. *)
(* Between the copy and the move Holon changes, adds and writes lines. The *)
(* base for the pasted text comes from what A showed: its present base and *)
(* the texts `old` of its slot rows. 0 = the line is not there.            *)
(* Assumed: Holon reads a page before it writes it; no crash; the copy     *)
(* does not become a line of its own (FileMove has both).                  *)
(***************************************************************************)
EXTENDS Naturals, Sequences, FiniteSets
CONSTANTS MaxHolon, MaxFile,
    UndoInHolon, \* the person can bring back an earlier text in Holon
    MaxForget,   \* how many slot rows can end their 10 minutes before the paste is read
    Olds,        \* the texts `old` of the slot rows are candidates, not only the present base
    Equal,       \* a candidate that equals the pasted text is the base: the store stands
    OldNote,     \* ... and there is a notice when only an older one is equal
    Oldest,      \* no candidate is equal: the oldest one is the base; without it the newest one
    Each,        \* a changed copy stands alone, and a line taken out goes, only when the store has the text of EACH candidate
    AddedStays,  \* a line that the oldest text does not have was added by Holon: no cut deletes it. With Each: a line that ANY candidate text does not have
    Below        \* the line y is there at the start
VARIABLES store, home, fa, ra, fb, moved, \* the line in Holon; the page A and its record; the page B; B has the line for good
          olds,                           \* `old` of the slot rows of A, the oldest first
          clip, from,                     \* the copied text; ghost: the text of A that the pasted lines started from
          back,                           \* ghost: lines that Holon brought back after the person had copied the text
          next, kept, notes, nh, nf, ng, had
vars == <<store, home, fa, ra, fb, moved, olds, clip, from, back, next, kept, notes, nh, nf, ng, had>>
L == {"x", "y"}
T(x, y) == [l \in L |-> IF l = "x" THEN x ELSE y]
Empty == T(0, 0)
Init == /\ store = T(1, IF Below THEN 2 ELSE 0) /\ home = "A" /\ fa = store /\ ra = store /\ fb = Empty /\ moved = FALSE /\ olds = <<>> /\ clip = Empty /\ from = Empty /\ back = {}
        /\ next = 3 /\ kept = {} /\ notes = {} /\ nh = 0 /\ nf = 0 /\ ng = 0 /\ had = [l \in L |-> {}]
person == <<clip, from, nf>>
(* ---- The person ---- *)
Holon == /\ nh < MaxHolon /\ nh' = nh + 1 /\ UNCHANGED <<fa, ra, fb, moved, olds, kept, notes, ng, person>>
         /\ \/ \E l \in L, v \in {0, next} \cup (IF UndoInHolon THEN UNION {had[k] : k \in L} ELSE {}) :
                 /\ v # store[l] /\ (l = "x" => v # 0) /\ (v \in {0, next} \/ v \in had[l]) /\ store' = [store EXCEPT ![l] = v] /\ UNCHANGED home
                 /\ next' = (IF v = next THEN next + 1 ELSE next) /\ had' = [had EXCEPT ![l] = @ \cup ({store[l]} \ {0})]
                 /\ back' = (IF store[l] = 0 /\ v \in had[l] /\ clip # Empty THEN back \cup {l} ELSE back)
            \/ home = "A" /\ home' = "B" /\ UNCHANGED <<store, next, had, back>>
Copy == /\ nf < MaxFile /\ fb = Empty /\ fa # Empty /\ (clip # fa \/ back # {}) /\ clip' = fa /\ back' = {} /\ UNCHANGED <<store, home, fa, ra, fb, moved, olds, from, next, kept, notes, nh, nf, ng, had>>
(* The person can change the pasted text, or take the line below out, before the save and after it *)
Pastes == {[t |-> clip, n |-> next], [t |-> T(next, clip["y"]), n |-> next + 1]}
          \cup {[t |-> T(v, clip["y"]), n |-> next] : v \in had["x"]}   \* back to an old text on purpose
          \cup (IF clip["y"] # 0 THEN {[t |-> T(clip["x"], 0), n |-> next], [t |-> T(clip["x"], next), n |-> next + 1]} ELSE {})
Paste == /\ nf < MaxFile /\ nf' = nf + 1 /\ fb = Empty /\ clip # Empty /\ \E p \in Pastes : fb' = p.t /\ next' = p.n
         /\ from' = clip /\ UNCHANGED <<store, home, fa, ra, moved, olds, clip, kept, notes, nh, ng, had, back>>
Later == /\ nf < MaxFile /\ nf' = nf + 1 /\ fb # Empty /\ ~moved /\ \E l \in L : fb[l] # 0 /\ fb' = [fb EXCEPT ![l] = next]
         /\ next' = next + 1 /\ UNCHANGED <<store, home, fa, ra, moved, olds, clip, from, kept, notes, nh, ng, had, back>>
Cut == /\ fa # Empty /\ fb # Empty /\ fa' = Empty /\ UNCHANGED <<store, home, ra, fb, moved, olds, clip, from, next, kept, notes, nh, nf, ng, had, back>>
(* A slot row ends after 10 minutes *)
Forget == /\ ng < MaxForget /\ olds # <<>> /\ ng' = ng + 1 /\ olds' = Tail(olds)
          /\ UNCHANGED <<store, home, fa, ra, fb, moved, clip, from, next, kept, notes, nh, nf, had, back>>
(* ---- Holon ---- *)
\* Models: crates/holon-file-sync/src/decide.rs:base_now
\*   crates/holon-file-sync/src/decide/take.rs:slot_old
Texts == IF Olds THEN Append(olds, ra) ELSE <<ra>>
Have(l) == {i \in 1..Len(Texts) : Texts[i][l] # 0}
Low(S) == CHOOSE i \in S : \A j \in S : i <= j
High(S) == CHOOSE i \in S : \A j \in S : j <= i
EachHas(l) == \A i \in Have(l) : Texts[i][l] = store[l]
M(to, keep, note) == [to |-> to, keep |-> keep, note |-> note]
\* Models: crates/holon-file-sync/src/lines.rs:meaning
Meaning(l) == LET t == fb[l]  s == store[l]  b == IF Have(l) = {} THEN 0 ELSE Texts[IF Oldest THEN Low(Have(l)) ELSE High(Have(l))][l] IN
    CASE t = s -> M(s, {}, FALSE)
      [] t = 0 -> IF AddedStays /\ (Texts[1][l] = 0 \/ (Each /\ Have(l) # 1..Len(Texts))) THEN M(s, {}, FALSE)
                  ELSE IF s = b /\ (Each => EachHas(l)) THEN M(0, {}, FALSE) ELSE M(s, {}, FALSE)
      [] Equal /\ t = ra[l] -> M(s, {}, FALSE)
      [] Equal /\ \E i \in Have(l) : Texts[i][l] = t -> M(s, {}, OldNote)
      [] t = b -> M(s, {}, FALSE)
      [] Have(l) = {} -> M(t, {s} \ {0}, FALSE)
      [] s = 0 \/ (s = b /\ (Each => EachHas(l))) -> M(t, {}, FALSE)
      [] OTHER -> M(s, {t}, FALSE)
CutSeen == home = "A" /\ fa = Empty
MayTake == ~moved /\ fb # Empty /\ (home = "B" \/ CutSeen)
Take == /\ MayTake
        /\ store' = [l \in L |-> Meaning(l).to] /\ kept' = kept \cup UNION {Meaning(l).keep : l \in L}
        /\ notes' = notes \cup {l \in L : Meaning(l).note}
        /\ home' = "B" /\ moved' = TRUE /\ UNCHANGED <<fa, ra, fb, olds, next, nh, ng, had, back, person>>
OwedA == IF home = "A" THEN store ELSE Empty
WriteA == /\ fa = ra /\ fa # OwedA /\ fa # Empty /\ (home = "B" => moved)
          /\ olds' = Append(olds, fa) /\ fa' = OwedA /\ ra' = OwedA
          /\ UNCHANGED <<store, home, fb, moved, next, kept, notes, nh, ng, had, back, person>>
WriteB == /\ moved /\ fb # store /\ fb' = store /\ UNCHANGED <<store, home, fa, ra, moved, olds, next, kept, notes, nh, ng, had, back, person>>
Next == Holon \/ Copy \/ Paste \/ Later \/ Cut \/ Forget \/ Take \/ WriteA \/ WriteB \/ UNCHANGED vars
Spec == Init /\ [][Next]_vars /\ WF_vars(Take \/ WriteA \/ WriteB)
(* No text of Holon that the pasted text did not start from goes without a notice or a kept copy, and none is deleted *)
HolonKept == [][Take => \A l \in L : store[l] \notin {0, from[l], store'[l]} => store[l] \in kept' \/ l \in notes']_vars
(* No text that the person typed into B goes without a notice or a kept copy. A text that A shows now is no such text: *)
(* an unchanged copy looks the same *)
PastedKept == [][Take => \A l \in L : fb[l] \notin {0, from[l], ra[l], store'[l]} => fb[l] \in kept' \/ l \in notes']_vars
(* A line that the person took out of the pasted text goes, except when Holon changed it or added it a short time ago, *)
(* or brought it back after the person had copied the text *)
Gone(l) == fb[l] = 0 /\ from[l] # 0 /\ store[l] = from[l] /\ \A i \in 1..Len(olds) : olds[i][l] = from[l]
TakenOut == [][Take => \A l \in L : Gone(l) /\ l \notin back => store'[l] = 0]_vars
(* Only one side changed the line since the copy: no notice and no kept copy; and the change stands *)
Silent == [][Take => \A l \in L : (from[l] # 0 /\ fb[l] # 0 /\ had[l] = {}) => store'[l] = fb[l] /\ l \notin notes' /\ fb[l] \notin kept' /\ store[l] \notin kept']_vars
OneSide == [][Take => \A l \in L : fb[l] = from[l] /\ from[l] # 0 => store'[l] = store[l] /\ fb[l] \notin kept']_vars
(* An unchanged paste of the text that A shows at the end gives no notice *)
NoNeedlessNote == [][Take => \A l \in L : l \in notes' => fb[l] # ra[l]]_vars
=============================================================================
