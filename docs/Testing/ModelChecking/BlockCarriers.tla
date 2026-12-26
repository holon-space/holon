--------------------------- MODULE BlockCarriers ---------------------------
(***************************************************************************)
(* Devices that each hold a Loro document of the block tree and sync it by *)
(* exported update batches. A block id is a meta value of a tree node (its *)
(* carrier); a TreeID is minted per device, so two devices that create the *)
(* same block id offline give it two carriers. The smallest TreeID is      *)
(* canonical.                                                              *)
(*                                                                         *)
(* Design selects how an import enters the device:                         *)
(*   "today" - the import applies the batch and nothing reacts to it; a    *)
(*             delete removes the canonical carrier only (the code removes *)
(*             every carrier)                                              *)
(*   "fixed" - RemoteMerge(batch) applies the batch, stamps the frontier   *)
(*             and enables CarrierMerge for each block id its delta        *)
(*             touches; CarrierMerge is a separate step that folds the     *)
(*             extra carriers of the id into the smallest; a delete        *)
(*             removes every carrier of the id                             *)
(*   "drain" - as "fixed", but CarrierMerge deletes nothing: it moves each *)
(*             live child of an extra carrier under the smallest, with a   *)
(*             drain origin                                                *)
(*   "reassert_b" - as "drain", and when the winning op of an entry is a   *)
(*             system op (drain or re-assert) that did not see the newest  *)
(*             user op of the entry, any device that holds both issues     *)
(*             that user op again, as a system op; a page target is the    *)
(*             canonical carrier of the page                               *)
(*   "reassert" - as "reassert_b", and the drain repair: an entry with a   *)
(*             re-assert owed is not drained; an entry a system op placed  *)
(*             under a carrier that deletes removed without seeing that op *)
(*             is drained too                                              *)
(*   "reassert_any" - as "reassert", but owed for any user move the        *)
(*             winning system op did not see, not only the newest user op  *)
(*                                                                         *)
(* A batch stays in its outbox after an import, so a device can import an  *)
(* applied batch again. The children of a carrier (entries) are modelled   *)
(* under "drain" and "reassert" only. An entry's place is the parent of its create or     *)
(* move op with the largest (lamport, device), as in a Loro tree; a user   *)
(* moves an entry to another page ("away"), into or within the page of a   *)
(* block id, or deletes it (a move to "trash").                            *)
(***************************************************************************)
EXTENDS TLC, Naturals, FiniteSets

CONSTANTS
    N,           \* devices 1..N; a device number is the peer part of a TreeID
    Ids,         \* block ids
    MaxCreates,  \* carrier creates per device
    ChildMakers, \* the devices that create one entry each
    UserMovers,  \* the devices that move or delete an entry once each
    MaxExports,  \* exported batches per device
    Design

ASSUME Design \in {"today", "fixed", "drain", "reassert", "reassert_b", "reassert_any"} /\ N >= 2

\* The designs whose re-assert is owed for the newest user op only (rule B).
RuleB == {"reassert", "reassert_b"}

Devices == 1..N

VARIABLES
    applied,    \* per device: the applied frontier, the ops of its document
                \* (their set is its version vector)
    outbox,     \* per device: the batches it exported
    pending,    \* per device: the block ids the RemoteMerge deltas enabled
                \* CarrierMerge for
    firings,    \* per device: CarrierMerge firings since its last RemoteMerge
    clock,      \* per device: the counter part of its next TreeID
    lastMerge,  \* history: whether the last import was of an applied batch, and
                \* whether its delta and the ids it enabled were empty
    deletes     \* history: each delete of a block id, with the carriers its
                \* device held live at the delete

vars == <<applied, outbox, pending, firings, clock, lastMerge, deletes>>

CreateOp(n, x) == [t |-> "create", node |-> n, id |-> x]
DeleteOp(n, x, d) == [t |-> "delete", node |-> n, id |-> x, by |-> d]
\* An entry op: its create ("child") or a move; id is the key of its parent.
\* seen: the (lamport, device) of every op of the entry the device held.
EntryOp(t, n, x, p, lam, d, origin, seen) ==
    [t |-> t, node |-> n, id |-> x, parent |-> p, lam |-> lam, by |-> d, origin |-> origin, seen |-> seen]

\* TreeID order: the peer first, then the counter.
Less(a, b) == a[1] < b[1] \/ (a[1] = b[1] /\ a[2] < b[2])
Smallest(S) == CHOOSE a \in S : \A b \in S : a = b \/ Less(a, b)

Dead(d, n) == \E o \in applied[d] : o.t = "delete" /\ o.node = n
\* The carrier place of block id x on device d: a view of its document.
Carriers(d, x) == {o.node : o \in {o \in applied[d] : o.t = "create" /\ o.id = x /\ ~Dead(d, o.node)}}
Live(d, x) == Carriers(d, x) # {}
IdsOf(ops) == {o.id : o \in ops}

EntryOps(d, c) == {o \in applied[d] : o.t \in {"child", "move"} /\ o.node = c}
Entries(d) == {o.node : o \in {o \in applied[d] : o.t = "child"}}
\* Loro orders the ops of one tree node by (lamport, peer); the last one places it.
Newest(S) == CHOOSE o \in S : \A p \in S : p = o \/ p.lam < o.lam \/ (p.lam = o.lam /\ p.by < o.by)
Top(d, c) == Newest(EntryOps(d, c))
OpKey(o) == <<o.lam, o.by>>
SeenOf(d, c) == {OpKey(o) : o \in EntryOps(d, c)}
UserOps(d, c) == {o \in EntryOps(d, c) : o.origin = "user"}
UserMoves(d, c) == {o \in UserOps(d, c) : o.t = "move"}
SystemOps(d, c, origin) == {o \in EntryOps(d, c) : o.origin = origin}
\* The page the newest user op gave the entry.
UsersPage(d, c) == Newest(UserOps(d, c)).id
Own(d, P(_)) == Cardinality({o \in applied[d] : o.t \in {"child", "move"} /\ o.by = d /\ P(o)})
IsChild(o) == o.t = "child"
IsUserMove(o) == o.t = "move" /\ o.origin = "user"
\* The user moves of an entry that its winning system op did not see.
Unseen(d, c) == {u \in UserMoves(d, c) :
                    /\ OpKey(u) \notin Top(d, c).seen
                    /\ (Design \in RuleB => u = Newest(UserOps(d, c)))}
Owed(d, c) == Top(d, c).origin \in {"drain", "reassert"} /\ Unseen(d, c) # {}
ReassertOwed(d) == Design \in RuleB \cup {"reassert_any"} /\ \E c \in Entries(d) : Owed(d, c)
EntryLive(d, c) == Top(d, c).parent # "trash" /\ (Top(d, c).parent = "away" \/ ~Dead(d, Top(d, c).parent))
\* An entry a system op placed under a carrier that a delete removed, while no
\* delete of that carrier saw the system op.
Orphaned(d, c) == /\ Top(d, c).origin # "user" /\ Top(d, c).id \in Ids /\ ~EntryLive(d, c)
                  /\ \E o \in applied[d] : o.t = "delete" /\ o.node = Top(d, c).parent
                  /\ \A o \in applied[d] : (o.t = "delete" /\ o.node = Top(d, c).parent) => <<c, OpKey(Top(d, c))>> \notin o.saw
Max(S) == CHOOSE m \in S : \A s \in S : s <= m
NextLam(d) == 1 + Max({0} \cup {o.lam : o \in {o \in applied[d] : o.t \in {"child", "move"}}})

NoMerge == [reimport |-> FALSE, quiet |-> TRUE]

Init ==
    /\ applied = [d \in Devices |-> {}]
    /\ outbox = [d \in Devices |-> {}]
    /\ pending = [d \in Devices |-> {}]
    /\ firings = [d \in Devices |-> 0]
    /\ clock = [d \in Devices |-> 0]
    /\ lastMerge = NoMerge
    /\ deletes = {}

\* Models: crates/holon-loro/src/loro_backend.rs:create_block (an offline
\* create mints a TreeID of this device and writes the block id into its meta).
\* Modelling choice: a device creates an id only while it holds no live carrier
\* of it, as a rule with a deterministic id does.
LocalCreate(d, x) ==
    /\ Cardinality({o \in applied[d] : o.t = "create" /\ o.node[1] = d}) < MaxCreates
    /\ ~Live(d, x)
    /\ applied' = [applied EXCEPT ![d] = @ \cup {CreateOp(<<d, clock[d]>>, x)}]
    /\ clock' = [clock EXCEPT ![d] = @ + 1]
    /\ UNCHANGED <<outbox, pending, firings, lastMerge, deletes>>

\* Models: crates/holon-loro/src/loro_backend.rs:delete_block (it
\* deletes every live carrier of the id, as all designs but "today").
LocalDelete(d, x) ==
    /\ Live(d, x)
    /\ LET gone == IF Design = "today" THEN {Smallest(Carriers(d, x))} ELSE Carriers(d, x)
           ops == {DeleteOp(n, x, d) @@ [saw |-> {<<o.node, OpKey(o)>> : o \in {o \in applied[d] : o.t \in {"child", "move"}}}] : n \in gone}
       IN /\ applied' = [applied EXCEPT ![d] = @ \cup ops]
          /\ deletes' = deletes \cup {[by |-> d, id |-> x, seen |-> Carriers(d, x), ops |-> ops]}
    /\ UNCHANGED <<outbox, pending, firings, clock, lastMerge>>

\* Models: crates/holon-loro/src/iroh_sync_adapter.rs:export_delta_or_full_snapshot
\* Modelling choice: a batch is the sender's whole document, a superset of
\* the updates the peer misses; the import skips the ops it holds.
Export(d) ==
    /\ Cardinality(outbox[d]) < MaxExports
    /\ applied[d] # {}
    /\ outbox' = [outbox EXCEPT ![d] = @ \cup {applied[d]}]
    /\ UNCHANGED <<applied, pending, firings, clock, lastMerge, deletes>>

\* Models: crates/holon-loro/src/peer_import.rs:import_peer_delta (the sync
\* driver applies an admitted peer's batch).
\* Under "fixed" the delta is the batch's ops beyond the applied frontier and
\* the merge is stamped with the frontier it produces, applied'[e]. Under
\* "today" the import is the notify path: no stamp, and nothing is enabled.
RemoteMerge(e, b) ==
    LET delta == b \ applied[e]
        enabled == IF Design = "today" THEN {} ELSE IdsOf(delta) \cap Ids
    IN
    /\ applied' = [applied EXCEPT ![e] = @ \cup b]
    /\ lastMerge' = [reimport |-> b \subseteq applied[e], quiet |-> delta = {} /\ enabled = {}]
    /\ IF Design # "today"
         THEN /\ pending' = [pending EXCEPT ![e] = @ \cup enabled]
              /\ firings' = [firings EXCEPT ![e] = 0]
         ELSE UNCHANGED <<pending, firings>>
    /\ UNCHANGED <<outbox, clock, deletes>>

\* Modelling choice: under "fixed" the merge step of one id a delta touched
\* deletes every carrier of it but the smallest. Under "drain" it moves every
\* live entry of an extra carrier under the smallest and deletes nothing.
CarrierMerge(d, x) ==
    /\ x \in pending[d]
    /\ LET extra == Carriers(d, x) \ (IF Live(d, x) THEN {Smallest(Carriers(d, x))} ELSE {})
           drained == IF Design = "reassert"
                      THEN {c \in Entries(d) : ~Owed(d, c) /\ ((EntryLive(d, c) /\ Top(d, c).parent \in extra)
                                                           \/ (Live(d, x) /\ Top(d, c).id = x /\ Orphaned(d, c)))}
                      ELSE {c \in Entries(d) : EntryLive(d, c) /\ Top(d, c).parent \in extra}
       IN applied' = [applied EXCEPT ![d] = @ \cup
                        IF Design = "fixed" THEN {DeleteOp(n, x, d) : n \in extra}
                        ELSE {EntryOp("move", c, x, Smallest(Carriers(d, x)), NextLam(d), d, "drain", SeenOf(d, c)) :
                              c \in drained}]
    /\ pending' = [pending EXCEPT ![d] = @ \ {x}]
    /\ firings' = [firings EXCEPT ![d] = @ + 1]
    /\ UNCHANGED <<outbox, clock, lastMerge, deletes>>

\* Models: crates/holon-loro/src/loro_backend.rs:create_block (a child block
\* goes under the carrier
\* crates/holon-loro/src/stable_id_index.rs:lookup resolves, the smallest).
LocalCreateChild(d, x) ==
    /\ Design \in {"drain", "reassert_any"} \cup RuleB
    /\ d \in ChildMakers /\ Own(d, IsChild) = 0
    /\ Live(d, x)
    /\ applied' = [applied EXCEPT ![d] = @ \cup
                     {EntryOp("child", <<d, clock[d]>>, x, Smallest(Carriers(d, x)), NextLam(d), d, "user", {})}]
    /\ clock' = [clock EXCEPT ![d] = @ + 1]
    /\ UNCHANGED <<outbox, pending, firings, lastMerge, deletes>>

