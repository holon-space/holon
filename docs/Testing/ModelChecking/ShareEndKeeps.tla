--------------------------- MODULE ShareEndKeeps ---------------------------
(***************************************************************************)
(* The owner stops a share and keeps the page as a private page. One page  *)
(* with the line "b"; the owner adds "o", a guest adds "g". The page lives *)
(* in the document of the share or in the main document, each with a file  *)
(* on the disk, and what the person sees are its rows in SQL. A crash can  *)
(* come at any step.                                                       *)
(*                                                                         *)
(* Beside the end runs one asker that wants to know whether the page       *)
(* exists. It asks the main document and then the share. What it does with *)
(* the answer "there is no such page" depends on its kind:                 *)
(*   "writeback" - it removes the file of the page                         *)
(*   "ingest"    - it makes the line again in the main document            *)
(*   "pass"      - it deletes the rows of the page                         *)
(* The pass is the main projection. It holds the lock of the passes from   *)
(* its first question to its last write, and it writes the rows of a page  *)
(* that it finds in the main document. A pass that looks only at the       *)
(* changes makes the rows of a page that is new to it; SQL refuses that    *)
(* when such a row is there with other words, and the pass fails.          *)
(*                                                                         *)
(* The rules of the end, each with a switch:                               *)
(*   Move      - "one": lines in and mount out in one write batch;         *)
(*               "in-first", "out-first": two batches                      *)
(*   NetFirst  - no guest can write any more when the lines are copied     *)
(*   CloseOld  - a writer that still holds the old document is refused     *)
(*   SaveFirst - the main document is on the disk before the file of the   *)
(*               share is deleted                                          *)
(*   OneGuard  - an asker holds the main document over both questions      *)
(*   MainFirst - the end takes the main document before the share          *)
(*   AskHold   - when the end asks whether the file of the page is held,   *)
(*               and refuses then: "last" (again before the last pass of   *)
(*               the share), "start" (only before its first step), "never" *)
(*   OldAsOwner - a share without a recorded role ends like the owner's;   *)
(*               off: the end refuses it                                   *)
(*   HoldPasses - the end holds the lock of the passes until the lines are *)
(*               moved; off: it lets the lock go before the two guards     *)
(*   FullCompare - the first pass after that lock compares every row; off: *)
(*               it looks only at the changes                              *)
(*                                                                         *)
(* Not in the model: a step that returns an error (but a pass can fail),   *)
(* the passes of the share's projection before its last one (the last one  *)
(* sets the rows, whatever they were), and a wait for a guard that ends    *)
(* with an error after a time (here such a wait lasts for ever, so Ends    *)
(* finds it). A file is held at most once. A hold that begins between the  *)
(* last question and the move is in the model and is NOT refused           *)
(* (NeverLateHold): the question is not asked under the guards.            *)
(***************************************************************************)
EXTENDS Naturals

CONSTANTS Move, NetFirst, CloseOld, SaveFirst, OneGuard, MainFirst, AskHold, OldAsOwner,
          HoldPasses, FullCompare, MaxCrashes

ASSUME /\ Move \in {"one", "in-first", "out-first"}
       /\ {NetFirst, CloseOld, SaveFirst, OneGuard, MainFirst, OldAsOwner,
           HoldPasses, FullCompare} \subseteq BOOLEAN
       /\ AskHold \in {"last", "start", "never"}
       /\ MaxCrashes \in Nat

VARIABLES
    gm, gd,    \* the main document in memory and on the disk
    sm, sd,    \* the lines of the share in memory; on the disk, {} = no file
    reg,       \* a lookup finds the document of the share
    closed,    \* the document of the share refuses writes
    net,       \* guests can write into the document of the share
    pc,        \* the step of the end
    by,        \* who holds the lock of the passes, the guard of the main
               \* document and the guard of the share
    w,         \* the owner's edit
    g,         \* the guest's edit
    ask,       \* the asker: its kind, and the question where it stands
    harm,      \* what askers did because the page seemed to be gone
    durable,   \* lines that a restart has found at some time
    crashes,
    held,      \* the file of the page: "no", "early", "late" (the hold began
               \* after the last question of this end), "over" (an exit ran)
    role,      \* what the mount says of this device: "owner" or "unknown"
    rows,      \* the lines of the page in SQL
    mode       \* what the next main pass does: "full" (it compares every
               \* row), "changes" (it knows no page), "home" (it knows it)

vars == <<gm, gd, sm, sd, reg, closed, net, pc, by, w, g, ask, harm, durable, crashes,
          held, role, rows, mode>>
rowvars == <<rows, mode>>
restvars == <<held, role, rowvars>>

Kinds == {"writeback", "ingest", "pass"}
Idle == [kind |-> "none", at |-> "idle"]
Free == [passes |-> "none", main |-> "none", share |-> "none"]
First == IF MainFirst THEN "main" ELSE "share"
Second == IF MainFirst THEN "share" ELSE "main"

Doc(mount, page, lines) == [mount |-> mount, page |-> page, lines |-> lines]

(* The lines of the page that a restart finds. *)
Found(main, share) ==
    IF main.page THEN main.lines
    ELSE IF main.mount /\ share # {} THEN share
    ELSE {}

Init ==
    /\ gm = Doc(TRUE, FALSE, {}) /\ gd = gm
    /\ sm = {"b"} /\ sd = {"b"}
    /\ reg = TRUE /\ closed = FALSE /\ net = TRUE
    /\ pc = "shared" /\ by = Free
    /\ w = "idle" /\ g = "away" /\ ask = Idle /\ harm = {}
    /\ durable = {"b"}
    /\ crashes = 0
    /\ held = "no" /\ role \in {"owner", "unknown"}
    /\ rows = {"b"} /\ mode = "full"

Disk(main, share) ==
    /\ gd' = main /\ sd' = share
    /\ durable' = durable \cup Found(main, share)

\* Models: crates/holon-loro/src/loro_share_backend.rs:start_share_network (a
\* round of a guest imports its edit into the document of the share).
GuestWrites ==
    /\ net /\ g = "away" /\ by.share = "none"
    /\ g' = "arrived" /\ sm' = sm \cup {"g"}
    /\ UNCHANGED <<gm, gd, sd, reg, closed, net, pc, by, w, ask, harm, durable, crashes, restvars>>

\* Models: crates/holon-loro/src/loro_backend.rs:resolve_write_target_sync (the
\* writer finds the document of the line and writes later).
WriterFinds ==
    /\ w = "idle" /\ by.main = "none"
    /\ w' = IF gm.page THEN "main" ELSE IF gm.mount /\ reg THEN "share" ELSE "refused"
    /\ UNCHANGED <<gm, gd, sm, sd, reg, closed, net, pc, by, g, ask, harm, durable, crashes, restvars>>

\* Models: crates/holon-loro/src/loro_document.rs:with_write (a closed document
\* refuses the write, and the writer gets an error).
WriterWrites ==
    /\ \/ /\ w = "main" /\ by.main = "none" /\ w' = "ok"
          /\ gm' = [gm EXCEPT !.lines = @ \cup {"o"}] /\ UNCHANGED sm
       \/ /\ w = "share" /\ by.share = "none" /\ closed
          /\ w' = "refused" /\ UNCHANGED <<gm, sm>>
       \/ /\ w = "share" /\ by.share = "none" /\ ~closed
          /\ w' = "ok" /\ sm' = sm \cup {"o"} /\ UNCHANGED gm
    /\ UNCHANGED <<gd, sd, reg, closed, net, pc, by, g, ask, harm, durable, crashes, restvars>>

\* Models: crates/holon-loro/src/loro_sync_controller.rs:project_pass (the lock
\* of the passes, then the main document).
PassStarts ==
    /\ ask = Idle /\ by.passes = "none" /\ by.main = "none"
    /\ ask' = [kind |-> "pass", at |-> "main"]
    /\ by' = [by EXCEPT !.passes = "pass", !.main = "ask"]
    /\ UNCHANGED <<gm, gd, sm, sd, reg, closed, net, pc, w, g, harm, durable, crashes, restvars>>

\* The guards that an asker lets go when it is at its end.
Gone == [by EXCEPT !.passes = IF @ = "pass" THEN "none" ELSE @,
                   !.main = IF @ = "ask" THEN "none" ELSE @]

\* Modelling choice: the pass reads the lines and writes the rows in one step.
\* No other writer of the rows of this page runs then: the projection of the
\* share has ended, and the pass has the lock of the passes. A full compare
\* can also come without the end (an oversized batch); it is left out, because
\* it only repairs.
PassWritesPage ==
    IF mode = "changes" /\ rows \notin {{}, gm.lines}
    THEN harm' = harm \cup {"refused"} /\ mode' = "full" /\ UNCHANGED rows
    ELSE rows' = gm.lines /\ mode' = "home" /\ UNCHANGED harm

\* Models: crates/holon-loro/src/loro_backend.rs:under_main_guard, with the
\* walk crates/holon-loro/src/loro_backend.rs:get_all_blocks, the ingest
\* crates/holon-loro/src/block_cell_registry.rs:create_entities and the pass
\* crates/holon-loro/src/loro_sync_controller.rs:project_pass. The pass has no
\* guard over both questions: it asks the shares again after the rows, which
\* gives the same answer as one guard here.
AskMain ==
    \/ /\ ask = Idle /\ by.main = "none"
       /\ \E k \in Kinds \ {"pass"} : ask' = [kind |-> k, at |-> "main"]
       /\ by' = [by EXCEPT !.main = "ask"]
       /\ UNCHANGED <<gm, gd, sm, sd, reg, closed, net, pc, w, g, harm, durable, crashes, restvars>>
    \/ /\ ask.at = "main" /\ gm.page
       /\ ask' = Idle /\ by' = Gone
       /\ IF ask.kind = "pass" THEN PassWritesPage ELSE UNCHANGED <<harm, rowvars>>
       /\ UNCHANGED <<gm, gd, sm, sd, reg, closed, net, pc, w, g, durable, crashes, held, role>>
    \/ /\ ask.at = "main" /\ ~gm.page
       /\ ask' = [ask EXCEPT !.at = "share"]
       /\ by' = [by EXCEPT !.main = IF OneGuard THEN "ask" ELSE "none"]
       /\ UNCHANGED <<gm, gd, sm, sd, reg, closed, net, pc, w, g, harm, durable, crashes, restvars>>

\* Models: crates/holon-loro/src/loro_backend.rs:shared_target_by_stable_id
AskShare ==
    /\ ask.at = "share" /\ by.share = "none"
    /\ IF reg
       THEN /\ ask' = Idle /\ by' = Gone
            /\ mode' = IF ask.kind = "pass" THEN "changes" ELSE mode
       ELSE /\ ask' = [ask EXCEPT !.at = "none"] /\ UNCHANGED mode
            /\ by' = [Gone EXCEPT !.passes = by.passes]
    /\ UNCHANGED <<gm, gd, sm, sd, reg, closed, net, pc, w, g, harm, durable, crashes, held, role, rows>>

\* Modelling choice: `harm` keeps what the asker did to a page that exists. The
\* rows that a pass deletes come back with the next pass; the model keeps them
\* as harm, because the person sees the page go.
ActOnNone ==
    /\ ask.at = "none" /\ by.main = "none"
    /\ harm' = harm \cup (IF ask.kind = "ingest" /\ ~gm.page THEN {} ELSE {ask.kind})
    /\ ask' = Idle /\ by' = Gone
    /\ IF ask.kind = "pass" THEN rows' = {} /\ mode' = "changes" ELSE UNCHANGED rowvars
    /\ UNCHANGED <<gm, gd, sm, sd, reg, closed, net, pc, w, g, durable, crashes, held, role>>

\* Models: crates/holon-loro/src/loro_share_backend.rs:spawn_save_worker
SaveShare ==
    /\ sd # {} /\ sd # sm /\ pc # "done" /\ by.share # "end"
    /\ Disk(gd, sm)
    /\ UNCHANGED <<gm, sm, reg, closed, net, pc, by, w, g, ask, harm, crashes, restvars>>

\* Models: crates/holon-loro/src/loro_document_store.rs:save_all (the end saves
\* the main document as a step, and any other save can come before it).
SaveMain ==
    /\ gd # gm /\ by.main # "end"
    /\ Disk(gm, sd)
    /\ UNCHANGED <<gm, sm, reg, closed, net, pc, by, w, g, ask, harm, crashes, restvars>>

AfterLastQuestion == {"asked", "passed", "holding"}

\* Models: crates/holon-filesystem/src/file_sync_controller.rs:hold_of (the file
\* of a shared page gets a text that Holon cannot merge or cannot read).
HoldBegins ==
    /\ held = "no" /\ gm.mount
    /\ held' = IF pc \in AfterLastQuestion THEN "late" ELSE "early"
    /\ UNCHANGED <<gm, gd, sm, sd, reg, closed, net, pc, by, w, g, ask, harm, durable, crashes, role, rowvars>>

\* Models: crates/holon-filesystem/src/file_sync_controller.rs:exit_hold (each of
\* its three exits; they work only while the page is shared).
HoldExits ==
    /\ held \in {"early", "late"} /\ gm.mount
    /\ held' = "over"
    /\ UNCHANGED <<gm, gd, sm, sd, reg, closed, net, pc, by, w, g, ask, harm, durable, crashes, role, rowvars>>

IsHeld == held \in {"early", "late"}

\* Models: crates/holon-loro/src/loro_share_backend.rs:unshare (the role), and
\* crates/holon-loro/src/loro_share_backend/owner_unshare.rs:refuse_held_file (the
\* first question about the hold).
Begin ==
    /\ pc = "shared" /\ gm.mount /\ pc' = "begun"
    /\ role = "owner" \/ OldAsOwner
    /\ AskHold # "never" => ~IsHeld
    /\ UNCHANGED <<gm, gd, sm, sd, reg, closed, net, by, w, g, ask, harm, durable, crashes, restvars>>

\* Models: crates/holon-loro/src/loro_share_backend/owner_unshare.rs:end_network
EndNet ==
    /\ net /\ (pc = IF NetFirst THEN "begun" ELSE "moved")
    /\ net' = FALSE
    /\ UNCHANGED <<gm, gd, sm, sd, reg, closed, pc, by, w, g, ask, harm, durable, crashes, restvars>>

\* Models: crates/holon-loro/src/loro_share_backend.rs:unshare_as_owner (the last
\* question about the hold; a refusal gives the page its network back).
AskLast ==
    /\ pc = "begun" /\ (NetFirst => ~net)
    /\ IF AskHold = "last" /\ IsHeld
       THEN pc' = "shared" /\ net' = TRUE
       ELSE pc' = "asked" /\ UNCHANGED net
    /\ UNCHANGED <<gm, gd, sm, sd, reg, closed, by, w, g, ask, harm, durable, crashes, restvars>>

\* Models: crates/holon-loro/src/loro_share_backend.rs:pass (the last pass of the
\* share's projection, after its worker has ended; it brings the rows up to date).
LastPass ==
    /\ pc = "asked" /\ by.share = "none"
    /\ pc' = "passed" /\ rows' = sm
    /\ UNCHANGED <<gm, gd, sm, sd, reg, closed, net, by, w, g, ask, harm, durable, crashes, held, role, mode>>

\* Models: crates/holon-loro/src/loro_sync_controller.rs:hold_passes
EndHoldsPasses ==
    /\ pc = "passed" /\ by.passes = "none"
    /\ pc' = "holding"
    /\ by' = IF HoldPasses THEN [by EXCEPT !.passes = "end"] ELSE by
    /\ mode' = IF FullCompare THEN "full" ELSE mode
    /\ UNCHANGED <<gm, gd, sm, sd, reg, closed, net, w, g, ask, harm, durable, crashes, held, role, rows>>

\* Models: crates/holon-loro/src/loro_share_backend/owner_unshare.rs:take_lines_home
\* (the two write guards; its order is the LOCK ORDER of doc_lock.rs).
EndTakes ==
    /\ pc \in {"holding", "half"}
    /\ \/ by[First] = "none" /\ by' = [by EXCEPT ![First] = "end"]
       \/ by[First] = "end" /\ by[Second] = "none" /\ by' = [by EXCEPT ![Second] = "end"]
    /\ UNCHANGED <<gm, gd, sm, sd, reg, closed, net, pc, w, g, ask, harm, durable, crashes, restvars>>

\* Models: crates/holon-loro/src/loro_share_backend/owner_unshare.rs:take_lines_home
\* and crates/holon-loro/src/loro_document.rs:close_after
MoveLines ==
    /\ by.main = "end" /\ by.share = "end"
    /\ \/ /\ Move = "one" /\ pc = "holding" /\ pc' = "moved"
          /\ gm' = Doc(FALSE, TRUE, sm) /\ reg' = FALSE /\ closed' = CloseOld
       \/ /\ Move = "in-first" /\ pc = "holding" /\ pc' = "half"
          /\ gm' = Doc(TRUE, TRUE, sm) /\ reg' = FALSE /\ closed' = CloseOld
       \/ /\ Move = "in-first" /\ pc = "half" /\ pc' = "moved"
          /\ gm' = [gm EXCEPT !.mount = FALSE] /\ UNCHANGED <<reg, closed>>
       \/ /\ Move = "out-first" /\ pc = "holding" /\ pc' = "half"
          /\ gm' = Doc(FALSE, FALSE, {}) /\ reg' = FALSE /\ closed' = CloseOld
       \/ /\ Move = "out-first" /\ pc = "half" /\ pc' = "moved"
          /\ gm' = Doc(FALSE, TRUE, sm) /\ UNCHANGED <<reg, closed>>
    /\ by' = [Free EXCEPT !.passes = IF pc' = "half" THEN by.passes
                                     ELSE IF by.passes = "end" THEN "none" ELSE by.passes]
    /\ UNCHANGED <<gd, sm, sd, net, w, g, ask, harm, durable, crashes, restvars>>

\* Models: crates/holon-loro/src/loro_share_backend/owner_unshare.rs:forget_share
\* and crates/holon-loro/src/loro_share_backend/owner_unshare.rs:project_main_document
\* (the end goes on after a pass that has the page).
DeleteShareFile ==
    /\ pc = "moved" /\ ~net /\ mode = "home"
    /\ SaveFirst => gd.page /\ ~gd.mount
    /\ pc' = "done"
    /\ Disk(gd, {})
    /\ UNCHANGED <<gm, sm, reg, closed, net, by, w, g, ask, harm, crashes, restvars>>

\* Models: crates/holon-loro/src/loro_share_backend.rs:rehydrate_shared_trees (a
\* crash and the next start: the memory is what the disk holds, and an end that
\* did not get to the disk is given up). The start writes the rows of a share
\* from its document (project_descendants_to_sql), over the rows that are there.
Crash ==
    /\ crashes < MaxCrashes /\ crashes' = crashes + 1
    /\ gm' = gd
    /\ sm' = sd
    /\ reg' = (gd.mount /\ sd # {}) /\ closed' = FALSE
    /\ net' = (gd.mount /\ sd # {})
    /\ pc' = IF gd.mount THEN "shared" ELSE "done"
    /\ by' = Free
    /\ w' = "lost" /\ g' = "lost" /\ ask' = Idle
    /\ held' = IF gd.mount /\ held = "late" THEN "early" ELSE held
    /\ rows' = IF gd.mount /\ sd # {} THEN sd ELSE rows
    /\ mode' = "full"
    /\ UNCHANGED <<gd, sd, harm, durable, role>>

Next ==
    \/ GuestWrites \/ WriterFinds \/ WriterWrites
    \/ PassStarts \/ AskMain \/ AskShare \/ ActOnNone
    \/ SaveShare \/ SaveMain
    \/ HoldBegins \/ HoldExits
    \/ Begin \/ EndNet \/ AskLast \/ LastPass \/ EndHoldsPasses \/ EndTakes \/ MoveLines \/ DeleteShareFile
    \/ Crash

\* Modelling choice: the end gets each lock at some time (strong fairness).
\* In the code a reader can pass a waiting writer; the end then fails with an
\* error after LOCK_WAIT_BUDGET of doc_lock.rs, and the page stays shared.
Fair ==
    /\ WF_vars(AskMain) /\ WF_vars(AskShare)
    /\ WF_vars(SaveMain) /\ WF_vars(Begin) /\ WF_vars(EndNet)
    /\ WF_vars(HoldExits) /\ WF_vars(AskLast) /\ WF_vars(LastPass)
    /\ WF_vars(ActOnNone) /\ SF_vars(PassStarts) /\ SF_vars(EndHoldsPasses)
    /\ SF_vars(EndTakes) /\ WF_vars(MoveLines) /\ WF_vars(DeleteShareFile)

Spec == Init /\ [][Next]_vars /\ Fair

Lines == IF gm.page THEN gm.lines ELSE sm

(* A line that a restart could find once is found by each later restart. *)
DiskKeeps == durable \subseteq Found(gd, sd)
(* An edit that was taken in, by the owner or from a guest, is in the page. *)
EditsKept == pc \in {"moved", "done"} =>
    /\ (w = "ok" => "o" \in Lines) /\ (g = "arrived" => "g" \in Lines)
OneHome == ~(gm.mount /\ gm.page) /\ ~(gd.mount /\ gd.page)
(* A page that exists is never "not found", and what follows for each asker. *)
PageFound == ask.at # "none"
FileStays == "writeback" \notin harm
NoLineTwice == "ingest" \notin harm
RowsStay == "pass" \notin harm
(* The first pass that finds the page in the main document can write it. *)
NoPassRefused == "refused" \notin harm
(* No page is at home whose file was held when the end asked last: the exits *)
(* of the hold do not work there, and its text can go back to an old one.   *)
NoHeldFileAtHome == pc \in {"moved", "done"} => held # "early"
(* The end and an asker do not wait for each other. *)
NoCircle == ~(ask.at = "share" /\ by.main = "ask" /\ by.share = "end")
Ends == <>[](pc = "done" /\ gd.page /\ ~net)
(* The person sees the lines of the page that is at home. *)
RowsFollow == <>[](gm.page /\ rows = gm.lines)

(* Each must FAIL: the case is reached. *)
NeverLateWriter == ~(w = "refused" /\ pc = "moved")
NeverCrashPoint == ~(pc = "moved" /\ gd.page /\ sd # {})
NeverBothEdits == ~(pc = "done" /\ {"b", "o", "g"} \subseteq gm.lines)
NeverEndWaitsForAsker == ~(pc = "holding" /\ ~net /\ ask.at = "share" /\ by.main = "ask")
NeverEndsAfterExit == ~(pc = "done" /\ held = "over")
NeverLateHold == ~(pc = "moved" /\ held = "late")
NeverOldShareEnds == ~(pc = "done" /\ role = "unknown")
NeverEditAfterLastPass == ~(pc = "holding" /\ w = "ok" /\ "o" \notin rows)
NeverEndWaitsForPass == ~(pc = "passed" /\ by.passes = "pass")
NeverRowsTakenOver == ~(pc = "moved" /\ ask = [kind |-> "pass", at |-> "main"] /\ mode = "full"
                        /\ crashes = 0 /\ "o" \in gm.lines /\ "o" \notin rows)
=============================================================================
