--------------------------- MODULE AdviceRuleWatch ---------------------------
(***************************************************************************)
(* The hand-over of one advice rule from its reconciler to the weaver.     *)
(* The state of the rule is one place with one token and one writer, the   *)
(* reconciler. The weaver holds a watch only for the token that it took.   *)
(*                                                                         *)
(* Off is the set of rules of the design that are switched off:            *)
(*   "takeaway"   - Building takes Ready away before the first drop        *)
(*   "version"    - a new token differs from an equal earlier one          *)
(*   "dependents" - the watch views on the rule view are dropped first     *)
(*   "mutex"      - list, drops and build exclude the CREATE of a watch    *)
(*   "inorder"    - the database runs its requests in the order it got them*)
(*   "freewait"   - a CREATE that waits for the rule view frees the mutex  *)
(*   "after"      - the weaver computes after its watch is open            *)
(*   "closed"     - a closed channel is an error the user sees             *)
(*   "stopped"    - an orderly end writes Stopped                          *)
(***************************************************************************)
EXTENDS Naturals

CONSTANTS Off, MaxRule, MaxData

ASSUME /\ Off \subseteq {"takeaway", "version", "dependents", "mutex",
                         "inorder", "freewait", "after", "closed", "stopped"}
       /\ MaxRule \in Nat
       /\ MaxData \in Nat

On(rule) == rule \notin Off
Kinds == {"on", "off", "bad"}
None == [rule |-> 0, data |-> 0]

VARIABLES
    want,     \* the number of rule edits so far
    kind,     \* what each rule edit made of the rule
    data,     \* the number of lesson edits so far
    rec,      \* the step of the reconciler
    seen,     \* the rule edit that the reconciler works on, or finished
    listed,   \* the reconciler's list holds the watch view
    view,     \* the rule edit whose view stands, 0 for no view
    wview,    \* the rule edit whose view the watch view stands on, 0 for none
    refused,  \* a DROP of the rule view was refused
    token,    \* the state of the rule, with the edit that it belongs to
    chan,     \* the reconciler still holds the writing end
    mutex,    \* who holds the DDL mutex
    work,     \* the CREATE of a watch view, and whether the weaver waits for it
    asked,    \* a user has asked for the rule view
    weaver,   \* the step of the weaver
    took,     \* the token that the weaver follows
    stream,   \* the view that the open watch of the weaver stands on
    batch,    \* a row batch waits in that watch
    shown,    \* the rule edit and the lesson edit that the advice shows
    alarm     \* the user sees that the advice no longer follows the rule

env == <<want, kind, data, asked>>
db == <<view, wview, refused>>
wvars == <<weaver, took, stream, batch, shown, alarm>>
vars == <<env, rec, seen, listed, db, token, chan, mutex, work, wvars>>

NoWork == [step |-> "none", awaited |-> FALSE]

Init ==
    /\ want = 0 /\ data = 0 /\ asked = FALSE
    /\ kind = [v \in 1..MaxRule |-> "off"]
    /\ rec = "idle" /\ seen = 0 /\ listed = FALSE
    /\ view = 0 /\ wview = 0 /\ refused = FALSE
    /\ token = [state |-> "NoRule", v |-> 0] /\ chan = "open"
    /\ mutex = "free" /\ work = NoWork
    /\ weaver = "unborn" /\ took = [state |-> "none", v |-> 0]
    /\ stream = 0 /\ batch = FALSE /\ shown = None /\ alarm = FALSE

------------------------------------------------------------------------------
\* Modelling choice: the user edits the rule block, or switches it off, or
\* gives it a condition that has no view.
EditRule ==
    /\ want < MaxRule
    /\ want' = want + 1
    /\ \E k \in Kinds : kind' = [kind EXCEPT ![want + 1] = k]
    /\ UNCHANGED <<data, asked, rec, seen, listed, db, token, chan, mutex, work, wvars>>

\* Modelling choice: the user edits a lesson. An open watch reports it only
\* while its watch view stands on the view it was opened on.
EditLesson ==
    /\ data < MaxData
    /\ data' = data + 1
    /\ batch' = (batch \/ (stream # 0 /\ wview = stream))
    /\ UNCHANGED <<want, kind, asked, rec, seen, listed, db, token, chan, mutex, work,
                   weaver, took, stream, shown, alarm>>

