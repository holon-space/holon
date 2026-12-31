---------------------------- MODULE CaretAnswer ----------------------------
(***************************************************************************)
(* Where the caret stands when the answer to an Enter or a join comes late *)
(* and the person, an earlier or later answer, or a delete by somebody     *)
(* else has gone first.                                                    *)
(*                                                                         *)
(* Design selects the rule of the answer:                                  *)
(*   "repair"    - it moves the caret if nothing has moved it since the    *)
(*                 send, or if the line of the caret is gone               *)
(*   "always"    - the design before: it always moves the caret            *)
(*   "nogone"    - planted bug: a gone line is not looked at               *)
(*   "joinonly"  - planted bug: only the answer to a join looks at it      *)
(*   "noorder"   - planted bug: the order of sending is not looked at      *)
(*                                                                         *)
(* Left out: a caret in no line or in a row that is no stored line, the    *)
(* offset in the line, navigations (a move like a click), and operations   *)
(* that the store refuses. An operation is committed when it is sent,      *)
(* because only the time of its answer matters here.                       *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS Design, MaxOps, MaxMoves, MaxDeletes

ASSUME Design \in {"repair", "always", "nogone", "joinonly", "noorder"}

First == {1, 2}                  \* the lines at the start
Lines == 1..(2 + MaxOps)

VARIABLES
    there,     \* the lines in the store
    fresh,     \* the id of the next new line
    caret,     \* the line with the caret
    moves,     \* moves by the person
    sent,      \* operations sent
    answered,  \* the newest operation whose answer moved the caret
    held,      \* operations whose answer has not arrived
    asking,    \* answers that found a line gone and have not yet moved the caret
    deletes,   \* deletes by somebody else
    by, at,    \* ghost: who placed the caret, and the newest operation sent then
    jumped, backwards, dead,             \* ghosts of the properties
    leftAlone, tookAlong, olderDropped   \* witnesses

vars == <<there, fresh, caret, moves, sent, answered, held, asking, deletes, by, at,
          jumped, backwards, dead, leftAlone, tookAlong, olderDropped>>
flags == <<jumped, backwards, dead, leftAlone, tookAlong, olderDropped>>

Init ==
    /\ there = First /\ fresh = 3 /\ caret = 1
    /\ moves = 0 /\ sent = 0 /\ answered = 0
    /\ held = {} /\ asking = {} /\ deletes = 0
    /\ by = "person" /\ at = 0
    /\ jumped = FALSE /\ backwards = FALSE /\ dead = FALSE
    /\ leftAlone = FALSE /\ tookAlong = FALSE /\ olderDropped = FALSE

\* The screen may still show a line that a join took away.
Shown == there \cup {op.line : op \in held}

\* Models: crates/holon-frontend/src/reactive.rs:note_placement and
\* crates/holon-frontend/src/reactive.rs:seat_caret_for_navigation.
Move(l) ==
    /\ moves < MaxMoves /\ l \in Shown
    /\ moves' = moves + 1 /\ caret' = l
    /\ by' = "person" /\ at' = sent
    /\ UNCHANGED <<there, fresh, sent, answered, held, asking, deletes, flags>>

Send(kind, target) ==
    /\ sent' = sent + 1
    /\ held' = held \cup {[n |-> sent + 1, moves |-> moves, kind |-> kind,
                           line |-> caret, target |-> target]}
    /\ UNCHANGED <<caret, moves, answered, asking, deletes, by, at, flags>>

\* Models: crates/holon-frontend/src/reactive.rs:focus_at_dispatch
Enter ==
    /\ sent < MaxOps /\ caret \in there
    /\ there' = there \cup {fresh} /\ fresh' = fresh + 1
    /\ Send("split", fresh)

\* Models: crates/holon-frontend/src/reactive.rs:focus_at_dispatch
Join(l) ==
    /\ sent < MaxOps /\ caret \in there /\ l \in there \ {caret}
    /\ there' = there \ {caret} /\ UNCHANGED fresh
    /\ Send("join", l)

