---------------------------- MODULE FileWaitBack ----------------------------
(***************************************************************************)
(* The lines of a page below a line of another page, and back at the root. *)
(* The write of the other file keeps them until the own file has them, and *)
(* waits for that file. The own file can go meanwhile and come back with   *)
(* the same text: Holon removes it, or a person does. The net knows the    *)
(* own file only by its last look, the job reads the disk.                 *)
(* A line on its own is in FileMove, an edit in a file too.                *)
(***************************************************************************)
EXTENDS Naturals

CONSTANTS MaxMove, MaxStop, MaxFile,
    GoneCounts,  \* a wait for a file that is gone holds "nothing", and not the text of its last sync
    JobTells,    \* the job of the other file gives the net what it read of the own file
    LookWins     \* a look of the net that ended during the job is newer than what the job read

VARIABLES below,  \* the store: the page is a line of the other page
          other,  \* the disk: the other file shows the lines
          own,    \* the disk: the own file is there; it always has the same text
          taken,  \* a person took the own file away
          synced, \* the record of the own file is there; without it and its mark the page is no page
          seen,   \* the last look of the net: the own file is there
          event,  \* "no", "late" or "lost": the message on a change by a person
          wait,   \* in the record of the other file, saved with it: "no", "nothing" or "text"
          due,    \* the pages whose change no write saw yet
          job,    \* the write that runs, with what it read
          looked, \* the net had a look since the job began
          writes, \* of the other file since the last change from outside
          moves, stops, files
vars == <<below, other, own, taken, synced, seen, event, wait, due, job, looked, writes, moves, stops, files>>
Idle == [of |-> "none"]
Most == 3

Init == /\ below = FALSE /\ other = FALSE /\ own = TRUE /\ taken = FALSE /\ synced = TRUE
        /\ seen = TRUE /\ event = "no" /\ wait = "no" /\ due = {} /\ job = Idle /\ looked = FALSE
        /\ writes = 0 /\ moves = 0 /\ stops = 0 /\ files = 0

Held(there, record) == IF ~record \/ (GoneCounts /\ ~there) THEN "nothing" ELSE "text"
\* Models: crates/holon-file-sync/src/net/places.rs:pages_synced
WaitEnds == wait # "no" /\ wait # Held(seen, synced)

\* Modelling choice: the person moves the page down, or back to the root
Move == /\ moves < MaxMove /\ moves' = moves + 1 /\ below' = ~below /\ due' = {"own", "other"}
        /\ writes' = 0
        /\ UNCHANGED <<other, own, taken, synced, seen, event, wait, job, looked, stops, files>>
\* Modelling choice: a person takes the own file away, or brings it back with the same text
PersonFile == /\ files < MaxFile /\ files' = files + 1 /\ (own \/ taken)
              /\ own' = ~own /\ taken' = own /\ event' = "late" /\ writes' = 0
              /\ UNCHANGED <<below, other, synced, seen, wait, due, job, looked, moves, stops>>
\* Modelling choice: messages of the disk are lost, and the net knows that it must list
Lose == /\ event = "late" /\ event' = "lost"
        /\ UNCHANGED <<below, other, own, taken, synced, seen, wait, due, job, looked, writes, moves, stops, files>>
\* Models: crates/holon-file-sync/src/net/ends.rs:disk_seen
\* Modelling choice: by the late message, or by the listing after a lost one
Look == /\ event # "no" /\ event' = "no" /\ seen' = own /\ looked' = (job # Idle)
        /\ due' = due \cup {"own"}
        /\ UNCHANGED <<below, other, own, taken, synced, wait, job, writes, moves, stops, files>>
\* Models: crates/holon-file-sync/src/net/def.rs:write_out
StartOther == /\ job = Idle /\ ("other" \in due \/ WaitEnds) /\ due' = due \ {"other"}
              /\ job' = [of |-> "other", below |-> below, own |-> own, synced |-> synced]
              /\ looked' = FALSE
              /\ UNCHANGED <<below, other, own, taken, synced, seen, event, wait, writes, moves, stops, files>>
\* The own file goes only after the other one has the lines.
\* Modelling choice: a file that a person took away is not written again
StartOwn == /\ job = Idle /\ "own" \in due /\ synced /\ ~taken /\ (below => other) /\ due' = due \ {"own"}
            /\ job' = [of |-> "own", below |-> below] /\ looked' = FALSE
            /\ UNCHANGED <<below, other, own, taken, synced, seen, event, wait, writes, moves, stops, files>>
\* Models: crates/holon-file-sync/src/decide/write.rs:leaves
\* The own file is read again before the write; when it changed, the job is planned anew.
WriteOther ==
    /\ job.of = "other"
    /\ IF job.own # own
       THEN /\ job' = Idle /\ due' = due \cup {"other"} /\ UNCHANGED <<other, writes>>
       ELSE LET stays == other /\ ~job.below /\ ~(job.own /\ job.synced)
            IN /\ other' = (job.below \/ stays)
               /\ job' = [of |-> "written", own |-> job.own,
                          \* without a record the page has no file, and the lines stay for good
                          wait |-> IF stays /\ job.synced THEN Held(job.own, job.synced) ELSE "no"]
               /\ writes' = IF writes > Most THEN writes ELSE writes + 1
               /\ UNCHANGED due
    /\ UNCHANGED <<below, own, taken, synced, seen, event, wait, looked, moves, stops, files>>
\* Models: crates/holon-file-sync/src/net/ends.rs:job_saw
EndOther == /\ job.of = "written" /\ job' = Idle /\ wait' = job.wait
            /\ LET tells == JobTells /\ ~(LookWins /\ looked)
               IN /\ seen' = IF tells THEN job.own ELSE seen
                  /\ due' = IF seen' # seen THEN due \cup {"own"} ELSE due
            /\ UNCHANGED <<below, other, own, taken, synced, event, looked, writes, moves, stops, files>>
\* Modelling choice: the change of the own file, its record and the look are one step
EndOwn == /\ job.of = "own" /\ job' = Idle /\ own' = (~taken /\ ~job.below) /\ seen' = own'
          /\ UNCHANGED <<below, other, taken, synced, event, wait, due, looked, writes, moves, stops, files>>
\* Models: crates/holon-file-sync/src/net/ends.rs:record_goes
RecordGoes == /\ job = Idle /\ below /\ ~own /\ ~seen /\ synced /\ synced' = FALSE
              /\ UNCHANGED <<below, other, own, taken, seen, event, wait, due, job, looked, writes, moves, stops, files>>
\* Modelling choice: a start looks at each file and compares each page that has one
Stop == /\ stops < MaxStop /\ stops' = stops + 1 /\ job' = Idle /\ due' = {"own", "other"}
        /\ seen' = own /\ event' = "no" /\ writes' = 0
        /\ UNCHANGED <<below, other, own, taken, synced, wait, looked, moves, files>>

Net == Look \/ StartOther \/ StartOwn \/ WriteOther \/ EndOther \/ EndOwn
AtRest == ~ENABLED Net
Next == Move \/ PersonFile \/ Lose \/ Stop \/ RecordGoes \/ Net \/ (AtRest /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Net)
----------------------------------------------------------------------------
LinesShown == other \/ own \/ taken
OneCopy == AtRest /\ ~below /\ synced /\ ~taken => own /\ ~other
SeesTheDisk == AtRest => seen = own
FewWrites == writes <= Most
Rests == <>[]AtRest
=============================================================================