------------------------------------------------------------------------------
\* A step of the reconciler in the database comes after a CREATE that is there.
InOrder == On("inorder") => work.step # "sent"

\* Models: crates/holon/src/sync/advice_reconciler.rs:spawn_advice_reconciler
\* (the reconciler takes the next rule event and takes the token away).
Begin ==
    /\ rec = "idle" /\ seen < want
    /\ seen' = seen + 1
    /\ rec' = "begun"
    /\ token' = IF On("takeaway") THEN [state |-> "Building", v |-> seen + 1]
                                  ELSE token
    /\ UNCHANGED <<env, listed, db, chan, mutex, work, wvars>>

\* Models: crates/holon-turso/src/matview_manager.rs:ddl_mutex
Lock ==
    /\ rec = "begun"
    /\ On("mutex") => mutex = "free"
    /\ mutex' = IF On("mutex") THEN "reconciler" ELSE mutex
    /\ rec' = "locked"
    /\ UNCHANGED <<env, seen, listed, db, token, chan, work, wvars>>

\* Models: crates/holon-turso/src/matview_manager.rs:drop_dependent_views
\* (one query lists the views that stand on the rule view).
List ==
    /\ rec = "locked" /\ InOrder
    /\ listed' = (On("dependents") /\ wview # 0)
    /\ rec' = "listed"
    /\ UNCHANGED <<env, seen, db, token, chan, mutex, work, wvars>>

\* Models: crates/holon-turso/src/matview_manager.rs:drop_dependent_views
\* (then it drops them, one statement each).
DropDependents ==
    /\ rec = "listed" /\ InOrder
    /\ wview' = IF listed THEN 0 ELSE wview
    /\ listed' = FALSE
    /\ rec' = "drop"
    /\ UNCHANGED <<env, seen, view, refused, token, chan, mutex, work, wvars>>

\* Models: crates/holon-turso/src/matview_manager.rs:drop_named_view (the
\* database refuses to drop a view that another view stands on).
DropView ==
    /\ rec = "drop" /\ InOrder
    /\ IF wview # 0
         THEN refused' = TRUE /\ rec' = "failed" /\ UNCHANGED view
         ELSE view' = 0 /\ rec' = "build" /\ UNCHANGED refused
    /\ UNCHANGED <<env, seen, listed, wview, token, chan, mutex, work, wvars>>

\* Models: crates/holon-advice/src/synthesis.rs:reconcile_advice_rule (the
\* database actor runs a CREATE that waits for this view in the same turn).
Build ==
    /\ rec = "build" /\ InOrder
    /\ view' = IF kind[seen] = "on" THEN seen ELSE 0
    /\ rec' = IF kind[seen] = "bad" THEN "failed" ELSE "built"
    /\ IF kind[seen] = "on" /\ work.step = "parked"
         THEN /\ wview' = seen
              /\ work' = NoWork
              /\ weaver' = IF work.awaited THEN "created" ELSE weaver
         ELSE UNCHANGED <<wview, work, weaver>>
    /\ UNCHANGED <<env, seen, listed, refused, token, chan, mutex,
                   took, stream, batch, shown, alarm>>

\* Models: crates/holon/src/sync/advice_reconciler.rs:spawn_advice_reconciler
\* (it frees the mutex and puts the token of this edit).
Publish ==
    /\ rec \in {"built", "failed"}
    /\ token' = [state |-> IF rec = "failed" THEN "Failed"
                           ELSE IF kind[seen] = "on" THEN "Ready" ELSE "NoRule",
                 v |-> seen]
    /\ mutex' = IF mutex = "reconciler" THEN "free" ELSE mutex
    /\ rec' = "idle"
    /\ UNCHANGED <<env, seen, listed, db, chan, work, wvars>>

\* Models: crates/holon/src/sync/advice_reconciler.rs:spawn_advice_reconciler
\* (the session ends; the loop sees it only between two events).
Stop ==
    /\ chan = "open" /\ rec = "idle"
    /\ rec' = "ended" /\ chan' = "closed"
    /\ token' = IF On("stopped") THEN [state |-> "Stopped", v |-> token.v] ELSE token
    /\ UNCHANGED <<env, seen, listed, db, mutex, work, wvars>>