\* Models: crates/holon-loro/src/loro_backend.rs:move_block to another page or
\* into the page of a block id (under its smallest carrier), and delete_block of an entry (a Loro delete is a move to the trash).
LocalEntryOp(d, c, to) ==
    /\ Design \in {"drain", "reassert_any"} \cup RuleB
    /\ d \in UserMovers /\ Own(d, IsUserMove) = 0
    /\ c \in Entries(d)
    /\ EntryLive(d, c)
    /\ (Top(d, c).parent = "away" => to # "away")
    /\ (to \in Ids => Live(d, to))
    /\ applied' = [applied EXCEPT ![d] = @ \cup {EntryOp("move", c, to, IF to \in Ids THEN Smallest(Carriers(d, to)) ELSE to, NextLam(d), d, "user", {})}]
    /\ UNCHANGED <<outbox, pending, firings, clock, lastMerge, deletes>>

\* The re-assert rule: the newest owed user move is issued again, as a system op
\* that saw every op of the entry; a page target goes to its canonical carrier.
ReAssert(d, c) ==
    /\ Design \in RuleB \cup {"reassert_any"}
    /\ c \in Entries(d)
    /\ Owed(d, c)
    /\ LET u == Newest(Unseen(d, c))
       IN applied' = [applied EXCEPT ![d] = @ \cup
                        {EntryOp("move", c, u.id, IF Design \in RuleB /\ u.id \in Ids /\ Live(d, u.id) THEN Smallest(Carriers(d, u.id)) ELSE u.parent, NextLam(d), d, "reassert", SeenOf(d, c))}]
    /\ UNCHANGED <<outbox, pending, firings, clock, lastMerge, deletes>>