\* Modelling choice: an agent, another device or an edit of the file.
OutsideDelete(l) ==
    /\ deletes < MaxDeletes /\ l \in there /\ Cardinality(there) > 1
    /\ deletes' = deletes + 1 /\ there' = there \ {l}
    /\ UNCHANGED <<fresh, caret, moves, sent, answered, held, asking, by, at, flags>>

Superseded(op) ==
    /\ Design # "always"
    /\ op.moves # moves \/ (Design # "noorder" /\ answered > op.n)

LooksAtGone(op) ==
    Design \in {"repair", "noorder"} \/ (Design = "joinonly" /\ op.kind = "join")

Apply(op) ==
    /\ caret' = op.target
    /\ answered' = IF answered > op.n THEN answered ELSE op.n
    /\ by' = "answer" /\ at' = op.n
    /\ jumped' = (jumped \/ (by = "person" /\ at >= op.n /\ caret \in there /\ caret # op.target))
    /\ backwards' = (backwards \/ (by = "answer" /\ at > op.n /\ caret \in there))
    /\ tookAlong' = (tookAlong \/ (caret \notin there /\ by = "person" /\ at >= op.n))
    /\ UNCHANGED <<dead, leftAlone, olderDropped>>

Drop(op) ==
    /\ dead' = (dead \/ (caret \notin there /\ op.target \in there))
    /\ leftAlone' = (leftAlone \/ op.moves # moves)
    /\ olderDropped' = (olderDropped \/ (op.moves = moves /\ answered > op.n))
    /\ UNCHANGED <<caret, answered, by, at, jumped, backwards, tookAlong>>

\* The check under the lock, and after it the question to the store.
Look(op) ==
    IF ~Superseded(op) THEN Apply(op) /\ UNCHANGED asking
    ELSE IF LooksAtGone(op) /\ caret \notin there
         THEN /\ asking' = asking \cup {[op |-> op, gone |-> caret]}
              /\ UNCHANGED <<caret, answered, by, at, flags>>
         ELSE Drop(op) /\ UNCHANGED asking

\* Models: crates/holon-frontend/src/reactive.rs:apply_structural_focus
Answer(op) ==
    /\ op \in held
    /\ held' = held \ {op}
    /\ Look(op)
    /\ UNCHANGED <<there, fresh, moves, sent, deletes>>

\* Models: crates/holon-frontend/src/reactive.rs:apply_structural_focus (the
\* store has said that the line is gone: the check again, with that line).
SeatAfterAsk(a) ==
    /\ a \in asking
    /\ asking' = asking \ {a}
    /\ IF ~Superseded(a.op) \/ caret = a.gone THEN Apply(a.op)
       ELSE IF caret \notin there THEN FALSE  \* asked again: see AskAgain
       ELSE Drop(a.op)
    /\ UNCHANGED <<there, fresh, moves, sent, held, deletes>>

\* Models: crates/holon-frontend/src/reactive.rs:apply_structural_focus (the
\* person went to another line that is gone too).
AskAgain(a) ==
    /\ a \in asking /\ Superseded(a.op) /\ caret # a.gone /\ caret \notin there
    /\ asking' = (asking \ {a}) \cup {[a EXCEPT !.gone = caret]}
    /\ UNCHANGED <<there, fresh, caret, moves, sent, answered, held, deletes, by, at, flags>>

Next ==
    \/ \E l \in Lines : Move(l) \/ Join(l) \/ OutsideDelete(l)
    \/ Enter
    \/ \E op \in held : Answer(op)
    \/ \E a \in asking : SeatAfterAsk(a) \/ AskAgain(a)

Spec == Init /\ [][Next]_vars

\* An answer never takes the person out of a line that they chose after the
\* send and that is still there.
NoJump == ~jumped
\* Enter, Enter ends on the second new line, in whatever order the answers come.
NoStepBack == ~backwards
\* No answer leaves the caret in a line that is gone while it has one to offer.
NoDeadCaret == ~dead

NeverLeftAlone == ~leftAlone
NeverTookAlong == ~tookAlong
NeverOlderDropped == ~olderDropped
=============================================================================
