------------------------------ MODULE PeerHeal ------------------------------
(***************************************************************************)
(* Device A pushes its saved changes of one share to peer B. The network   *)
(* between them goes down and comes back. A failed push and its later      *)
(* retry are the hand-over this spec checks (DeviceSyncReach.md).          *)
(*                                                                         *)
(* Design selects what a failed push leaves behind:                        *)
(*   "today"      - a warning; nothing retries until the next local edit   *)
(*   "heal"       - B is marked behind; the heal loop retries without a    *)
(*                  new edit, a success clears behind, and B behind past   *)
(*                  the bound raises the condition peer unreachable        *)
(*   "clearearly" - planted bug: a retry that fails clears behind          *)
(***************************************************************************)
EXTENDS Naturals

CONSTANTS Design, MaxEdits, MaxPartitions

ASSUME /\ Design \in {"today", "heal", "clearearly"}
       /\ MaxEdits \in Nat
       /\ MaxPartitions \in Nat

VARIABLES
    a,          \* the version of the share A has saved
    b,          \* the version of A's changes B holds
    pending,    \* a local commit waits for its push
    up,         \* A can reach B
    partitions, \* the number of times the network went down
    behind,     \* A records that its last push to B failed
    disclosed   \* A shows the condition peer unreachable for B

vars == <<a, b, pending, up, partitions, behind, disclosed>>

Init ==
    /\ a = 0
    /\ b = 0
    /\ pending = FALSE
    /\ up = TRUE
    /\ partitions = 0
    /\ behind = FALSE
    /\ disclosed = FALSE

\* Models: crates/holon-loro/src/loro_share_backend.rs:spawn_sync_worker (a
\* local commit, saved before its push, wakes the share's sync worker).
Commit ==
    /\ a < MaxEdits
    /\ a' = a + 1
    /\ pending' = TRUE
    /\ UNCHANGED <<b, up, partitions, behind, disclosed>>

\* Models: crates/holon-loro/src/loro_share_backend.rs:sync_with_peers (one
\* round to B; today a failure is a warning and the round still succeeds).
Push ==
    /\ pending
    /\ pending' = FALSE
    /\ IF up
         THEN /\ b' = a
              /\ behind' = FALSE
              /\ disclosed' = FALSE
         ELSE /\ b' = b
              /\ behind' = (Design # "today")
              /\ UNCHANGED disclosed
    /\ UNCHANGED <<a, up, partitions>>

\* Modelling choice: the heal loop is proposed, no code yet. Its triggers
\* (backoff timer, network change, app resume) are one action.
HealRetry ==
    /\ Design # "today"
    /\ behind
    /\ ~pending
    /\ IF up
         THEN /\ b' = a
              /\ behind' = FALSE
              /\ disclosed' = FALSE
         ELSE /\ Design = "clearearly"
              /\ behind' = FALSE
              /\ UNCHANGED <<b, disclosed>>
    /\ UNCHANGED <<a, pending, up, partitions>>

\* Modelling choice: proposed; the bound elapses at any step while B is behind.
Disclose ==
    /\ Design # "today"
    /\ behind
    /\ ~disclosed
    /\ disclosed' = TRUE
    /\ UNCHANGED <<a, b, pending, up, partitions, behind>>

\* Modelling choice: the environment; a bounded number of outages.
Partition ==
    /\ up
    /\ partitions < MaxPartitions
    /\ up' = FALSE
    /\ partitions' = partitions + 1
    /\ UNCHANGED <<a, b, pending, behind, disclosed>>

\* Modelling choice: the environment; an outage always ends.
Reconnect ==
    /\ ~up
    /\ up' = TRUE
    /\ UNCHANGED <<a, b, pending, partitions, behind, disclosed>>

Next == Commit \/ Push \/ HealRetry \/ Disclose \/ Partition \/ Reconnect

Spec == Init /\ [][Next]_vars
        /\ WF_vars(Push) /\ WF_vars(HealRetry) /\ WF_vars(Disclose) /\ WF_vars(Reconnect)

\* B ends up with every change A saved, with no new edit after the outage.
Converges == <>[](b = a)

\* A lag that no push is about to repair is recorded as behind.
BehindTracksLag == (~pending /\ b # a) => behind

\* A lag that no push is about to repair is shown or repaired.
LagDisclosed == [](~pending /\ b # a => <>(disclosed \/ b = a))

\* Witnesses: each case a property speaks about occurs.
NeverLagging == ~pending => b = a
NeverBehind == ~behind
NeverDisclosed == ~disclosed
=============================================================================