Next ==
    \/ \E d \in Devices, x \in Ids : LocalCreate(d, x) \/ LocalDelete(d, x) \/ CarrierMerge(d, x) \/ LocalCreateChild(d, x)
    \/ \E d \in Devices : \E c \in Entries(d), to \in ({"away", "trash"} \cup Ids) : LocalEntryOp(d, c, to)
    \/ \E d \in Devices : \E c \in Entries(d) : ReAssert(d, c)
    \/ \E d \in Devices : Export(d)
    \/ \E e, d \in Devices : e # d /\ \E b \in outbox[d] : RemoteMerge(e, b)

\* Every entry node a device can create; ReAssert ranges over them for fairness.
AllNodes == {<<d, k>> : d \in Devices, k \in 0..MaxCreates}

Spec == /\ Init /\ [][Next]_vars
        /\ \A d \in Devices, x \in Ids : WF_vars(CarrierMerge(d, x))
        /\ \A d \in Devices, c \in AllNodes : WF_vars(ReAssert(d, c))

Quiescent ==
    /\ \A d, e \in Devices : applied[d] = applied[e]
    /\ \A d \in Devices : pending[d] = {} /\ ~ReassertOwed(d)

(***************************************************************************)
(* Properties                                                              *)
(***************************************************************************)

OneCarrierAtQuiescence ==
    Quiescent => \A d \in Devices, x \in Ids : Cardinality(Carriers(d, x)) <= 1

