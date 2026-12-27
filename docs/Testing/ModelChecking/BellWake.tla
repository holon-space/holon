------------------------------- MODULE BellWake -------------------------------
(***************************************************************************)
(* The redraw of open pages (contract of holon-work#2621). A commit goes   *)
(* into one bounded channel. One shared listener compares each change with *)
(* what the last drawing of each watch has read (its note) and wakes the   *)
(* watch on a hit. A drawing reads "main" and, when main is 1, also "dep", *)
(* so what it reads depends on what it has read. No drawing reads "text".  *)
(* Liveness is checked with one watch; the run with two watches checks     *)
(* safety only, without a "text" write and without an ending listener.     *)
(*                                                                         *)
(* Design selects:                                                         *)
(*   "held"      - a change that comes during a drawing is kept and        *)
(*                 compared with the note of that drawing at its end       *)
(*   "noteafter" - it is compared with the note of the drawing before      *)
(*   "lostwake"  - a wake that comes during a drawing is dropped           *)
(*   "abort"     - a wake ends the running drawing and starts a new one    *)
(*   "silentfull"- a full channel drops the change without a word          *)
(*   "silentend" - the listener ends without a word                        *)
(*   "wakefirst" - the pages draw anew before the new listener stands      *)
(*   "unapplied" - a change that wakes nothing never counts as applied     *)
(***************************************************************************)
EXTENDS Naturals, Sequences

CONSTANTS Watches, Cap, Writes, Design,
          Ends    \* the listener may end, again and again

ASSUME /\ Cap \in Nat \ {0} /\ Ends \in BOOLEAN
       /\ Writes \subseteq {"main", "dep", "text"}
       /\ Design \in {"held", "noteafter", "lostwake", "abort", "silentfull",
                      "silentend", "wakefirst", "unapplied"}

VARIABLES
    db,        \* the values of "main" and "dep"
    writer,    \* "on", or "off" for good; while "on" it may write for ever
    chan,      \* place Changes: commits that the listener has not read
    lag,       \* the channel was full, a change is missing in it
    listener,  \* "up", "down", or "woken" (only "wakefirst")
    phase,     \* of each watch: "new", "idle", "main", "dep", "end", "closed"
    note,      \* place Notes: what the last finished drawing has read
    held,      \* what was changed since the running drawing began
    wake,      \* place Wakes: at most one for each watch
    got,       \* what the running drawing has read so far
    drawn,     \* what is on the screen
    mark,      \* one commit is followed on its way: not yet chosen, or chosen
    way,       \* where the followed commit is, for each watch
    forced     \* a full channel or an ended listener has made all pages draw

vars == <<db, writer, chan, lag, listener, phase, note, held, wake, got, drawn,
          mark, way, forced>>

None == 2
Fresh == <<db["main"], IF db["main"] = 1 THEN db["dep"] ELSE None>>
Open(w) == phase[w] \notin {"new", "closed"}
Drawing(w) == phase[w] \in {"main", "dep", "end"}

Init ==
    /\ db = [i \in {"main", "dep"} |-> 0]
    /\ writer = "on" /\ chan = <<>> /\ lag = FALSE /\ listener = "up"
    /\ phase = [w \in Watches |-> "new"]
    /\ note = [w \in Watches |-> {}] /\ held = [w \in Watches |-> {}]
    /\ wake = [w \in Watches |-> FALSE]
    /\ got = [w \in Watches |-> <<None, None>>]
    /\ drawn = [w \in Watches |-> <<None, None>>]
    /\ mark = FALSE /\ way = [w \in Watches |-> "none"]
    /\ forced = FALSE

\* Modelling choice: any commit; the values flip, so a run can write for ever.
Commit(i, m) ==
    /\ writer = "on"
    /\ m => ~mark
    /\ mark' = (mark \/ m)
    /\ db' = IF i = "text" THEN db ELSE [db EXCEPT ![i] = 1 - @]
    /\ LET arrives == listener = "up" /\ Len(chan) < Cap
           full == listener = "up" /\ ~arrives
       IN /\ chan' = IF arrives THEN Append(chan, [i |-> i, m |-> m]) ELSE chan
          /\ lag' = (lag \/ (full /\ Design # "silentfull"))
          /\ way' = IF m THEN [w \in Watches |->
                                IF ~Open(w) THEN "none"
                                ELSE IF arrives THEN "chan" ELSE "missing"]
                    ELSE way
    /\ UNCHANGED <<writer, listener, phase, note, held, wake, got, drawn, forced>>

Stop ==
    /\ writer = "on" /\ writer' = "off"
    /\ UNCHANGED <<db, chan, lag, listener, phase, note, held, wake, got, drawn,
                   mark, way, forced>>

Settled == IF Design = "unapplied" THEN "stuck" ELSE "applied"

\* Transition Match.
\* Models: crates/holon/src/api/ui_watcher.rs:merge_triggers (today a view and a
\* stream for each watch, and every change is a hit).
Match ==
    /\ listener = "up" /\ ~lag /\ chan # <<>>
    /\ LET e == Head(chan)
           keeps(w) == Drawing(w) /\ Design \notin {"noteafter", "lostwake", "abort"}
           hit(w) == /\ Open(w)
                     /\ ~keeps(w)
                     /\ IF Design = "abort" /\ Drawing(w) THEN e.i # "text"
                                                          ELSE e.i \in note[w]
       IN /\ held' = [w \in Watches |-> IF keeps(w) THEN held[w] \cup {e.i} ELSE held[w]]
          /\ wake' = [w \in Watches |-> wake[w] \/ hit(w)]
          /\ way' = [w \in Watches |->
                       IF ~e.m \/ way[w] # "chan" THEN way[w]
                       ELSE IF keeps(w) THEN "held"
                       ELSE IF hit(w) THEN "wake" ELSE Settled]
    /\ chan' = Tail(chan)
    /\ UNCHANGED <<db, writer, lag, listener, phase, note, got, drawn, mark, forced>>