\* Modelling choice: the reconciler panics at any step. Its lock guard and the
\* writing end of the channel are dropped with it.
Die ==
    /\ chan = "open"
    /\ rec' = "dead" /\ chan' = "closed"
    /\ mutex' = IF mutex = "reconciler" THEN "free" ELSE mutex
    /\ UNCHANGED <<env, seen, listed, db, token, work, wvars>>

------------------------------------------------------------------------------
\* Models: crates/holon-turso/src/matview_manager.rs:ensure_view (it takes the
\* mutex for the watch that the weaver asked for).
WorkLock ==
    /\ weaver = "ask" /\ work = NoWork
    /\ On("mutex") => mutex = "free"
    /\ mutex' = IF On("mutex") THEN "work" ELSE mutex
    /\ work' = [step |-> "locked", awaited |-> TRUE]
    /\ weaver' = "asked"
    /\ UNCHANGED <<env, rec, seen, listed, db, token, chan, took, stream, batch, shown, alarm>>

\* Modelling choice: a user watches the rule view, once, at any time, also
\* before the view is built.
UserAsks ==
    /\ ~asked /\ work = NoWork
    /\ On("mutex") => mutex = "free"
    /\ asked' = TRUE
    /\ mutex' = IF On("mutex") THEN "work" ELSE mutex
    /\ work' = [step |-> "locked", awaited |-> FALSE]
    /\ UNCHANGED <<want, kind, data, rec, seen, listed, db, token, chan, wvars>>

\* Models: crates/holon-turso/src/matview_manager.rs:ensure_view (an existing
\* watch view is taken as it is, else the CREATE goes to the database actor. It
\* waits there while the rule view is missing).
WorkSend ==
    /\ work.step = "locked"
    /\ work' = [work EXCEPT !.step = IF view = 0 THEN "parked" ELSE "sent"]
    /\ mutex' = IF view = 0 /\ mutex = "work" /\ On("freewait") THEN "free" ELSE mutex
    /\ UNCHANGED <<env, rec, seen, listed, db, token, chan, wvars>>

\* Models: crates/holon-turso/src/turso.rs:transition_to_ready (the end of boot
\* fails a CREATE that waits. Not fair: boot can take any time).
BootEnds ==
    /\ work.step = "parked"
    /\ work' = NoWork
    /\ mutex' = IF mutex = "work" THEN "free" ELSE mutex
    /\ weaver' = IF work.awaited THEN "wait" ELSE weaver
    /\ UNCHANGED <<env, rec, seen, listed, db, token, chan,
                   took, stream, batch, shown, alarm>>

\* Models: crates/holon-turso/src/turso.rs:handle_ddl_with_deps_internal.
\* Modelling choice: a CREATE that waits for a table other than the rule view
\* is not here.
ActorCreates ==
    /\ work.step = "sent"
    /\ wview' = view
    /\ work' = NoWork
    /\ mutex' = IF mutex = "work" THEN "free" ELSE mutex
    /\ weaver' = IF ~work.awaited THEN weaver
                 ELSE IF view # 0 THEN "created" ELSE "wait"
    /\ UNCHANGED <<env, rec, seen, listed, view, refused, token, chan,
                   took, stream, batch, shown, alarm>>

------------------------------------------------------------------------------
\* Models: crates/holon-frontend/src/advice_weaver.rs:spawn_session_weaver
WeaverStarts ==
    /\ weaver = "unborn"
    /\ weaver' = "wait"
    /\ UNCHANGED <<env, rec, seen, listed, db, token, chan, mutex, work,
                   took, stream, batch, shown, alarm>>

Unseen == IF On("version") THEN token # took ELSE token.state # took.state
Weaving == weaver \notin {"unborn", "ended"}

\* The caller of a CREATE that is under way goes away with the old token.
CancelWork ==
    IF ~work.awaited
      THEN UNCHANGED <<work, mutex>>
      ELSE /\ mutex' = IF mutex = "work" THEN "free" ELSE mutex
           /\ work' = IF work.step = "locked" THEN NoWork
                      ELSE [work EXCEPT !.awaited = FALSE]

\* Models: crates/holon-frontend/src/advice_weaver.rs:run_session_weaver (a new
\* token ends all that the weaver does for the old one).
TakeToken ==
    /\ Weaving /\ Unseen
    /\ took' = token
    /\ stream' = 0 /\ batch' = FALSE
    /\ CancelWork
    /\ IF token.state = "Stopped"
         THEN weaver' = "ended" /\ UNCHANGED shown
         ELSE IF token.state = "Ready"
           THEN weaver' = (IF On("after") THEN "ask" ELSE "early") /\ UNCHANGED shown
           ELSE weaver' = "wait"
                /\ shown' = IF token.state = "Building" THEN shown ELSE None
    /\ UNCHANGED <<env, rec, seen, listed, db, token, chan, alarm>>