\* A device that applied a delete holds none of the carriers the deleting
\* device held live at the delete.
DeletedStaysDeleted ==
    \A r \in deletes, e \in Devices : r.ops \subseteq applied[e] => \A n \in r.seen : n \notin Carriers(e, r.id)

ReimportEmptyDelta ==
    lastMerge.reimport => lastMerge.quiet

MergeFiringBound == \A d \in Devices : firings[d] <= Cardinality(Ids)

MergeStepTerminates == \A d \in Devices : pending[d] # {} ~> pending[d] = {}

\* At quiescence every live entry of a block id is a child of its smallest carrier.
AllEntriesUnderCanonical ==
    Quiescent => \A d \in Devices : \A c \in Entries(d) :
        (EntryLive(d, c) /\ Top(d, c).id \in Ids) => Top(d, c).parent = Smallest(Carriers(d, Top(d, c).id))

\* An entry is gone only by a user delete of itself or of its block id.
NoEntryLost ==
    \A d \in Devices : \A c \in Entries(d) : ~EntryLive(d, c) =>
        \/ Top(d, c).parent = "trash" /\ \E o \in UserMoves(d, c) : o.parent = "trash"
        \/ \E r \in deletes : r.id = Top(d, c).id /\ \E o \in r.ops \cap applied[d] : o.node = Top(d, c).parent