WakeAll ==
    /\ wake' = [w \in Watches |-> Open(w)]
    /\ way' = [w \in Watches |-> IF way[w] \in {"chan", "missing"} THEN "wake" ELSE way[w]]
    /\ forced' = TRUE

\* Transition Fail, the listener fell behind.
Lag ==
    /\ listener = "up" /\ lag
    /\ lag' = FALSE /\ chan' = <<>>
    /\ WakeAll
    /\ UNCHANGED <<db, writer, listener, phase, note, held, got, drawn, mark>>

\* Transition Fail, the listener ended: a new one stands first, then all wake.
End ==
    /\ Ends /\ listener = "up"
    /\ listener' = "down" /\ chan' = <<>> /\ lag' = FALSE
    /\ way' = [w \in Watches |-> IF way[w] = "chan" THEN "missing" ELSE way[w]]
    /\ UNCHANGED <<db, writer, phase, note, held, wake, got, drawn, mark, forced>>

Restart ==
    /\ \/ listener = "down" /\ Design \notin {"silentend", "wakefirst"}
          /\ listener' = "up" /\ WakeAll
       \/ listener = "down" /\ Design = "wakefirst"
          /\ listener' = "woken" /\ WakeAll
       \/ listener = "woken" /\ listener' = "up" /\ UNCHANGED <<wake, way, forced>>
    /\ UNCHANGED <<db, writer, chan, lag, phase, note, held, got, drawn, mark>>

\* Transition Draw, in steps: take the wake, read, put down the note.
Begin(w) ==
    /\ phase[w] = "idle" /\ wake[w]
    /\ phase' = [phase EXCEPT ![w] = "main"]
    /\ wake' = [wake EXCEPT ![w] = FALSE]
    /\ held' = [held EXCEPT ![w] = {}]
    /\ way' = [way EXCEPT ![w] = IF @ = "wake" THEN "draw" ELSE @]
    /\ UNCHANGED <<db, writer, chan, lag, listener, note, got, drawn, mark, forced>>

Read(w) ==
    /\ \/ /\ phase[w] = "main"
          /\ got' = [got EXCEPT ![w] = <<db["main"], None>>]
          /\ phase' = [phase EXCEPT ![w] = IF db["main"] = 1 THEN "dep" ELSE "end"]
       \/ /\ phase[w] = "dep"
          /\ got' = [got EXCEPT ![w][2] = db["dep"]]
          /\ phase' = [phase EXCEPT ![w] = "end"]
    /\ UNCHANGED <<db, writer, chan, lag, listener, note, held, wake, drawn, mark,
                   way, forced>>