\* Models: crates/holon-frontend/src/advice_weaver.rs:run_session_weaver (the
\* channel is closed and holds no new token).
SeeClosed ==
    /\ Weaving /\ ~Unseen /\ chan = "closed" /\ On("closed")
    /\ weaver' = "ended" /\ alarm' = TRUE /\ shown' = None
    /\ stream' = 0 /\ batch' = FALSE
    /\ CancelWork
    /\ UNCHANGED <<env, rec, seen, listed, db, token, chan, took>>

\* Models: crates/holon/src/api/backend_engine.rs:query_and_watch (it subscribes
\* and reads the first rows).
OpenWatch ==
    /\ weaver = "created"
    /\ stream' = wview
    /\ weaver' = IF wview = 0 \/ ~On("after") THEN "wait" ELSE "compute"
    /\ UNCHANGED <<env, rec, seen, listed, db, token, chan, mutex, work,
                   took, batch, shown, alarm>>

ShowNow == shown' = IF view = 0 THEN None ELSE [rule |-> view, data |-> data]

\* Models: crates/holon-frontend/src/advice_weaver.rs:recompute_sidecar
Compute ==
    /\ weaver \in {"compute", "early"}
    /\ ShowNow
    /\ weaver' = IF weaver = "early" THEN "ask" ELSE "wait"
    /\ UNCHANGED <<env, rec, seen, listed, db, token, chan, mutex, work,
                   took, stream, batch, alarm>>

\* Models: crates/holon-frontend/src/advice_weaver.rs:run_session_weaver (a row
\* batch starts the next compute).
TakeBatch ==
    /\ weaver = "wait" /\ batch
    /\ batch' = FALSE /\ weaver' = "compute"
    /\ UNCHANGED <<env, rec, seen, listed, db, token, chan, mutex, work,
                   took, stream, shown, alarm>>

------------------------------------------------------------------------------
Reconciler == Begin \/ Lock \/ List \/ DropDependents \/ DropView \/ Build \/ Publish
Actor == WorkLock \/ WorkSend \/ ActorCreates
Weaver == WeaverStarts \/ TakeToken \/ SeeClosed \/ OpenWatch \/ Compute \/ TakeBatch

Next == EditRule \/ EditLesson \/ UserAsks \/ BootEnds \/ Reconciler \/ Stop \/ Die \/ Actor \/ Weaver

Spec == Init /\ [][Next]_vars
        /\ WF_vars(Reconciler) /\ WF_vars(Actor) /\ WF_vars(Weaver)

------------------------------------------------------------------------------
Truth == IF want # 0 /\ kind[want] = "on" THEN [rule |-> want, data |-> data] ELSE None

\* The advice ends up on the current rule and the current lessons, or the user
\* sees that it does not, or the session has ended.
AdviceFollows == <>[](shown = Truth \/ alarm \/ token.state = "Stopped")

\* A weaver that acts on Ready finds the view of that edit.
ReadyMeansBuilt == token.state = "Ready" => view = token.v

\* The database never refuses to drop the view of the rule.
NoDropRefused == ~refused

\* While a CREATE on the rule view is in the database, no drop of it starts.
NoDropBesideCreate ==
    work.step = "sent" => rec \notin {"listed", "drop", "build"}

\* Nobody waits for somebody who waits for him: the reconciler for the mutex,
\* and the CREATE that holds it for the view that the reconciler builds.
NoCircle == ~(rec = "begun" /\ mutex = "work" /\ work.step = "parked")

\* Only a reconciler that died gives the error.
NoFalseAlarm == alarm => rec = "dead"

\* Witnesses: each case a property speaks about occurs.
NeverCancelledCreate == ~(work.step = "sent" /\ ~work.awaited)
NeverParked == ~(work.step = "parked" /\ rec = "begun")
NeverLateWeaver == ~(weaver = "unborn" /\ seen = MaxRule /\ token.state = "Ready")
NeverAlarm == ~alarm
NeverTwoEditsWait == want < seen + 2
=============================================================================