UserOn(d, c, to) == \E o \in UserMoves(d, c) : o.parent = to

\* At quiescence the page of every entry is the one the newest user op gave it.
LogicalParentIsUsers ==
    Quiescent => \A d \in Devices : \A c \in Entries(d) : Top(d, c).id = UsersPage(d, c)

\* At quiescence an entry the newest user op moved to another page is there.
UserMoveKept ==
    Quiescent => \A d \in Devices : \A c \in Entries(d) : UsersPage(d, c) = "away" => Top(d, c).id = "away"

\* At quiescence an entry the newest user op deleted stays deleted.
DeletedEntryStaysDeleted ==
    Quiescent => \A d \in Devices : \A c \in Entries(d) : UsersPage(d, c) = "trash" => Top(d, c).id = "trash"

\* No ping-pong: each device re-asserts an entry at most once per system op
\* that beat a user move.
ReassertBound ==
    \A d \in Devices : \A c \in Entries(d) :
        Cardinality(SystemOps(d, c, "reassert")) <= N * (Cardinality(SystemOps(d, c, "drain")) + Cardinality(UserMoves(d, c)))

ReassertTerminates == \A d \in Devices : ReassertOwed(d) ~> ~ReassertOwed(d)

\* At quiescence no entry that a system op placed last is dead while its page
\* is live, unless a delete of its carrier saw that op.
NoEntryStrandedByDrain ==
    Quiescent => \A d \in Devices : \A c \in Entries(d) : ~(Orphaned(d, c) /\ Live(d, Top(d, c).id))