Finish(w) ==
    /\ phase[w] = "end"
    /\ LET read == IF got[w][1] = 1 THEN {"main", "dep"} ELSE {"main"}
           again == Design # "lostwake" /\ (wake[w] \/ held[w] \cap read # {})
       IN /\ note' = [note EXCEPT ![w] = read]
          /\ wake' = [wake EXCEPT ![w] = again]
          /\ way' = [way EXCEPT ![w] =
                       CASE @ = "draw" -> "applied"
                         [] @ = "held" -> IF again THEN "wake" ELSE Settled
                         [] @ = "wake" /\ ~again -> "applied"
                         [] OTHER -> @]
    /\ drawn' = [drawn EXCEPT ![w] = got[w]]
    /\ got' = [got EXCEPT ![w] = <<None, None>>]
    /\ held' = [held EXCEPT ![w] = {}]
    /\ phase' = [phase EXCEPT ![w] = "idle"]
    /\ UNCHANGED <<db, writer, chan, lag, listener, mark, forced>>

\* Models: crates/holon/src/api/ui_watcher.rs:run_reactive_watcher, where
\* switch_map ends the running render at the next trigger.
Abort(w) ==
    /\ Design = "abort" /\ Drawing(w) /\ wake[w]
    /\ phase' = [phase EXCEPT ![w] = "idle"]
    /\ got' = [got EXCEPT ![w] = <<None, None>>]
    /\ way' = [way EXCEPT ![w] = IF @ = "draw" THEN "wake" ELSE @]
    /\ UNCHANGED <<db, writer, chan, lag, listener, note, held, wake, drawn, mark, forced>>

OpenWatch(w) ==
    /\ phase[w] = "new"
    /\ phase' = [phase EXCEPT ![w] = "idle"]
    /\ wake' = [wake EXCEPT ![w] = TRUE]
    /\ UNCHANGED <<db, writer, chan, lag, listener, note, held, got, drawn, mark,
                   way, forced>>

\* A closed watch takes its note, its wake and its debt with it.
Close(w) ==
    /\ Open(w)
    /\ phase' = [phase EXCEPT ![w] = "closed"]
    /\ note' = [note EXCEPT ![w] = {}]
    /\ held' = [held EXCEPT ![w] = {}]
    /\ wake' = [wake EXCEPT ![w] = FALSE]
    /\ got' = [got EXCEPT ![w] = <<None, None>>]
    /\ drawn' = [drawn EXCEPT ![w] = <<None, None>>]
    /\ way' = [way EXCEPT ![w] = IF @ = "none" THEN @ ELSE "applied"]
    /\ UNCHANGED <<db, writer, chan, lag, listener, mark, forced>>

DrawStep(w) == Begin(w) \/ Read(w) \/ Finish(w) \/ Abort(w)

Next ==
    \/ \E i \in Writes, m \in BOOLEAN : Commit(i, m)
    \/ Stop \/ Match \/ Lag \/ End \/ Restart
    \/ \E w \in Watches : DrawStep(w) \/ OpenWatch(w) \/ Close(w)

\* No fairness for the writer, the end of a listener, and people.
Spec ==
    /\ Init /\ [][Next]_vars
    /\ WF_vars(Match \/ Lag) /\ WF_vars(Restart)
    /\ \A w \in Watches : WF_vars(DrawStep(w))

AtRest(w) ==
    /\ phase[w] = "idle" /\ ~wake[w]
    /\ listener = "up" /\ chan = <<>> /\ ~lag

\* Safety.
RestIsFresh == \A w \in Watches : AtRest(w) => drawn[w] = Fresh
ClosedIsSilent ==
    \A w \in Watches : phase[w] = "closed" => ~wake[w] /\ note[w] = {} /\ held[w] = {}
\* Without a full channel or an ended listener, a letter wakes nothing.
LettersWakeNothing ==
    Writes = {"text"} /\ ~forced => \A w \in Watches : note[w] # {} => ~wake[w]

\* Witness of RestIsFresh: a page that has drawn both inputs comes to rest.
NeverRestsOnBoth == ~\E w \in Watches : AtRest(w) /\ note[w] = {"main", "dep"}
\* Witness of WakeEndsInDrawing: a change during a drawing leaves one more wake.
NeverHeldHit == ~\E w \in Watches : phase[w] = "end" /\ held[w] \cap {"main"} # {}

\* Liveness, also under a writer that never stops.
AppliedCatchesUp ==
    \A w \in Watches : (way[w] \notin {"none", "applied"}) ~> (way[w] = "applied")
WakeEndsInDrawing ==
    \A w \in Watches : wake[w] ~> (phase[w] \in {"end", "closed"})
StoppedWriterIsDrawn ==
    \A w \in Watches : (writer = "off" /\ Open(w)) ~> (drawn[w] = Fresh \/ phase[w] = "closed")
=============================================================================
