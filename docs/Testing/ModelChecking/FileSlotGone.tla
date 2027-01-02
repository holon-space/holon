---------------------------- MODULE FileSlotGone ----------------------------
(***************************************************************************)
(* The end of one old file: the file was the page, Holon replaced it, and  *)
(* programs that opened it before can still write into it. Holon asks who  *)
(* has it open for writing, looks at its text, and takes it away.          *)
(* The question is one pass over the programs, one after the other. While  *)
(* it runs a program can write, close, end, or start a child that has the  *)
(* same file open. One answer can serve several old files, so it can be    *)
(* older than the moment at which this file came off.                      *)
(* Left out: a program that opens the old file by its name, which only     *)
(* Holon knows; a file mapped into memory after its handle was closed; a   *)
(* handle that goes to a program that runs already.                        *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets
CONSTANTS
    Progs,        \* places for programs; a place is used once
    MaxWrites, MaxCrash, MaxNoAnswer,
    AskFirst,     \* the question is asked before the last look, not after it
    AskAfterOff,  \* only a question that began after the file came off counts
    ListAgain,    \* the pass ends when no program is there that it did not ask
    NoAnswerStays,\* a file stays while nobody can say who has it open
    OnlyWriters,  \* a program that only reads does not hold the file
    AsksAgain     \* after a pass without an answer Holon asks again
VARIABLES place,  \* "page", "old", "gone"
          run,    \* each program: "new", "runs", "ended"
          has,    \* how it has the file open: "no", "read", "write"
          text, taken,     \* the number of writes in the file, and in the store
          ask, asked, late, answer, \* the pass: runs or not, the programs that it asked or will not ask; began after the file came off; its result
          looked,          \* the last look found the text that is in the store
          nw, nc, na
cnt  == <<nw, nc, na>>
file == <<place, text, taken>>
pass == <<ask, asked, late, answer>>
vars == <<file, run, has, pass, looked, cnt>>
Init ==
    /\ place = "page" /\ text = 0 /\ taken = 0 /\ nw = 0 /\ nc = 0 /\ na = 0
    /\ \E p \in Progs : run = [q \in Progs |-> IF q = p THEN "runs" ELSE "new"]
    /\ has = [p \in Progs |-> "no"]
    /\ ask = FALSE /\ asked = {} /\ late = FALSE /\ answer = "none" /\ looked = FALSE

(* ---- The programs. Modelling choice: no code of Holon ---- *)
Open(p, how) == /\ place = "page" /\ run[p] = "runs" /\ has[p] = "no"
                /\ has' = [has EXCEPT ![p] = how] /\ UNCHANGED <<file, run, pass, looked, cnt>>
Write(p) == /\ has[p] = "write" /\ nw < MaxWrites /\ nw' = nw + 1 /\ text' = text + 1
            /\ UNCHANGED <<place, taken, run, has, pass, looked, nc, na>>
Child(p, q) == /\ run[p] = "runs" /\ run[q] = "new"
               /\ run' = [run EXCEPT ![q] = "runs"] /\ has' = [has EXCEPT ![q] = has[p]]
               /\ UNCHANGED <<file, pass, looked, cnt>>
Close(p) == /\ has[p] # "no" /\ has' = [has EXCEPT ![p] = "no"] /\ UNCHANGED <<file, run, pass, looked, cnt>>
\* Modelling choice: also a kill
Ends(p) == /\ run[p] = "runs" /\ run' = [run EXCEPT ![p] = "ended"] /\ has' = [has EXCEPT ![p] = "no"]
           /\ UNCHANGED <<file, pass, looked, cnt>>

(* ---- Holon ---- *)
\* Models: crates/holon-file-sync-ports/src/disk.rs:change
ComesOff == /\ place = "page" /\ place' = "old" /\ UNCHANGED <<text, taken, run, has, pass, looked, cnt>>
\* Models: crates/holon-file-sync/src/net/ends.rs:slot_now
TakeIn == /\ place = "old" /\ taken # text /\ taken' = text /\ answer' = "none" /\ looked' = FALSE
          /\ UNCHANGED <<place, text, run, has, ask, asked, late, cnt>>
\* Models: crates/holon-file-sync-ports/src/disk.rs:remove_slot
Ask == /\ ~ask /\ answer = "none" /\ place # "gone" /\ (AskFirst \/ looked)
       /\ ask' = TRUE /\ late' = (place = "old" \/ ~AskAfterOff)
       /\ asked' = (IF ListAgain THEN {} ELSE {p \in Progs : run[p] # "runs"})
       /\ UNCHANGED <<file, run, has, answer, looked, cnt>>
Holds(p) == has[p] = "write" \/ (~OnlyWriters /\ has[p] = "read")
AskOne(p) == /\ ask /\ p \notin asked /\ run[p] = "runs"
             /\ IF Holds(p) THEN ask' = FALSE /\ asked' = {} /\ answer' = "held"
                ELSE asked' = asked \cup {p} /\ UNCHANGED <<ask, answer>>
             /\ UNCHANGED <<file, run, has, late, looked, cnt>>
AskDone == /\ ask /\ \A p \in Progs \ asked : run[p] # "runs"
           /\ ask' = FALSE /\ asked' = {} /\ answer' = "free" /\ UNCHANGED <<file, run, has, late, looked, cnt>>
NoAnswer == /\ ask /\ na < MaxNoAnswer /\ na' = na + 1 /\ ask' = FALSE /\ asked' = {}
            /\ answer' = (IF NoAnswerStays THEN "unknown" ELSE "free")
            /\ UNCHANGED <<file, run, has, late, looked, nw, nc>>
Later == /\ answer = "held" \/ (answer = "unknown" /\ AsksAgain) \/ (answer = "free" /\ ~late)
         /\ answer' = "none" /\ looked' = FALSE /\ UNCHANGED <<file, run, has, ask, asked, late, cnt>>
Look == /\ place = "old" /\ ~looked /\ text = taken /\ (AskFirst => answer = "free" /\ late)
        /\ looked' = TRUE /\ UNCHANGED <<file, run, has, pass, cnt>>
Remove == /\ place = "old" /\ looked /\ answer = "free" /\ late /\ place' = "gone"
          /\ UNCHANGED <<text, taken, run, has, pass, looked, cnt>>
\* Modelling choice: the process ends between two steps, and the next one knows nothing of the pass
Crash == /\ nc < MaxCrash /\ nc' = nc + 1 /\ ask' = FALSE /\ asked' = {} /\ answer' = "none" /\ late' = FALSE /\ looked' = FALSE
         /\ UNCHANGED <<file, run, has, nw, na>>
\* The one state in which nothing is left to do
AllDone == place = "gone" /\ (\A p \in Progs : run[p] # "runs") /\ UNCHANGED vars
HolonSteps == TakeIn \/ Ask \/ (\E p \in Progs : AskOne(p)) \/ AskDone \/ Later \/ Look \/ Remove
Next == \/ HolonSteps \/ ComesOff \/ NoAnswer \/ Crash \/ AllDone
        \/ \E p \in Progs : Open(p, "read") \/ Open(p, "write") \/ Write(p) \/ Close(p) \/ Ends(p) \/ \E q \in Progs : Child(p, q)
Spec == Init /\ [][Next]_vars /\ WF_vars(HolonSteps) /\ WF_vars(ComesOff)

(* The old file goes with no text that Holon lacks, and nobody can write into it any more *)
NoLoss == place = "gone" => text = taken /\ \A p \in Progs : has[p] # "write"
(* Something can always happen, except when all is done *)
NoStandstill == ENABLED Next
(* A file that nobody can write goes, also when a program reads it for ever *)
FreeGoes == <>[](\A p \in Progs : has[p] # "write") => <>(place = "gone")
=============================================================================