\* As NoEntryStrandedByDrain, also when a delete of the carrier saw the op.
Stranded(d, c) == /\ Top(d, c).id \in Ids /\ Live(d, Top(d, c).id) /\ ~EntryLive(d, c)
NoEntryStrandedStrict ==
    Quiescent => \A d \in Devices : \A c \in Entries(d) : ~(Stranded(d, c) /\ Top(d, c).origin # "user")

(***************************************************************************)
(* Witnesses: each must be violated, so the property it names is checked   *)
(* on states that reach its subject.                                       *)
(***************************************************************************)

\* of OneCarrierAtQuiescence: two live carriers of one id on one device
NeverTwoCarriers == \A d \in Devices, x \in Ids : Cardinality(Carriers(d, x)) <= 1
\* of OneCarrierAtQuiescence: quiescence after every device created the id
NeverSyncedQuiescent ==
    ~(Quiescent /\ \A d \in Devices : \E o \in applied[d] : o.t = "create" /\ o.node[1] # d)
\* of DeletedStaysDeleted: a delete while two carriers of the id are live
NeverDeleteOfTwoCarriers == \A r \in deletes : Cardinality(r.seen) <= 1
\* of ReimportEmptyDelta: an import of an applied batch
NeverReimport == ~lastMerge.reimport
\* of DeletedStaysDeleted: a delete removes only the carriers its device knows,
\* so a carrier of another device that arrives after it keeps the id live
NeverRevivedByUnseenCreate ==
    \A r \in deletes : \A n \in Carriers(r.by, r.id) : n \in r.seen \/ n[1] = r.by
\* of MergeStepTerminates and MergeFiringBound: a merge step that folds a carrier
NeverMergeFolds == \A d \in Devices : \A o \in applied[d] : o.t = "delete" => \E r \in deletes : o \in r.ops
\* of AllEntriesUnderCanonical and MergeFiringBound: a merge step that moves an entry
NeverDrainMoves == \A d \in Devices : \A o \in applied[d] : o.t = "move" => o.origin = "user"
\* of AllEntriesUnderCanonical: quiescence with two live carriers of an id and a live entry
NeverQuiescentTwinWithEntry ==
    ~(Quiescent /\ \E d \in Devices, x \in Ids :
        Cardinality(Carriers(d, x)) >= 2 /\ \E c \in Entries(d) : EntryLive(d, c) /\ Top(d, c).id = x)
\* of the re-assert rows: a re-assert happens
NeverReasserts == \A d \in Devices : \A c \in Entries(d) : SystemOps(d, c, "reassert") = {}
\* of ReassertBound: two devices re-assert one entry
Reasserted(d, c) == \E o \in applied[d] : o.t = "move" /\ o.origin = "reassert" /\ o.by = d /\ o.node = c
NeverTwoReasserters == \A d, e \in Devices : \A c \in Entries(d) : d # e => ~(Reasserted(d, c) /\ Reasserted(e, c))
\* of the drain_user3 rows: two devices drain one entry
NeverTwoDrainers ==
    \A d \in Devices : \A c \in Entries(d) : Cardinality({o.by : o \in SystemOps(d, c, "drain")}) <= 1
\* of LogicalParentIsUsers: two user ops on one entry
NeverTwoUserMoves == \A d \in Devices : \A c \in Entries(d) : Cardinality(UserMoves(d, c)) <= 1
\* of LogicalParentIsUsers: a user moves an entry into or within the page of a block id
NeverUserMoveIntoPage == \A d \in Devices : \A c \in Entries(d) : \A u \in UserMoves(d, c) : u.id \notin Ids
\* of LogicalParentIsUsers: quiescence after a drain and a user move of one entry
NeverQuiescentAfterUserMoveAndDrain ==
    ~(Quiescent /\ \E d \in Devices : \E c \in Entries(d) : UserMoves(d, c) # {} /\ SystemOps(d, c, "drain") # {})
\* of NoEntryLost: an entry that is not live
NeverEntryGone == \A d \in Devices : \A c \in Entries(d) : EntryLive(d, c)
\* of UserMoveKept: a user move and a drain move of one entry
NeverUserMoveAndDrain ==
    \A d \in Devices : \A c \in Entries(d) : ~(UserOn(d, c, "away") /\ \E o \in EntryOps(d, c) : o.origin = "drain")
\* of DeletedEntryStaysDeleted: a user delete and a drain move of one entry
NeverUserDeleteAndDrain ==
    \A d \in Devices : \A c \in Entries(d) : ~(UserOn(d, c, "trash") /\ \E o \in EntryOps(d, c) : o.origin = "drain")
\* of NoEntryStrandedByDrain: quiescence after a drain rescued an entry from a deleted carrier
NeverQuiescentAfterRescue == ~(Quiescent /\ \E d \in Devices : \E c \in Entries(d) :
    /\ EntryLive(d, c) /\ Top(d, c).id \in Ids
    /\ \E o \in SystemOps(d, c, "drain") : Dead(d, o.parent))
=============================================================================
