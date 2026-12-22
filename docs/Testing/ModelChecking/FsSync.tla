------------------------------- MODULE FsSync -------------------------------
(***************************************************************************)
(* The reconcile net of file sync: it finds outside edits of the vault's   *)
(* files without a timer that does work per file at rest.                   *)
(*                                                                         *)
(* Places of the vault: RescanOwed (a scope), Running, Degraded (the files *)
(* whose stat failed), NextScan. The write-back net holds the disk reads   *)
(* that failed and wait for their next try (`unread`). The state the user  *)
(* sees is read from all of them (Vault). Files at rest have no token;     *)
(* `seen` is the table of what the store last read of each file. A scan    *)
(* only compares: a file that differs becomes Dirty, and Dirty reads it.   *)
(*                                                                         *)
(* The design constants select the designed net or one wrong design each:  *)
(*   SlowScan     - NextScan exists and SlowScan owes a full scan          *)
(*   ReEnable     - the end of the slow scan gives NextScan back for each  *)
(*                  result; else only when no read of it failed            *)
(*   PeriodFromStart - SlowScan gives NextScan back when it fires, so a    *)
(*                  period counts from the start of the slow scan          *)
(*   OneToken     - one state token: a signal during a scan has no place   *)
(*   KeepSignal   - the end of a scan keeps a RescanOwed written during it *)
(*   Degrade      - "set": only the operation that failed for a file takes *)
(*                  it out again when it works; "anystat": a stat that     *)
(*                  works also ends a failed read of the content;          *)
(*                  "anysuccess": a scan without a failed stat clears      *)
(*                  Degraded; "never": a failure is not written            *)
(*   RetryRefused - an ingest that frees an id makes the refused file Dirty*)
(*   SettleRetry  - a stat or read of a claimant that works makes Dirty    *)
(*                  the files whose identity it could not settle           *)
(*   ExtraTimer   - a second timer owes a full scan without a period      *)
(*                                                                         *)
(* Not modelled:                                                           *)
(* - The write itself (stat, exchange) is one atomic step; its gap is the  *)
(*   job of another spec.                                                  *)
(* - Rename, delete and create of files, folders, inode identity, event    *)
(*   order. The debounce buffer is the set `evq`.                          *)
(* - The 5 s wait of RetryUnread and of the write-back retries.            *)
(* - The fault signal of a slow scan that finds a change.                  *)
(* The idle bound counts scans, not file reads.                            *)
(*                                                                         *)
(* Jobs of today's timers:                                                 *)
(* J1  edit, event lost: OutsideEdit, then SlowScan.                       *)
(* J2  deletion, event lost: out; the slow scan's stat finds it like J1.   *)
(* J3  new file, event lost: out; the slow scan's walk finds it like J1.   *)
(* J4  write the disk refused: RetryWrite.                                 *)
(* J5  notice of the stalled write: out; it ends with J4's write.          *)
(* J6  owed page move: out; a write of the write-back net, shape of J4.    *)
(* J7  refused file whose claimant goes: Retry; one kind of claim, the     *)
(*     four kinds differ only in what frees the id.                        *)
(* J7b the claimant's deletion event is lost: out, as deletion is; the     *)
(*     slow scan sees the deletion, then J7 holds.                         *)
(* J8  unsettled identity: Ingest puts the claimant into Degraded (its     *)
(*     stat failed) or makes it Dirty (its read failed). The try that      *)
(*     works makes the file Dirty.                                         *)
(* J9  hashes of written files: out; they change nothing that is ingested. *)
(* J10 disk read that waits for its try: DirtyReadFail, then Dirty.        *)
(* J11 save of the undone deletions: out; a write of the write-back net,   *)
(*     shape of J4.                                                        *)
(* Half of a rename: out; the watcher's own window sends it, no net step.  *)
(***************************************************************************)
EXTENDS Integers, FiniteSets

CONSTANTS Files, NE, NA, DupEdits,
          MaxFail, MaxRefuse, MaxTrigger, MaxRestart, MaxUnsettle, Cap,
          SlowScan, ReEnable, PeriodFromStart, OneToken, KeepSignal, Degrade, RetryRefused, SettleRetry,
          ExtraTimer

Edits  == 1..NE
Writes == (NE + 1)..(NE + NA)
\* Content 0 holds the file's own id. An edit in DupEdits claims the id that
\* content 0 of the other file holds.
ASSUME Cardinality(Files) = 2 /\ DupEdits \subseteq Edits
       /\ Degrade \in {"set", "anystat", "anysuccess", "never"}
Other(f) == CHOOSE g \in Files : g # f

VARIABLES
    disk, seen, wait, evq, unread,                  \* files; evq and unread are of the write-back net
    owedScope, running, todo, failed, degraded, nextScan,   \* the net
    wpend, wdone,                                   \* app writes
    made, ingested, lost, owed, owedRead,           \* ghosts for the properties
    fails, refusals, triggers, restarts, unsettles, \* bounds of the environment
    quiet, slack, ran                               \* the idle count

files == <<disk, seen, wait, evq, unread>>
net   == <<owedScope, running, todo, failed, degraded, nextScan>>
ghost == <<made, ingested, lost, owed, owedRead>>
env   == <<fails, refusals, triggers, restarts>>
idle  == <<quiet, slack, ran>>
vars  == <<files, net, wpend, wdone, ghost, env, unsettles, idle>>

\* The state the user sees.
Vault == CASE running          -> "Reconciling"
           [] owedScope # {}   -> "MustRescan"
           [] degraded \cup unread # {} -> "Degraded"
           [] OTHER            -> "Watching"

\* Nothing is owed, running, degraded, queued, due or waiting for a try.
AtRest ==
    /\ evq = {} /\ owedScope = {} /\ ~running /\ degraded = {}
    /\ nextScan \notin {"due", "out", "inscan"}
    /\ \A f \in Files : wait[f] # "unsettled"
    /\ \A w \in Writes : wpend[w] = "none"

Init ==
    /\ disk = [f \in Files |-> 0] /\ seen = [f \in Files |-> 0]
    /\ wait = [f \in Files |-> "none"] /\ evq = {} /\ unread = {}
    /\ owedScope = {} /\ running = FALSE /\ todo = {} /\ failed = {} /\ degraded = {}
    /\ nextScan = IF SlowScan THEN "wait" ELSE "none"
    /\ wpend = [w \in Writes |-> "none"] /\ wdone = {}
    /\ made = {} /\ ingested = {} /\ lost = {} /\ owed = {} /\ owedRead = {}
    /\ fails = 0 /\ refusals = 0 /\ triggers = 0 /\ restarts = 0 /\ unsettles = 0
    /\ quiet = TRUE /\ slack = 0 /\ ran = FALSE

\* The idle count: `slack` is the slow periods minus the scans since the
\* rest, at most Cap; `ran` says that a scan ran. An environment step stops
\* the count; it starts again at the next rest. Must be the last conjunct of
\* an action: it reads the next state.
EnvStep == quiet' = AtRest' /\ slack' = 0 /\ ran' = FALSE
\* A net step whose read of a claimant fails counts as an environment step.
NetCount(scan) ==
    IF unsettles' > unsettles THEN EnvStep
    ELSE /\ quiet' = (quiet \/ AtRest')
         /\ slack' = IF quiet THEN slack - scan ELSE 0
         /\ ran' = (quiet /\ (ran \/ scan = 1))

\* The id of the other file is still held in the store.
ClaimHeldInStore(f) == seen[Other(f)] = 0

\* The queue after the store's text of f becomes c: when that frees the id
\* that refused the other file, the other file is Dirty again.
\* Models: crates/holon-filesystem/src/file_sync_controller.rs:claimant_still_holds
Retry(f, c) ==
    IF RetryRefused /\ seen[f] = 0 /\ c # 0 /\ wait[Other(f)] = "claimed"
    THEN evq \cup {Other(f)} ELSE evq

\* A read of f that works makes Dirty the file whose identity f could not settle.
Wake(f) == IF SettleRetry /\ wait[Other(f)] = "unsettled" THEN {Other(f)} ELSE {}

\* Ingest of file f, as read now. It ends ingested, refused by a claimed id
\* ("claimed"), or not settled because the stat or the read of the claimant
\* fails; a file that is not settled leaves the store as it was.
IngestAs(f, unsettle) ==
    LET c == disk[f]
        w == IF unsettle THEN "unsettled"
             ELSE IF c \in DupEdits /\ ClaimHeldInStore(f) THEN "claimed" ELSE "none"
    IN /\ seen' = IF unsettle THEN seen ELSE [seen EXCEPT ![f] = c]
       /\ wait' = [wait EXCEPT ![f] = w]
       /\ ingested' = IF c \in Edits /\ w = "none" THEN ingested \cup {c} ELSE ingested
       /\ unsettles' = IF unsettle THEN unsettles + 1 ELSE unsettles

\* A failure of the write-back net or of a scan is written, except in the wrong design.
Note(s) == IF Degrade = "never" THEN {} ELSE s

\* A read of f works, and its ingest ends. Where the claimant fails, its stat
\* goes into Degraded, or its read becomes a disk read that waits for a try.
ReadAndIngest(f) ==
    LET g == Other(f)
        after == ((IF wait'[f] = "none" THEN Retry(f, disk[f]) ELSE evq) \cup Wake(f)) \ {f}
    IN \/ /\ IngestAs(f, FALSE)
          /\ evq' = after /\ owed' = owed \ {f} /\ degraded' = degraded \ {f}
          /\ unread' = unread \ {f} /\ owedRead' = owedRead \ {f}
       \/ /\ unsettles < MaxUnsettle /\ IngestAs(f, TRUE)
          /\ \/ /\ evq' = after
                /\ owed' = (owed \ {f}) \cup {g} /\ degraded' = (degraded \cup Note({g})) \ {f}
                /\ unread' = unread \ {f} /\ owedRead' = owedRead \ {f}
             \/ /\ evq' = after \cup {g}
                /\ owed' = owed \ {f} /\ degraded' = degraded \ {f}
                /\ unread' = (unread \cup Note({g})) \ {f} /\ owedRead' = (owedRead \cup {g}) \ {f}

\* A signal that files of `s` must be read again writes RescanOwed. With one
\* state token, a signal during a scan has no place.
Signal(s) ==
    /\ owed' = owed \cup s
    /\ owedScope' = IF OneToken /\ running THEN owedScope ELSE owedScope \cup s

----------------------------------------------------------------------------
\* Environment.

\* Modelling choice: the user saves file f in an editor. The watcher queues
\* Dirty(f), loses the event silently, or loses it with a signal for f or for
\* the whole vault (overflow).
OutsideEdit(e, f) ==
    /\ e \notin made
    /\ made' = made \cup {e}
    /\ disk' = [disk EXCEPT ![f] = e]
    /\ \/ evq' = evq \cup {f} /\ UNCHANGED <<owedScope, owed>>
       \/ UNCHANGED <<evq, owedScope, owed>>
       \/ \E s \in {{f}, Files} : Signal(s) /\ UNCHANGED evq
    /\ UNCHANGED <<seen, wait, unread, running, todo, failed, degraded, nextScan, wpend, wdone,
                   ingested, lost, owedRead, env, unsettles>>
    /\ EnvStep

\* Models: crates/holon-filesystem/src/change_source.rs:arm
\* A wake or a re-arm of the watcher: events of the gap may be lost.
Trigger ==
    /\ triggers < MaxTrigger
    /\ triggers' = triggers + 1
    /\ Signal(Files)
    /\ UNCHANGED <<files, running, todo, failed, degraded, nextScan, wpend, wdone, made,
                   ingested, lost, owedRead, fails, refusals, restarts, unsettles>>
    /\ EnvStep

\* Models: crates/holon-orgmode/src/di.rs:run_file_sync_controller
\* Holon stops and starts. The queue, a scan in flight, NextScan, Degraded
\* and the waiting files are in memory; a waiting file is not in the table
\* (-1), so the start, which owes a scan of the whole vault, reads it again.
Restart ==
    /\ restarts < MaxRestart
    /\ restarts' = restarts + 1
    /\ evq' = {} /\ unread' = {} /\ running' = FALSE /\ todo' = {} /\ failed' = {} /\ degraded' = {}
    /\ wait' = [f \in Files |-> "none"]
    /\ seen' = [f \in Files |-> IF wait[f] # "none" THEN -1 ELSE seen[f]]
    /\ owedScope' = Files /\ owed' = owed \cup Files /\ owedRead' = {}
    /\ nextScan' = IF SlowScan THEN "wait" ELSE "none"
    /\ UNCHANGED <<disk, wpend, wdone, made, ingested, lost, fails, refusals, triggers, unsettles>>
    /\ EnvStep

\* Modelling choice: a slow period passes.
Elapse ==
    /\ nextScan = "wait"
    /\ nextScan' = "due"
    /\ UNCHANGED <<files, owedScope, running, todo, failed, degraded, wpend, wdone, ghost, env,
                   unsettles>>
    /\ quiet' = (quiet \/ AtRest')
    /\ slack' = IF quiet THEN IF slack = Cap THEN Cap ELSE slack + 1 ELSE 0
    /\ ran' = (quiet /\ ran)

----------------------------------------------------------------------------
\* The net.

\* Models: crates/holon-filesystem/src/file_sync_controller.rs:on_file_changed
Dirty(f) ==
    /\ f \in evq
    /\ ReadAndIngest(f)
    /\ UNCHANGED <<disk, owedScope, running, todo, failed, nextScan, wpend, wdone, made, lost, env>>
    /\ NetCount(0)

\* Models: crates/holon-filesystem/src/writeback_net.rs:net_with_backoff
\* The read of the content fails, for example without the permission to read.
\* The path stays Dirty: the write-back net tries the read again.
DirtyReadFail(f) ==
    /\ f \in evq /\ fails < MaxFail
    /\ fails' = fails + 1
    /\ unread' = unread \cup Note({f}) /\ owedRead' = owedRead \cup {f}
    /\ UNCHANGED <<disk, seen, wait, evq, net, wpend, wdone, made, ingested, lost, owed,
                   refusals, triggers, restarts, unsettles>>
    /\ EnvStep

\* Modelling choice: the designed transition SlowScan; no code yet. It takes
\* NextScan when the Clock has reached it and owes a scan of the whole vault;
\* the end of that scan gives NextScan back, so a period counts from there.
SlowScanFire ==
    /\ nextScan = "due"
    /\ OneToken => ~running
    /\ nextScan' = IF PeriodFromStart THEN "wait" ELSE "out"
    /\ owedScope' = Files
    /\ UNCHANGED <<files, running, todo, failed, degraded, wpend, wdone, ghost, env, unsettles>>
    /\ NetCount(0)

\* Modelling choice: the designed transition RetryUnread; no code yet. It owes
\* a scan of exactly the files in Degraded; they stay there until a read works.
RetryUnread ==
    /\ degraded # {} /\ owedScope = {} /\ ~running
    /\ owedScope' = degraded
    /\ UNCHANGED <<files, running, todo, failed, degraded, nextScan, wpend, wdone, ghost, env,
                   unsettles>>
    /\ NetCount(0)

\* Modelling choice: a second timer of a wrong design.
SecondTick ==
    /\ ExtraTimer /\ owedScope = {} /\ ~running
    /\ owedScope' = Files
    /\ UNCHANGED <<files, running, todo, failed, degraded, nextScan, wpend, wdone, ghost, env,
                   unsettles>>
    /\ NetCount(0)

\* Modelling choice: the start of the designed effect Reconcile; no code yet.
StartScan ==
    /\ owedScope # {} /\ ~running
    /\ running' = TRUE /\ todo' = owedScope /\ owedScope' = {} /\ failed' = {}
    /\ nextScan' = IF nextScan = "out" THEN "inscan" ELSE nextScan
    /\ UNCHANGED <<files, degraded, wpend, wdone, ghost, env, unsettles>>
    /\ NetCount(1)

\* Models: crates/holon-filesystem/src/file_sync_controller.rs:poll_tracked_files
\* Reconcile stats one file per step and makes it Dirty when it differs from
\* the table. Edits run between the steps. The table holds the signature of a
\* file that is not settled, so the scan skips it.
ScanRead(f) ==
    /\ running /\ f \in todo
    /\ todo' = todo \ {f}
    /\ evq' = evq \cup Wake(f) \cup (IF disk[f] # seen[f] /\ wait[f] # "unsettled" THEN {f} ELSE {})
    /\ owed' = owed \ {f} /\ degraded' = degraded \ {f}
    /\ unread' = IF Degrade = "anystat" THEN unread \ {f} ELSE unread
    /\ UNCHANGED <<disk, seen, wait, owedScope, running, failed, nextScan, wpend, wdone, made, ingested,
                   lost, owedRead, env, unsettles>>
    /\ NetCount(0)

\* Modelling choice: the stat of a scan fails.
ScanReadFail(f) ==
    /\ running /\ f \in todo /\ fails < MaxFail
    /\ fails' = fails + 1
    /\ todo' = todo \ {f} /\ failed' = failed \cup {f} /\ owed' = owed \cup {f}
    /\ degraded' = degraded \cup Note({f})
    /\ UNCHANGED <<files, owedScope, running, nextScan, wpend, wdone, made, ingested, lost, owedRead,
                   refusals, triggers, restarts, unsettles>>
    /\ EnvStep

\* Modelling choice: the end of the designed effect Reconcile; no code yet.
ScanEnd ==
    /\ running /\ todo = {}
    /\ running' = FALSE /\ failed' = {}
    /\ degraded' = IF Degrade = "anysuccess" /\ failed = {} THEN {} ELSE degraded
    /\ owedScope' = IF KeepSignal THEN owedScope ELSE {}
    /\ nextScan' = IF nextScan = "inscan" THEN (IF ReEnable \/ failed = {} THEN "wait" ELSE "lost") ELSE nextScan
    /\ UNCHANGED <<files, todo, wpend, wdone, ghost, env, unsettles>>
    /\ NetCount(0)

----------------------------------------------------------------------------
\* App writes. The stat ingests an outside change first; a write waits while
\* the file waits (RefusedFile.tla).

\* The write of w to f, or the disk refuses it and it waits for a retry.
WriteStep(w, f) ==
    LET c == disk[f]
        changed == c # seen[f]
        ing == IF changed /\ c \in Edits THEN ingested \cup {c} ELSE ingested
    IN /\ wait[f] = "none"
       /\ ~(changed /\ c \in DupEdits /\ ClaimHeldInStore(f))
       /\ ingested' = ing
       /\ lost' = IF c \in Edits \ ing THEN lost \cup {c} ELSE lost
       /\ \/ /\ disk' = [disk EXCEPT ![f] = w]
             /\ seen' = [seen EXCEPT ![f] = w]
             /\ evq' = Retry(f, w)
             /\ wdone' = wdone \cup {w} /\ wpend' = [wpend EXCEPT ![w] = "none"]
             /\ UNCHANGED refusals
          \/ /\ refusals < MaxRefuse
             /\ refusals' = refusals + 1
             /\ seen' = [seen EXCEPT ![f] = c]
             /\ evq' = Retry(f, c)
             /\ wpend' = [wpend EXCEPT ![w] = f]
             /\ UNCHANGED <<disk, wdone>>
       /\ UNCHANGED <<wait, unread, unsettles>>

\* Models: crates/holon-filesystem/src/file_sync_controller/writeback.rs:catch_up_write
\* One atomic stat and write; Holon's own write is read back into the table.
AppWrite(w, f) ==
    /\ w \notin wdone /\ wpend[w] = "none"
    /\ WriteStep(w, f)
    /\ UNCHANGED <<net, made, owed, owedRead, fails, triggers, restarts>>
    /\ EnvStep

\* Models: crates/holon-filesystem/src/writeback_net.rs:catch_up
\* The write-back net retries a refused write after its backoff.
RetryWrite(w) ==
    /\ wpend[w] # "none"
    /\ WriteStep(w, wpend[w])
    /\ UNCHANGED <<net, made, owed, owedRead, fails, triggers, restarts>>
    /\ NetCount(0)

----------------------------------------------------------------------------

Environment ==
    \/ \E e \in Edits, f \in Files : OutsideEdit(e, f)
    \/ Trigger \/ Restart
    \/ \E f \in Files : ScanReadFail(f) \/ DirtyReadFail(f)
    \/ \E w \in Writes, f \in Files : AppWrite(w, f)

NetStep ==
    \/ \E f \in Files : Dirty(f) \/ ScanRead(f)
    \/ SlowScanFire \/ RetryUnread \/ SecondTick \/ StartScan \/ ScanEnd \/ Elapse
    \/ \E w \in Writes : RetryWrite(w)

Next == Environment \/ NetStep

Fairness ==
    /\ \A f \in Files : WF_vars(Dirty(f)) /\ WF_vars(ScanRead(f))
    /\ WF_vars(SlowScanFire) /\ WF_vars(RetryUnread) /\ WF_vars(StartScan) /\ WF_vars(ScanEnd)
    /\ WF_vars(Elapse)
    /\ \A w \in Writes : WF_vars(RetryWrite(w))

Spec == Init /\ [][Next]_vars /\ Fairness

----------------------------------------------------------------------------
\* Properties.

\* An app write never overwrites an outside edit that is not ingested.
NoSilentLoss == lost = {}

\* The vault is Watching only when nothing waits to be repeated: the stat of a
\* file after a signal, a start or a failed stat (`owed`), the read of its
\* content after a failed read (`owedRead`). The ghosts change only at these
\* steps and at the same operation when it works, never with the net's places.
WatchingOnlyWhenCaughtUp == Vault = "Watching" => owed = {} /\ owedRead = {}

\* From each rest on, while the environment does nothing, the number of
\* scans is at most the number of slow periods.
IdleScansBounded == quiet => slack >= 0

\* Witnesses of IdleScansBounded: a slow scan runs in a rest after an edit,
\* and in a rest after a failed read.
NeverQuietScanAfterEdit == ~(quiet /\ ran /\ made # {})
NeverQuietScanAfterFail == ~(quiet /\ ran /\ fails > 0)

\* Edit e is on disk, not ingested and not replaced, and no id held on disk
\* keeps it out.
Owed(e) ==
    \E f \in Files :
        /\ disk[f] = e /\ e \notin ingested
        /\ ~(e \in DupEdits /\ disk[Other(f)] = 0)

\* Each outside edit is ingested or replaced by a later outside edit.
EveryOutsideEditIngested == \A e \in Edits : Owed(e) ~> ~Owed(e)

\* The vault does not stay in Reconciling or Degraded once reads work.
NotStuck == (Vault \in {"Reconciling", "Degraded"}) ~> (Vault = "Watching")

\* A write may wait on a file whose claimed id is held on disk (RefusedFile.tla).
WriteBlocked(f) == disk[f] \in DupEdits /\ disk[Other(f)] = 0

\* Each write that the disk refused is done in the end.
RefusedWriteDone ==
    \A w \in Writes : (wpend[w] # "none") ~> (w \in wdone \/ (wpend[w] # "none" /\ WriteBlocked(wpend[w])))
=============================================================================
