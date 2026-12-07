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
(*             delete removes the canonical carrier only                   *)
(*   "fixed" - RemoteMerge(batch) applies the batch, stamps the frontier   *)
(*             and enables CarrierMerge for each block id its delta        *)
(*             touches; CarrierMerge is a separate step that folds the     *)
(*             extra carriers of the id into the smallest; a delete        *)
(*             removes every carrier of the id                             *)
(*                                                                         *)
(* A batch stays in its outbox after an import, so a device can import an  *)
(* applied batch again. The children of a carrier are not modelled.        *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS
    N,           \* devices 1..N; a device number is the peer part of a TreeID
    Ids,         \* block ids
    MaxCreates,  \* creates per device
    MaxExports,  \* exported batches per device
    Design

ASSUME Design \in {"today", "fixed"} /\ N >= 2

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

\* TreeID order: the peer first, then the counter.
Less(a, b) == a[1] < b[1] \/ (a[1] = b[1] /\ a[2] < b[2])
Smallest(S) == CHOOSE a \in S : \A b \in S : a = b \/ Less(a, b)

Dead(d, n) == \E o \in applied[d] : o.t = "delete" /\ o.node = n
\* The carrier place of block id x on device d: a view of its document.
Carriers(d, x) == {o.node : o \in {o \in applied[d] : o.t = "create" /\ o.id = x /\ ~Dead(d, o.node)}}
Live(d, x) == Carriers(d, x) # {}
IdsOf(ops) == {o.id : o \in ops}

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
    /\ clock[d] < MaxCreates
    /\ ~Live(d, x)
    /\ applied' = [applied EXCEPT ![d] = @ \cup {CreateOp(<<d, clock[d]>>, x)}]
    /\ clock' = [clock EXCEPT ![d] = @ + 1]
    /\ UNCHANGED <<outbox, pending, firings, lastMerge, deletes>>

\* Models: crates/holon-loro/src/loro_backend.rs:delete_block (today it
\* deletes the carrier crates/holon-loro/src/stable_id_index.rs:lookup
\* resolves, the smallest).
LocalDelete(d, x) ==
    /\ Live(d, x)
    /\ LET gone == IF Design = "today" THEN {Smallest(Carriers(d, x))} ELSE Carriers(d, x)
           ops == {DeleteOp(n, x, d) : n \in gone}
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
        enabled == IF Design = "fixed" THEN IdsOf(delta) ELSE {}
    IN
    /\ applied' = [applied EXCEPT ![e] = @ \cup b]
    /\ lastMerge' = [reimport |-> b \subseteq applied[e], quiet |-> delta = {} /\ enabled = {}]
    /\ IF Design = "fixed"
         THEN /\ pending' = [pending EXCEPT ![e] = @ \cup enabled]
              /\ firings' = [firings EXCEPT ![e] = 0]
         ELSE UNCHANGED <<pending, firings>>
    /\ UNCHANGED <<outbox, clock, deletes>>

\* Modelling choice: the merge step of one id a delta touched deletes every
\* carrier of it but the smallest; the children it moves are not modelled.
CarrierMerge(d, x) ==
    /\ x \in pending[d]
    /\ LET extra == Carriers(d, x) \ (IF Live(d, x) THEN {Smallest(Carriers(d, x))} ELSE {})
       IN applied' = [applied EXCEPT ![d] = @ \cup {DeleteOp(n, x, d) : n \in extra}]
    /\ pending' = [pending EXCEPT ![d] = @ \ {x}]
    /\ firings' = [firings EXCEPT ![d] = @ + 1]
    /\ UNCHANGED <<outbox, clock, lastMerge, deletes>>

Next ==
    \/ \E d \in Devices, x \in Ids : LocalCreate(d, x) \/ LocalDelete(d, x) \/ CarrierMerge(d, x)
    \/ \E d \in Devices : Export(d)
    \/ \E e, d \in Devices : e # d /\ \E b \in outbox[d] : RemoteMerge(e, b)

Spec == Init /\ [][Next]_vars /\ \A d \in Devices, x \in Ids : WF_vars(CarrierMerge(d, x))

Quiescent == (\A d, e \in Devices : applied[d] = applied[e]) /\ \A d \in Devices : pending[d] = {}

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
=============================================================================
