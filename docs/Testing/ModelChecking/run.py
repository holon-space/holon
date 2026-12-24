#!/usr/bin/env python3
"""Check every write-back, settle, reader-isolation, work-runtime and keystroke spec with TLC, and the Quint model.
First regenerate every generated module from its net file and fail on any
difference from the checked-in module.

Run from the repository root:  python3 docs/Testing/ModelChecking/run.py [--out DIR] [--if-touched FILE | --scheduled]
[--row KEY]

The full models of SCHEDULED never run on the gate: they run only with --scheduled, which
checks them alone.

With --if-touched FILE (changed paths, one per line) only the configs that a path
reaches run (`select`): a config runs when a path is its .cfg, a module it EXTENDS
or INSTANCEs (transitively) or a file of EXTRA_FILES of such a module, a file named
by a `Models:` comment of such a module, or a net file or generator source when such
a module is generated. A config whose modules name no `Models:` file runs on every
modelled path. A change to run.py or tlc.py runs every config. When no config runs it prints
`SKIP: no modelled file touched` and exits 0. A path that is another build input of
the generator (GENERATOR_INPUTS: the lock file, manifests, toolchain and cargo
config), or any file cargo or rustup reads by its name (CARGO_NAMED), runs only the
drift check of the generated modules, unless another path runs a config. Every run
that does not skip first checks that GENERATOR_INPUTS is what the build reads;
--write-generator-inputs rewrites it from the build.

Each row of the tables (EXPECTED, RED_TEST_ORACLES, INVARIANT_CHECKS, RI_ROWS,
WORK_RUNTIME, INTEGRATION_SUPERVISOR, ADVICE_RULE_WATCH, KEYSTROKE) is one property with its expected outcome. The rows of one
config that must hold share one TLC run; a row that must be violated (a witness, a
known defect) runs alone. TLC stops at the first violation: the other rows of that
run are reported "not checked", which is a mismatch. Liveness is checked once on
the whole state graph (-lncheck final). A row of SIMULATED is checked by a TLC
simulation with a fixed seed and a time limit, not a complete search. The oracle of a red test is checked on the
design that closes its race (RED_TEST_ORACLES): a violation there means the
test cannot turn green after the fix, so it is no red-first test. Logs and `numbers.txt` (`key: value`
lines, one result per row) go to DIR (default target/model-checking/logs).

TLC starts only in tlc.py, which caches each complete verdict by the exact bytes TLC gets
(README.md, "Result cache"); --fresh runs TLC also on a hit and fails when the verdict differs.

Tools: TLA2TOOLS_JAR and QUINT name them; otherwise the jar is downloaded to
target/model-checking/ (checksum pinned) and Quint is installed there by npm. TLC runs on
java 27 or newer: TLC_JAVA, else the Homebrew openjdk; the generator PBT uses the java on PATH.

Exit codes:
  0  every outcome is the expected one
  1  an outcome differs from EXPECTED (a green spec violates, a red one holds),
     or a generated module differs from its net file's, or GENERATOR_INPUTS
     differs from what the build reads
  2  no verdict: a tool failed (missing java or jar, download, checksum, TLC or
     Quint error, unreadable log, damaged cache entry, a --fresh verdict that
     differs from the stored one), a `Models:` anchor names a missing file or
     function, the changed-paths file is unreadable or empty, the command line
     is wrong, the generator fails, a net file has no row, or this script crashed
"""

from __future__ import annotations

import argparse
import difflib
import hashlib
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import time
import traceback
import urllib.request
from pathlib import Path, PurePosixPath
from typing import NamedTuple

import tlc as tlc_runner

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]
TOOLS = Path("target/model-checking")
JAR_URL = "https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar"
JAR_SHA256 = "936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88"
QUINT_PACKAGE = "@informalsystems/quint@0.34.0"

INVARIANT = "SettledReadsNewest"
TEMPORAL = ["EveryOwedRenderWritten", "SettleReturns"]
PROPERTIES = [INVARIANT] + TEMPORAL

# spec (config name) -> the properties TLC must find violated
EXPECTED = {
    "Writeback_prefix": {INVARIANT},
    "Writeback_main": {INVARIANT},
    "Writeback_through": set(),
    "SettleWake_spin": set(),
    "SettleWake_fixed": set(),
    "SettleWake_nowake": {"SettleReturns"},
    "SettleWake_late": {"SettleReturns"},
}
# work-runtime config -> property -> (TLC kind, whether TLC must find it
# violated, why). WorkRuntimeNet.tla is generated from the net file. Every
# property that holds has a witness row under the same config that must be
# violated; a known defect is a violation the row expects until the net is
# fixed, and its reason names the report finding.
SLOT_LEAK = ("known defect: a dropped parked attempt and a stale success keep their "
             "pool token (WorkRuntimeSpike.md, Findings, slot leaks)")
PUSH_FORGOTTEN = ("known defect: a failed push is a warning and nothing retries until the next "
                  "local edit (DeviceSyncReach.md, Model checking)")
SHARE_STOP_ENTRY = "bugfunnel 2026-12-09-share-worker-outlives-session-stop"
SHARE_WORKER_OUTLIVES_STOP = ("known defect: a stopped session's share worker writes the snapshot "
                              "again, so a quarantined snapshot loads at the next boot (bugfunnel "
                              "2026-12-09-share-worker-outlives-session-stop)")
WORK_RUNTIME = {
    "WorkRuntime_l0": {
        "AtMostPoolJobs": ("INVARIANT", False, "property"),
        "NotAllSlotsBusy": ("INVARIANT", True, "witness of AtMostPoolJobs"),
        "NoJobWhileStarting": ("INVARIANT", False, "property"),
        "NeverJobAndWaiting": ("INVARIANT", True, "witness of NoJobWhileStarting"),
        "SlotsConserved": ("INVARIANT", True, SLOT_LEAK),
        "JobEndReturnsSlot": ("PROPERTY", False, "property"),
        "NoJobEnds": ("PROPERTY", True, "witness of JobEndReturnsSlot"),
    },
    "WorkRuntime_l0live": {
        "WaitingStarts": ("PROPERTY", False, "property"),
        "NeverReady": ("INVARIANT", True, "witness of WaitingStarts"),
        "WaitingRuns": ("PROPERTY", True, "known false: no probe is fair, so a waiting token without its budget waits forever"),
    },
    "WorkRuntime_l0person": {
        "BlockedResumes": ("PROPERTY", False, "property"),
        "NeverBlocked": ("INVARIANT", True, "witness of BlockedResumes"),
        "StaysBlocked": ("PROPERTY", True, "witness of BlockedResumes: a manual firing lifts the block"),
        "BlockedResumesAtBound": ("PROPERTY", True, "known false: at the bound, Bound stops the manual firing"),
    },
    "ShareBootWriteback_today_loads": {
        "WritebackRunsOnceLoaded": ("PROPERTY", True, "known defect: the stream reads the mount before the "
                                    "rehydration and spends its restart budget (bugfunnel "
                                    "2026-11-30-writeback-gives-up-on-boot-with-share-mount)"),
    },
    "ShareBootWriteback_today_fails": {
        "OthersKeepWritingOnFailedLoad": ("PROPERTY", True, "known defect: a mount whose document does not "
                                          "load kills the stream silently (bugfunnel "
                                          "2026-11-30-writeback-gives-up-on-boot-with-share-mount)"),
    },
    "ShareBootWriteback_ordered_loads": {
        "WritebackRunsOnceLoaded": ("PROPERTY", False, "property"),
        "NeverLive": ("INVARIANT", True, "witness of WritebackRunsOnceLoaded"),
    },
    "ShareBootWriteback_ordered_fails": {
        "OthersKeepWritingOnFailedLoad": ("PROPERTY", False, "property"),
        "NeverLiveDisclosed": ("INVARIANT", True, "witness of OthersKeepWritingOnFailedLoad"),
    },
    "ShareBootWriteback_base_today_fails": {
        "EditsUnderMountReachDisk": ("PROPERTY", True, "replay of a design whose boot scan skipped a "
                                     "registered mount file and gave its document no Base, so the "
                                     "edits under the mount never reach disk (bugfunnel "
                                     "2026-11-30-page-share-edits-lost-after-restart)"),
    },
    "ShareFileBase_defer_holds": {
        "TypeOK": ("INVARIANT", False, "property"),
        "NoUserEditLost": ("INVARIANT", False, "property"),
        "NoOwnWriteIngested": ("INVARIANT", False, "property"),
        "NoIngestWithoutBase": ("INVARIANT", False, "property"),
        "HoldOnlyAtBoot": ("PROPERTY", False, "property"),
        "OpenIntentResolvedFirst": ("PROPERTY", False, "property"),
        "NoMoveAcrossDocuments": ("INVARIANT", False, "property"),
        "NeverUserEditIngested": ("INVARIANT", True, "witness of NoUserEditLost"),
        "NeverHeld": ("INVARIANT", True, "witness of NoUserEditLost and HoldOnlyAtBoot"),
        "NeverReverted": ("INVARIANT", True, "witness of NoUserEditLost: the user undoes edits outside Holon"),
        "NeverSwappedOutAtBoot": ("INVARIANT", True, "witness of NoUserEditLost: a crash after the "
                                  "swap leaves the swapped-out text for the boot"),
        "NeverSavedDuringSwapBack": ("INVARIANT", True, "witness of NoUserEditLost: a second save "
                                     "comes out of the swap back and is kept in a copy"),
        "NeverForeignIngested": ("INVARIANT", True, "witness of NoUserEditLost: a paste whose "
                                 "cut Holon read first is read in as an ordinary edit"),
        "NeverCopyIngested": ("INVARIANT", True, "witness of NoUserEditLost and PublishHere: a "
                              "held foreign block, copied or cut, is published as a new block "
                              "with a fresh id"),
        "NeverCutPublished": ("PROPERTY", True, "witness of PublishHere and "
                              "NoMoveAcrossDocuments: a cut block is published as a new "
                              "block"),
        "NeverPublishedAfterSourceRead": ("PROPERTY", True, "witness of PublishHere: the source's "
                                          "cut is read in before the publish"),
        "NeverSwapBackFailed": ("PROPERTY", True, "witness of NoOwnWriteIngested: a swap back fails "
                                "and leaves Holon's text at the page"),
        "NeverFailedExitStopped": ("PROPERTY", True, "witness of NoOwnWriteIngested: Holon stops after "
                                   "the swap back of a hold exit failed"),
        "NeverOwnTextToldAtBoot": ("PROPERTY", True, "witness of NoOwnWriteIngested: the boot tells "
                                   "Holon's own text from the user's edit in one page"),
        "NeverPutBackRead": ("PROPERTY", True, "witness of NoOwnWriteIngested: the user puts a peer's "
                             "edit back on the page, and it is read in as the user's"),
        "NeverReadBesideIntent": ("PROPERTY", True, "witness of NoOwnWriteIngested: the boot reads a "
                                  "newer text in beside an open Intent"),
        "NeverPutBackLater": ("PROPERTY", True, "witness of NoUserEditLost: a later try puts the save "
                              "of a failed swap back on the page"),
        "NeverPutBackInHold": ("PROPERTY", True, "witness of NoUserEditLost: the same on a held page, "
                               "which stays held"),
        "NeverKeptLater": ("PROPERTY", True, "witness of NoUserEditLost: a later try keeps the save of a "
                           "failed swap back in a copy beside a newer text"),
        "NeverKeptAtBoot": ("PROPERTY", True, "witness of NoUserEditLost: the same at the boot"),
        "NeverNewerSaveAtSlot": ("PROPERTY", True, "witness of NoUserEditLost: the swap back lands and a "
                                 "newer save stays at the slot"),
        "NeverPublishEndedAtBoot": ("PROPERTY", True, "witness of NoUserEditLost: a stop leaves an "
                                    "exchange of PublishHere open, and the next boot ends it"),
        "NoStoreEditLost": ("PROPERTY", False, "property"),
        "NeverIngestedOverUnwritten": ("PROPERTY", True, "witness of NoStoreEditLost: an outside "
                                       "edit is ingested while an in-app edit is not on disk"),
    },
    "ShareFileBase_replace_fails": {
        "NoStoreEditLost": ("PROPERTY", True, "replay of an ingest that replaces the store's text "
                            "with the file's: an in-app edit that is not on disk is lost"),
    },
    "ShareFileBase_hold_fails": {
        "TypeOK": ("INVARIANT", False, "property"),
        "NoUserEditLost": ("INVARIANT", False, "property"),
        "NoOwnWriteIngested": ("INVARIANT", False, "property"),
        "NoIngestWithoutBase": ("INVARIANT", False, "property"),
        "HoldOnlyAtBoot": ("PROPERTY", True, "replay of the hold design: a save while "
                           "Holon's write is open is held at runtime"),
    },
    "ShareFileBase_compare_fails": {
        "TypeOK": ("INVARIANT", False, "property"),
        "NoOwnWriteIngested": ("INVARIANT", False, "property"),
        "NoIngestWithoutBase": ("INVARIANT", False, "property"),
        "NoUserEditLost": ("INVARIANT", True, "replay of the compare-then-rename write: a save "
                           "between the compare and the rename is written over"),
    },
    "RefusedFile_forget_fails": {
        "RefusedTextKept": ("PROPERTY", True, "replay of a write that the quarantine stops and whose new "
                            "Base forgets the refused read: the next edit writes over the user's text "
                            "(bugfunnel 2026-12-16-edit-in-holon-writes-over-a-refused-file)"),
        "NoUserTextLost": ("INVARIANT", True, "the same replay: the text is in no place any more"),
    },
    "RefusedFile_wait_holds": {
        "RefusedTextKept": ("PROPERTY", False, "property"),
        "NoUserTextLost": ("INVARIANT", False, "property"),
        "NoticeStays": ("INVARIANT", False, "property"),
        "WaitingEditWritten": ("PROPERTY", False, "property"),
        "NeverEditWaits": ("INVARIANT", True, "witness of RefusedTextKept and NoticeStays: an edit waits "
                           "on a refused file"),
        "NeverBothSides": ("INVARIANT", True, "witness of NoUserTextLost and WaitingEditWritten: after a "
                           "restart the file holds the text of both sides"),
    },
    "ShareFileBase_slot_holds": {
        "TypeOK": ("INVARIANT", False, "property"),
        "NoUserEditLost": ("INVARIANT", False, "property"),
        "NoPlantedTextRead": ("INVARIANT", False, "property"),
        "OldPageNeverRefused": ("INVARIANT", False, "property"),
        "NoSilentReplacement": ("PROPERTY", False, "property"),
        "NoOwnWriteIngested": ("INVARIANT", False, "property"),
        "NoIngestWithoutBase": ("INVARIANT", False, "property"),
        "HoldOnlyAtBoot": ("PROPERTY", False, "property"),
        "OpenIntentResolvedFirst": ("PROPERTY", False, "property"),
        "NeverDiscardedEditBack": ("PROPERTY", True, "known limit, not covered by NoOwnWriteIngested: a "
                                   "stop in a hold exit before its write brings the discarded edit back"),
        "NeverUnrecordedAtSlot": ("PROPERTY", True, "witness of NoSilentReplacement: a file at the slot of "
                                  "an open write that has no file record goes to a kept copy"),
        "NeverRenamedSavePutBack": ("PROPERTY", True, "witness of NoSilentReplacement: a save by rename "
                                    "that is not the recorded file goes back on the page"),
        "NeverOtherFilePutBack": ("PROPERTY", True, "witness of NoSilentReplacement: another program's "
                                  "file with one name goes on the page, and Holon's text to a kept copy"),
        "NeverEndedAfterMove": ("PROPERTY", True, "witness of NoPlantedTextRead: the user moves a "
                                "refused file away, and the exchange ends in the same session"),
        "NeverPlantRefused": ("PROPERTY", True, "witness of NoPlantedTextRead: an open write "
                              "refuses a planted file"),
        "NeverIngestedWhileStopped": ("PROPERTY", True, "witness of NoUserEditLost: an outside edit "
                                      "is read in while a refused file at the slot stops the writes"),
        "NeverTwoNamesAtBoot": ("PROPERTY", True, "witness of OldPageNeverRefused: a boot takes the "
                                "text of an old page file that has two names"),
        "NeverExitCrashed": ("PROPERTY", True, "witness of OldPageNeverRefused: a crash after the "
                             "swap of a hold exit"),
        "NeverStoppedAfterSlotEmptied": ("PROPERTY", True, "witness of NoUserEditLost: a stop between "
                                         "the emptied slot and the new Base, after an outside save"),
        "NeverSavedAfterExitRead": ("PROPERTY", True, "witness of NoUserEditLost: a save after the read "
                                    "of a hold exit goes back on disk, and the hold stays"),
        "NeverSwapBackFailed": ("PROPERTY", True, "witness of NoOwnWriteIngested: a swap back fails "
                                "and leaves Holon's text at the page"),
    },
    "ShareFileBase_slot_handle_fails": {
        "TypeOK": ("INVARIANT", False, "property"),
        "NoUserEditLost": ("INVARIANT", True, "replay of a read from the page file opened before the "
                           "swap: a save by rename between the open and the swap is lost"),
    },
    "ShareFileBase_slot_path_fails": {
        "TypeOK": ("INVARIANT", False, "property"),
        "NoPlantedTextRead": ("INVARIANT", True, "replay of a read by path: the write takes the text "
                              "of a file another program put at the slot"),
        "OldPageNeverRefused": ("INVARIANT", True, "replay of a rule without the file record: the "
                                "boot refuses the old page file when it has two names"),
    },
    "ShareFileBase_slot_forget_fails": {
        "TypeOK": ("INVARIANT", False, "property"),
        "NoOwnWriteIngested": ("INVARIANT", True, "replay of a refused slot read that leaves Holon with "
                               "the text from before the swap: its own write is read in, with no hold"),
    },
    "ShareFileBase_swap_back_forget_fails": {
        "TypeOK": ("INVARIANT", False, "property"),
        "NoOwnWriteIngested": ("INVARIANT", True, "replay of a failed swap back that leaves Holon with "
                               "the text from before the swap: its own write is read in, with no hold"),
        "NoOwnWriteIngestedInHold": ("PROPERTY", True, "the same after a hold exit: the read that ends "
                                     "the hold takes Holon's own write in"),
    },
    "ShareFileBase_slot_unread_fails": {
        "TypeOK": ("INVARIANT", False, "property"),
        "NoUserEditLost": ("INVARIANT", True, "replay of a boot that finds the Intent in the Base and "
                           "empties the slot without a read: the save at the slot is lost"),
    },
    "ShareFileBase_slot_unrecorded_fails": {
        "TypeOK": ("INVARIANT", False, "property"),
        "NoSilentReplacement": ("PROPERTY", True, "replay of an end of an exchange that puts a file at the "
                                "slot on the page without a file record: that text was never there"),
    },
    "ShareFileBase_slot_uncopied_fails": {
        "TypeOK": ("INVARIANT", False, "property"),
        "NoSilentReplacement": ("PROPERTY", True, "replay of an end of an exchange that replaces Holon's "
                                "text by a file that is not the recorded one, without a copy"),
    },
    "ShareFileBase_exit_reread_fails": {
        "TypeOK": ("INVARIANT", False, "property"),
        "NoUserEditLost": ("INVARIANT", True, "replay of a hold exit that reads the page again for its "
                           "write: a save after the text was kept is written over"),
    },
    "ShareBootWriteback_base_fixed_holds": {
        "EditsUnderMountReachDisk": ("PROPERTY", False, "property"),
        "NeverEditWrittenAfterBootOverMount": ("INVARIANT", True, "witness of EditsUnderMountReachDisk"),
    },
    "ShareBootWriteback_block_alone_fails": {
        "SharedSubtreeReachesDisk": ("PROPERTY", True, "replay of a fold whose children read goes "
                                     "through the mount: a live block share of the only child of its "
                                     "page leaves the shared root out of the container document's "
                                     "holder, the fold gate skips and nothing re-triggers the write "
                                     "(bugfunnel "
                                     "2026-12-02-block-share-leaves-shared-blocks-on-no-org-file)"),
        "FoldGateNeverSkips": ("INVARIANT", True, "the replayed fold-gate skip"),
    },
    "ShareBootWriteback_block_alone_fixed_holds": {
        "SharedSubtreeReachesDisk": ("PROPERTY", False, "property"),
        "FoldGateNeverSkips": ("INVARIANT", False, "the fix does not lean on the authority resync"),
        "NeverContainerWritten": ("INVARIANT", True, "witness of SharedSubtreeReachesDisk"),
    },
    "ShareBootWriteback_block_sibling_fixed_holds": {
        "SharedSubtreeReachesDisk": ("PROPERTY", False, "property"),
        "FoldGateNeverSkips": ("INVARIANT", False, "the fix does not lean on the authority resync"),
        "NeverContainerWritten": ("INVARIANT", True, "witness of SharedSubtreeReachesDisk"),
    },
    "BlockCarriers_today": {
        "DeletedStaysDeleted": ("INVARIANT", True, "known defect: a delete removes only the smallest "
                                "carrier of the block id, so the block comes back with the other "
                                "device's content"),
        "OneCarrierAtQuiescence": ("INVARIANT", True, "known defect: nothing folds the carriers two "
                                   "devices created offline for one block id"),
        "ReimportEmptyDelta": ("INVARIANT", False, "property"),
    },
    "BlockCarriers_fixed": {
        "OneCarrierAtQuiescence": ("INVARIANT", False, "property"),
        "DeletedStaysDeleted": ("INVARIANT", False, "property"),
        "ReimportEmptyDelta": ("INVARIANT", False, "property"),
        "MergeFiringBound": ("INVARIANT", False, "property"),
        "MergeStepTerminates": ("PROPERTY", False, "property"),
        "NeverTwoCarriers": ("INVARIANT", True, "witness of OneCarrierAtQuiescence"),
        "NeverSyncedQuiescent": ("INVARIANT", True, "witness of OneCarrierAtQuiescence"),
        "NeverDeleteOfTwoCarriers": ("INVARIANT", True, "witness of DeletedStaysDeleted"),
        "NeverRevivedByUnseenCreate": ("INVARIANT", True, "witness of DeletedStaysDeleted: a delete "
                                       "keeps a concurrent create it has not seen"),
        "NeverReimport": ("INVARIANT", True, "witness of ReimportEmptyDelta"),
        "NeverMergeFolds": ("INVARIANT", True, "witness of MergeStepTerminates and MergeFiringBound"),
    },
    "BlockCarriers_drain": {
        "LogicalParentIsUsers": ("INVARIANT", True, "open defect of the drain design without the re-assert "
                                 "rule: a drain move on one device, concurrent with a user's move or delete "
                                 "of the entry on the other, has the larger lamport and wins"),
        "UserMoveKept": ("INVARIANT", True, "open defect of the drain design without the re-assert rule: "
                         "the drain move overrides the user's move of the entry to another page"),
        "DeletedEntryStaysDeleted": ("INVARIANT", True, "open defect of the drain design without the "
                                     "re-assert rule: the drain move brings a deleted entry back"),
    },
    "BlockCarriers_reassert_any": {
        "LogicalParentIsUsers": ("INVARIANT", True, "open defect of a re-assert rule owed for any unseen user "
                                 "move: it re-asserts an older user delete when the newest user op of the "
                                 "entry is a move the drain saw"),
    },
    "BlockCarriers_drain_core": {
        "AllEntriesUnderCanonical": ("INVARIANT", False, "property"),
        "NoEntryLost": ("INVARIANT", False, "property"),
        "DeletedStaysDeleted": ("INVARIANT", False, "property"),
        "MergeFiringBound": ("INVARIANT", False, "property"),
        "ReimportEmptyDelta": ("INVARIANT", False, "property"),
        "MergeStepTerminates": ("PROPERTY", False, "property"),
        "NeverDrainMoves": ("INVARIANT", True, "witness of AllEntriesUnderCanonical and MergeFiringBound"),
        "NeverQuiescentTwinWithEntry": ("INVARIANT", True, "witness of AllEntriesUnderCanonical"),
        "NeverEntryGone": ("INVARIANT", True, "witness of NoEntryLost"),
        "NeverDeleteOfTwoCarriers": ("INVARIANT", True, "witness of DeletedStaysDeleted"),
        "NeverReimport": ("INVARIANT", True, "witness of ReimportEmptyDelta"),
        "NoEntryStrandedByDrain": ("INVARIANT", False, "property"),
        "NoEntryStrandedStrict": ("INVARIANT", False, "property"),
        "ReassertTerminates": ("PROPERTY", False, "property"),
        "NeverQuiescentAfterRescue": ("INVARIANT", True, "witness of NoEntryStrandedByDrain: a drain "
                                      "rescues an entry from a deleted carrier"),
    },
    "BlockCarriers_reassert_b": {
        "NoEntryStrandedByDrain": ("INVARIANT", True, "open defect of rule B without the drain repair: a "
                                   "carrier delete that did not see a drain move strands the entry while "
                                   "its page is live"),
    },
    "BlockCarriers_drain_user": {
        "LogicalParentIsUsers": ("INVARIANT", False, "property"),
        "UserMoveKept": ("INVARIANT", False, "property"),
        "DeletedEntryStaysDeleted": ("INVARIANT", False, "property"),
        "AllEntriesUnderCanonical": ("INVARIANT", False, "property"),
        "NoEntryLost": ("INVARIANT", False, "property"),
        "ReassertBound": ("INVARIANT", False, "property"),
        "ReassertTerminates": ("PROPERTY", False, "property"),
        "NoEntryStrandedByDrain": ("INVARIANT", False, "property"),
        "NoEntryStrandedStrict": ("INVARIANT", False, "property"),
        "DeletedStaysDeleted": ("INVARIANT", False, "property"),
        "MergeFiringBound": ("INVARIANT", False, "property"),
        "NeverUserMoveAndDrain": ("INVARIANT", True, "witness of UserMoveKept"),
        "NeverUserDeleteAndDrain": ("INVARIANT", True, "witness of DeletedEntryStaysDeleted"),
        "NeverTwoUserMoves": ("INVARIANT", True, "witness of LogicalParentIsUsers"),
        "NeverUserMoveIntoPage": ("INVARIANT", True, "witness of LogicalParentIsUsers"),
        "NeverQuiescentAfterUserMoveAndDrain": ("INVARIANT", True, "witness of LogicalParentIsUsers"),
        "NeverReasserts": ("INVARIANT", True, "witness of ReassertBound and ReassertTerminates"),
        "NeverTwoReasserters": ("INVARIANT", True, "witness of ReassertBound"),
        "NeverQuiescentTwinWithEntry": ("INVARIANT", True, "witness of AllEntriesUnderCanonical"),
        "NeverEntryGone": ("INVARIANT", True, "witness of NoEntryLost"),
    },
    "BlockCarriers_drain_user3": {
        "LogicalParentIsUsers": ("INVARIANT", False, "property"),
        "UserMoveKept": ("INVARIANT", False, "property"),
        "DeletedEntryStaysDeleted": ("INVARIANT", False, "property"),
        "ReassertBound": ("INVARIANT", False, "property"),
        "NoEntryStrandedByDrain": ("INVARIANT", False, "property"),
        "NoEntryStrandedStrict": ("INVARIANT", True, "a delete that saw the winning drain of one device "
                                  "removes its carrier while a concurrent drain keeps the page live"),
        "NeverTwoDrainers": ("INVARIANT", True, "witness of the drain_user3 rows: two devices drain one entry"),
        "NeverReasserts": ("INVARIANT", True, "witness of ReassertBound"),
        "NeverQuiescentAfterUserMoveAndDrain": ("INVARIANT", True, "witness of LogicalParentIsUsers"),
    },
    "ShareBootWriteback_block_sibling_holds": {
        "SharedSubtreeReachesDisk": ("PROPERTY", False, "property"),
        "NeverContainerWritten": ("INVARIANT", True, "witness of SharedSubtreeReachesDisk"),
    },
    "PeerHeal_today": {
        "Converges": ("PROPERTY", True, PUSH_FORGOTTEN),
        "BehindTracksLag": ("INVARIANT", True, PUSH_FORGOTTEN),
        "LagDisclosed": ("PROPERTY", True, PUSH_FORGOTTEN),
    },
    "PeerHeal_heal": {
        "Converges": ("PROPERTY", False, "property"),
        "BehindTracksLag": ("INVARIANT", False, "property"),
        "LagDisclosed": ("PROPERTY", False, "property"),
        "NeverLagging": ("INVARIANT", True, "witness of Converges and BehindTracksLag"),
        "NeverBehind": ("INVARIANT", True, "witness of BehindTracksLag"),
        "NeverDisclosed": ("INVARIANT", True, "witness of LagDisclosed"),
    },
    "PeerHeal_clearearly": {
        "BehindTracksLag": ("INVARIANT", True, "planted bug: a failed retry clears behind"),
        "Converges": ("PROPERTY", True, "planted bug: a failed retry clears behind"),
    },
    "ShareStopWorkers_today": {
        "QuarantineHolds": ("INVARIANT", True, SHARE_WORKER_OUTLIVES_STOP),
        "CorruptNeverLoads": ("INVARIANT", True, SHARE_WORKER_OUTLIVES_STOP),
        "NoWriteAfterStop": ("INVARIANT", True, SHARE_WORKER_OUTLIVES_STOP),
        "NoWorkerWriteAfterStop": ("INVARIANT", True, SHARE_WORKER_OUTLIVES_STOP),
        "NoKickWriteAfterStop": ("INVARIANT", True, "known defect: a stopped session's kick-sync "
                                 "saves the snapshot (" + SHARE_STOP_ENTRY + ")"),
        "NoSidecarWriteAfterStop": ("INVARIANT", True, "known defect: a stopped session's "
                                    "advertiser admits a peer and writes the roster sidecar ("
                                    + SHARE_STOP_ENTRY + ")"),
        "PortFreeAtBoot": ("INVARIANT", True, "known defect: a stopped session's advertiser holds "
                           "the share's port, so the next boot binds another (" + SHARE_STOP_ENTRY
                           + ")"),
        "NoAcceptedEditLostAtStop": ("INVARIANT", True, "known defect: a stop returns with an "
                                     "accepted edit still in the worker's debounce"),
    },
    "ShareStopWorkers_abort": {
        "NoWriteAfterStop": ("INVARIANT", True, "planted bug: an aborted worker's running write "
                             "lands after the stop returned"),
        "NoAcceptedEditLostAtStop": ("INVARIANT", True, "planted bug: the abort drops a pending "
                                     "commit"),
    },
    "ShareStopWorkers_fixed": {
        "NoWriteAfterStop": ("INVARIANT", False, "property"),
        "QuarantineHolds": ("INVARIANT", False, "property"),
        "CorruptNeverLoads": ("INVARIANT", False, "property"),
        "NoAcceptedEditLostAtStop": ("INVARIANT", False, "property"),
        "PortFreeAtBoot": ("INVARIANT", False, "property"),
        "NeverQuarantined": ("INVARIANT", True, "witness of QuarantineHolds"),
        "NeverCorruptBoot": ("INVARIANT", True, "witness of CorruptNeverLoads"),
        "NeverStoppedAfterEdit": ("INVARIANT", True, "witness of NoWriteAfterStop and "
                                  "NoAcceptedEditLostAtStop"),
        "NeverWriteAfterEdit": ("INVARIANT", True, "witness of NoAcceptedEditLostAtStop"),
        "NeverKickWrite": ("INVARIANT", True, "witness of NoWriteAfterStop for the kick-sync"),
        "NeverAdmitted": ("INVARIANT", True, "witness of NoWriteAfterStop for the advertiser"),
        "NeverRebooted": ("INVARIANT", True, "witness of PortFreeAtBoot"),
    },
}
# spec config with one rule of the file sync off -> the property that it violates: the rule is needed
FILE_SYNC_REDS = {
    "FileCopyBase_b21noAddedStays": ("PROPERTY", "HolonKept", "AddedStays = FALSE"),
    "FileCopyBase_b21noEqual": ("PROPERTY", "PastedKept", "Equal = FALSE"),
    "FileCopyBase_b21noOldNote": ("PROPERTY", "PastedKept", "OldNote = FALSE"),
    "FileCopyBase_b21noOlds": ("PROPERTY", "HolonKept", "Olds = FALSE"),
    "FileCopyBase_b21undonoEach": ("PROPERTY", "HolonKept", "Each = FALSE"),
    "FileCrash_all1b121noEqualLook": ("INVARIANT", "NoLoss", "EqualLook = FALSE"),
    "FileCrash_all1b121noMarked": ("INVARIANT", "NoLoss", "Marked = FALSE"),
    "FileCrash_all1b201noIntent": ("PROPERTY", "OnlyTyped", "Intent = FALSE"),
    "FileCrash_all1b210noBothGone": ("INVARIANT", "NoLoss", "BothGone = 'today'"),
    "FileCrash_all1b210noOnlyGone": ("INVARIANT", "NoLoss", "BothGone = 'each'"),
    "FileCrash_all1b211latenoOpenCounts": ("INVARIANT", "NoLoss", "OpenCounts = FALSE"),
    "FileCrash_back_no_IntentVersion": ("INVARIANT", "NoLoss", "IntentVersion = FALSE"),
    "FileCrash_back_no_KnowsOlder": ("INVARIANT", "NoLoss", "KnowsOlder = FALSE"),
    "FileCrash_no_FileCAS": ("INVARIANT", "NoLoss", "FileCAS = FALSE"),
    "FileCrash_no_SavedFirst": ("INVARIANT", "NoLoss", "SavedFirst = FALSE"),
    "FileCrash_no_StampLate": ("INVARIANT", "NothingWaits", "StampLate = FALSE"),
    "FileCrash_no_StoreCAS": ("INVARIANT", "NoLoss", "StoreCAS = FALSE"),
    "FileCrash_und1b20today": ("PROPERTY", "WholeKept", "RecRule = 'today'"),
    "FileCrash_und2b11early": ("PROPERTY", "WholeKept", "RecRule = 'early'"),
    "FileHang_n1b11noMarksHang": ("PROPERTY", "StaysGone", "MarksHang = FALSE"),
    "FileHang_n1b11strictnoLateTakes": ("PROPERTY", "StaysGone", "LateTakes = FALSE"),
    "FileHang_n1b12strictnoLateCloses": ("INVARIANT", "NoLoss", "LateCloses = FALSE"),
    "FileHang_n2b11noKnowsText": ("PROPERTY", "StaysGone", "KnowsText = FALSE"),
    "FileHang_n2b12noRefusedMark": ("PROPERTY", "StaysGone", "RefusedMark = FALSE"),
    "FileMoveSeen_movenoFollows": ("INVARIANT", "LostInOrder", "EditFollows = FALSE"),
    "FileMove_hid1b020no": ("INVARIANT", "HiddenKept", "HiddenBack = 'no'"),
    "FileMove_hid1b021record": ("INVARIANT", "HiddenKept", "HiddenBack = 'record'"),
    "FileMove_late1b020noLateCheck": ("PROPERTY", "NotRebornLate", "LateCheck = FALSE"),
    "FileMove_noChecked": ("INVARIANT", "NoLoss", "Checked = FALSE"),
    "FileMove_noCopyNoBase": ("INVARIANT", "NoLoss", "CopyNoBase = FALSE"),
    "FileMove_noCopyRecorded": ("INVARIANT", "NoLoss", "CopyRecorded = FALSE"),
    "FileMove_noIntent": ("INVARIANT", "NoLoss", "Intent = FALSE"),
    "FileMove_noLastOne": ("INVARIANT", "NoLoss", "LastOne = FALSE"),
    "FileMove_noMarked": ("INVARIANT", "NoLoss", "Marked = FALSE"),
    "FileMove_noOwnWaits": ("INVARIANT", "NotSplit", "OwnWaits = FALSE"),
    "FileMove_noReadAllFirst": ("INVARIANT", "NotReborn", "ReadAllFirst = FALSE"),
    "FileMove_noReadFirst": ("INVARIANT", "NoLoss", "ReadFirst = FALSE"),
    "FileMove_noSameIsCopy": ("INVARIANT", "NoLoss", "SameIsCopy = FALSE"),
    "FileMove_noSavedFirst": ("INVARIANT", "NoLoss", "SavedFirst = FALSE"),
    "FileMove_noSeeStamp": ("INVARIANT", "NoLoss", "SeeStamp = FALSE"),
    "FileMove_noUnsureKeeps": ("INVARIANT", "NoLoss", "UnsureKeeps = FALSE"),
    "FileMove_refnoBase": ("INVARIANT", "NoLoss", "RefusedBase = FALSE"),
    "FileMove_refnoFollows": ("INVARIANT", "NoLoss", "EditFollows = FALSE"),
    "FileMove_refnoNames": ("INVARIANT", "NotReborn", "RefusedNames = FALSE"),
    "FileMove_refnoOnlyNamed": ("INVARIANT", "NothingWaits", "RefusedOnlyNamed = FALSE"),
    "FileMove_refnoUnread": ("INVARIANT", "NoLoss", "RefusedUnread = FALSE"),
    "FileOpenGone_q211each": ("INVARIANT", "WaitsOnlyFor", "WhoWaits = 'each'"),
    "FileOpenGone_q211named": ("INVARIANT", "NoSecondFile", "WhoWaits = 'named'"),
    "FileOpenGone_q211noListedAfter": ("INVARIANT", "NoSecondFile", "ListedAfter = FALSE"),
    "FileOpenGone_q211noOnlyListing": ("INVARIANT", "NoSecondFile", "OnlyListing = FALSE"),
    "FileOpenGone_q211norecord": ("INVARIANT", "NoSecondFile", "WhoWaits = 'norecord'"),
    "FileOpenGone_q211noWaitNotice": ("INVARIANT", "Told", "WaitNotice = FALSE"),
    "FilePages_l1201noBasePage": ("INVARIANT", "NoLoss", "BasePage = FALSE"),
    "FilePages_l1201record": ("INVARIANT", "NotMade", "LostOrder = 'record'"),
    "FilePages_l1201store": ("INVARIANT", "NoLoss", "LostOrder = 'store'"),
    "FilePages_noOwnWaits": ("PROPERTY", "OthersAgree", "OwnWaits = FALSE"),
    "FilePages_q2000noAllRead": ("INVARIANT", "NotReborn", "AllRead = FALSE"),
    "FilePages_q2000noListedAfter": ("INVARIANT", "NotReborn", "ListedAfter = FALSE"),
    "FilePages_q2000noReadOther": ("INVARIANT", "ToldIsTrue", "ReadOther = FALSE"),
    "FilePages_q2000noStillFolder": ("INVARIANT", "NotReborn", "StillFolder = FALSE"),
    "FilePages_q2100noUnchanged": ("INVARIANT", "NoLoss", "Unchanged = FALSE"),
    "FilePages_s1110noSlowScan": ("PROPERTY", "Agrees", "SlowScan = FALSE"),
    "FilePages_s1110noWaitEnds": ("PROPERTY", "Agrees", "WaitEnds = FALSE"),
    "FilePages_twob2noOverStays": ("INVARIANT", "ReplacedStays", "OverStays = FALSE"),
    "FileParent_laternoBelowChecked": ("INVARIANT", "Tree", "BelowChecked = FALSE"),
    "FileParent_laternoChildStays": ("INVARIANT", "AsLeft", "ChildStays = FALSE"),
    "FileParent_laternoKeepsNew": ("INVARIANT", "NotTaken", "KeepsNew = FALSE"),
    "FileParent_laternoMarksOwn": ("INVARIANT", "AsLeft", "MarksOwn = FALSE"),
    "FileParent_laternoParentChecked": ("INVARIANT", "Tree", "ParentChecked = FALSE"),
    "FileParent_laternoParentWaits": ("INVARIANT", "AsLeft", "ParentWaits = FALSE"),
    "FileParent_laternoRing": ("INVARIANT", "Tree", "NoRing = FALSE"),
    "FileParent_laternoWithParent": ("INVARIANT", "ShownBelow", "WithParent = FALSE"),
    "FileParent_mlateradddelcounts": ("INVARIANT", "DeletedStays", "ChildMark = 'counts'"),
    "FileParent_mlateradddelnoChildMark": ("INVARIANT", "DeletedStays", "ChildMark = 'no'"),
    "FileParent_mlateraddnoMarkKeeps": ("INVARIANT", "NotLost", "MarkKeeps = FALSE"),
    "FileParent_two1del3noOnlyDeleted": ("INVARIANT", "DeletedSettled", "DelCloses = 'gone'"),
    "FileParent_two1delnoOpened": ("INVARIANT", "DeletedSettled", "Opened = FALSE"),
    "FileParent_two1movenoDelCloses": ("INVARIANT", "NotLost", "DelCloses = 'no'"),
    "FileSlotLooks_new22noLook": ("PROPERTY", "LastSaveWinsL", "LookAll = FALSE and LookOther = FALSE"),
    "FileSlotOrder_swapNoOldestFirst": ("PROPERTY", "LastSaveWins", "OldestFirst = FALSE"),
    "FileSlotOrder_swapNoW4": ("PROPERTY", "LastSaveWins", "W4 = FALSE"),
    "FileSlotWins_swap22noExact": ("PROPERTY", "HolonStands", "Exact = FALSE"),
    "FileSlotWins_take12fileStands": ("PROPERTY", "HolonStands", "StoreStands = FALSE"),
    "FileSlotWins_take12noFromSlot": ("PROPERTY", "LaterStands", "FromSlot = FALSE"),
    "FileSlotWins_take21noExactnoMovedOnly": ("PROPERTY", "HolonStands", "MovedOnly = FALSE"),
    "FileSlot_go220NoOldMoves": ("PROPERTY", "NoComeBack", "OldMoves = FALSE"),
    "FileSlot_takeNoAppend": ("INVARIANT", "NoLoss", "Append = FALSE"),
    "FileSlot_takeNoOExcl": ("INVARIANT", "NoLoss", "OExcl = FALSE"),
    "FileSlot_takeNoOneSave": ("INVARIANT", "NoLoss", "OneSave = FALSE"),
    "FileSlot_takeNoOwnOld": ("INVARIANT", "NoLoss", "OwnOld = FALSE"),
    "FileSlot_takeNoSlotKeeps": ("INVARIANT", "NoLoss", "SlotKeeps = FALSE"),
    "FileSlot_takeNoSlotLast": ("INVARIANT", "NoLoss", "SlotLast = FALSE"),
    "FileSlot_takeNoW1": ("INVARIANT", "NoNeedlessCopy", "W1 = FALSE"),
    "FileSlot_takeNoW2": ("INVARIANT", "NoLoss", "W2 = FALSE"),
    "FileSlot_takeNoW3": ("INVARIANT", "NoLoss", "W3 = FALSE"),
    "FileSlot_takeNoW6": ("INVARIANT", "NoHalfLine", "W6 = FALSE"),
    "FileSlot_takeNoW7": ("INVARIANT", "NoLoss", "W7 = FALSE"),
    "FileSlot_takeNoW8": ("INVARIANT", "NoLoss", "W8 = FALSE"),
}
# the same bounds with all rules on -> the properties that hold
FILE_SYNC_HOLDS = {
    "FileCopyBase_b21": {"PROPERTY": "HolonKept PastedKept TakenOut Silent OneSide NoNeedlessNote"},
    "FileCopyBase_b21undo": {"PROPERTY": "HolonKept PastedKept TakenOut Silent OneSide NoNeedlessNote"},
    "FileCrash_all1b121": {"INVARIANT": "NoLoss NothingWaits"},
    "FileCrash_all1b201": {"PROPERTY": "OnlyTyped"},
    "FileCrash_all1b210": {"INVARIANT": "NoLoss NothingWaits"},
    "FileCrash_all1b211late": {"INVARIANT": "NoLoss NothingWaits"},
    "FileCrash_back": {"INVARIANT": "NoLoss"},
    "FileCrash_crash": {"INVARIANT": "NoLoss NothingWaits"},
    "FileCrash_und1b20whole": {"PROPERTY": "WholeKept"},
    "FileCrash_und2b11whole": {"PROPERTY": "WholeKept"},
    "FileHang_n1b11noLateTakes": {"INVARIANT": "NoLoss Agree", "PROPERTY": "StaysGone"},
    "FileHang_n1b11strict": {"INVARIANT": "NoLoss Agree", "PROPERTY": "StaysGone"},
    "FileHang_n1b12strict": {"INVARIANT": "NoLoss Agree", "PROPERTY": "StaysGone"},
    "FileHang_n2b11noLateTakes": {"INVARIANT": "NoLoss Agree", "PROPERTY": "StaysGone"},
    "FileHang_n2b12strict": {"INVARIANT": "NoLoss Agree", "PROPERTY": "StaysGone"},
    "FileMoveSeen_move": {"INVARIANT": "LostInOrder"},
    "FileMove_hid1b020mark": {"INVARIANT": "NoLoss NothingWaits NotReborn OneHome HiddenKept"},
    "FileMove_hid1b021mark": {"INVARIANT": "NoLoss NothingWaits NotReborn OneHome HiddenKept"},
    "FileMove_late1b020": {"INVARIANT": "NoLoss NothingWaits NotReborn OneHome", "PROPERTY": "NotRebornLate"},
    "FileMove_one": {"INVARIANT": "NoLoss NothingWaits NotReborn OneHome"},
    "FileMove_own": {"INVARIANT": "NoLoss NothingWaits NotReborn OneHome TwoLines NotSplit"},
    "FileMove_ref": {"INVARIANT": "NoLoss NothingWaits NotReborn OneHome"},
    "FileOpenGone_q111rests": {"PROPERTY": "Rests"},
    "FileOpenGone_q211": {"INVARIANT": "NoSecondFile WordKept WordArrives Told WaitsOnlyFor Agrees"},
    "FilePages_l1201going": {"INVARIANT": "NoLoss NotReborn OneFilePerPage IdleScans ToldIsTrue ReplacedStays NotMade"},
    "FilePages_q2000": {"INVARIANT": "NoLoss NotReborn OneFilePerPage IdleScans ToldIsTrue ReplacedStays"},
    "FilePages_q2100": {"INVARIANT": "NoLoss NotReborn OneFilePerPage IdleScans ToldIsTrue ReplacedStays"},
    "FilePages_s1110": {"PROPERTY": "Agrees"},
    "FilePages_twob2": {"INVARIANT": "NoLoss NotReborn OneFilePerPage IdleScans ToldIsTrue ReplacedStays"},
    "FilePages_typing": {"PROPERTY": "OthersAgree"},
    "FileParent_lateradd": {"INVARIANT": "Tree NotTaken NothingWaits AsLeft NotLost ShownBelow"},
    "FileParent_latercut3": {"INVARIANT": "Tree NotTaken NothingWaits AsLeft NotLost ShownBelow"},
    "FileParent_laterdel": {"INVARIANT": "Tree NotTaken NothingWaits AsLeft NotLost ShownBelow DeletedSettled"},
    "FileParent_laterring": {"INVARIANT": "Tree NotTaken NothingWaits AsLeft NotLost ShownBelow"},
    "FileParent_mlateradd": {"INVARIANT": "Tree NotTaken NothingWaits NotLost ShownBelow DeletedStays OnlyOpenNames"},
    "FileParent_mlateradddel": {"INVARIANT": "Tree NotTaken NothingWaits NotLost ShownBelow DeletedStays OnlyOpenNames"},
    "FileParent_two1del": {"INVARIANT": "Tree NotTaken NothingWaits NotLost DeletedSettled OnlyOpenNames"},
    "FileParent_two1del3": {"INVARIANT": "Tree NotTaken NothingWaits NotLost DeletedSettled OnlyOpenNames"},
    "FileParent_two1move": {"INVARIANT": "NotLost"},
    "FileSlotLooks_new22": {"PROPERTY": "LastSaveWinsL"},
    "FileSlotLooks_new22all": {"PROPERTY": "LastSaveWinsL"},
    "FileSlotOrder_swap": {"PROPERTY": "LastSaveWins"},
    "FileSlotWins_swap22": {"INVARIANT": "NoLoss NothingWaits NoHalfLine NoNeedlessCopy", "PROPERTY": "LastSaveWins LaterStands NoComeBack HolonStands"},
    "FileSlotWins_take12": {"INVARIANT": "NoLoss NothingWaits NoHalfLine NoNeedlessCopy", "PROPERTY": "LastSaveWins LaterStands NoComeBack HolonStands"},
    "FileSlotWins_take21noExact": {"PROPERTY": "HolonStands"},
    "FileSlot_go220": {"INVARIANT": "NoLoss NothingWaits NoHalfLine NoNeedlessCopy", "PROPERTY": "NoComeBack"},
    "FileSlot_takeOn110": {"INVARIANT": "NoLoss NothingWaits NoHalfLine NoNeedlessCopy", "PROPERTY": "NoComeBack"},
    "FileSlot_takeOn111": {"INVARIANT": "NoLoss NothingWaits NoHalfLine NoNeedlessCopy", "PROPERTY": "NoComeBack"},
}
WORK_RUNTIME |= {config: {prop: (kind, True, f"violated with {rule}")} for config, (kind, prop, rule) in FILE_SYNC_REDS.items()}
WORK_RUNTIME |= {config: {prop: (kind, False, "property") for kind, props in kinds.items() for prop in props.split()}
                 for config, kinds in FILE_SYNC_HOLDS.items()}
# more than one million states
FILE_SYNC_LARGE = (
    "FileCrash_back",
    "FileMove_one",
    "FileOpenGone_q211",
    "FilePages_q2100",
    "FilePages_twob2",
    "FileParent_two1move",
    "FileSlotLooks_new22",
    "FileSlotOrder_swap",
    "FileSlotWins_swap22",
)
# keystroke config -> property -> (TLC kind, whether TLC must find it violated,
# why). The design and world of each config are its constants (Keystroke.tla).
# A known defect names its finding in KeystrokeReport.md; a replay names its
# bug entry; a teeth row switches off the action that makes the property true.
LOST_UPDATE = ("known defect: a whole-buffer write from a buffer that has not seen an "
               "external write reverts it (KeystrokeReport.md, Findings, lost update)")
TRAILING = ("known defect: a trailing whitespace key that only the editor holds is lost "
            "when the editor converges to an external write (KeystrokeReport.md, Findings)")
SPLIT_SPACE = ("known defect: Enter after a trailing whitespace key splits past the stored "
               "text and fails (KeystrokeReport.md, Findings)")
JOIN_AHEAD = ("known defect: a key typed after Backspace-at-0 and before focus "
              "moves writes to the deleted block (KeystrokeReport.md, Findings)")
PROPS = ("NoLostKeystroke", "ExternalWriteKept", "NoClobber", "MonotoneViews")


def keystroke_rows(violated=None, witnesses=()):
    violated = violated or {}
    rows = {p: ("PROPERTY", p in violated, violated.get(p, "property")) for p in PROPS}
    for w, of in witnesses:
        rows[w] = ("INVARIANT", True, f"witness of {of}")
    return rows


def replay(entry, *props):
    return keystroke_rows({p: f"replay of {entry}" for p in props})


IS_SAFETY = {"TypeOK": "INVARIANT", "StatusDerived": "INVARIANT", "LiveIsCurrent": "INVARIANT",
             "OneGenerationPerInstance": "INVARIANT", "StaleResultsNeverMatch": "INVARIANT",
             "GenerationPerWorldMove": "INVARIANT", "OpOnlyWhenReady": "PROPERTY",
             "RefusalNamesMarking": "PROPERTY", "FailedReadBeforeReplaced": "PROPERTY"}
INTEGRATION_SUPERVISOR = {
    "IntegrationSupervisor": {p: (k, False, "property") for p, k in IS_SAFETY.items()},
    "IntegrationSupervisor_one": {**{p: (k, False, "property") for p, k in IS_SAFETY.items()},
                                  "EventuallyReady": ("PROPERTY", False, "property"),
                                  "EventuallyCleared": ("PROPERTY", False, "property"),
                                  "EventuallyLoadsCurrent": ("PROPERTY", False, "property")},
    "IntegrationSupervisor_ignores": {"OpOnlyWhenReady": ("PROPERTY", True, "teeth: the dispatcher ignores the marking")},
    "IntegrationSupervisor_async": {"StatusDerived": ("INVARIANT", True, "teeth: the status is written outside the commit")},
    "IntegrationSupervisor_keeplive": {"OneGenerationPerInstance": ("INVARIANT", True,
                                       "teeth: reload and switch_off leave Live[c]")},
}
ADVICE_RULE_WATCH = {
    "AdviceRuleWatch_holds": {
        "AdviceFollows": ("PROPERTY", False, "property"),
        **{p: ("INVARIANT", False, "property")
           for p in ("ReadyMeansBuilt", "NoDropRefused", "NoDropBesideCreate", "NoCircle", "NoFalseAlarm")},
        "NeverCancelledCreate": ("INVARIANT", True, "witness of NoDropBesideCreate"),
        "NeverParked": ("INVARIANT", True, "witness of NoCircle"),
        "NeverLateWeaver": ("INVARIANT", True, "witness of ReadyMeansBuilt"),
        "NeverAlarm": ("INVARIANT", True, "witness of NoFalseAlarm"),
        "NeverTwoEditsWait": ("INVARIANT", True, "witness of AdviceFollows"),
    },
    **{f"AdviceRuleWatch_no_{rule}": {prop: ("PROPERTY" if prop == "AdviceFollows" else "INVARIANT", True,
                                             f"teeth: the rule {rule!r} is off") for prop in props}
       for rule, props in {
           "takeaway": ("ReadyMeansBuilt",),
           "version": ("AdviceFollows",),
           "dependents": ("AdviceFollows", "NoDropRefused"),
           "mutex": ("AdviceFollows", "NoDropRefused", "NoDropBesideCreate"),
           "inorder": ("AdviceFollows", "NoDropRefused", "NoDropBesideCreate"),
           "freewait": ("AdviceFollows", "NoCircle"),
           "after": ("AdviceFollows",),
           "closed": ("AdviceFollows",),
           "stopped": ("NoFalseAlarm",),
       }.items()},
}
KEYSTROKE = {
    "Keystroke_main": keystroke_rows(witnesses=[
        ("NoStaleEcho", "NoLostKeystroke"),
        ("NoInSync", "NoLostKeystroke"), ("NoAdoptBaseline", "NoLostKeystroke"),
        ("NeverRewritten", "NoClobber"), ("PanelNeverMoves", "MonotoneViews")]),
    "Keystroke_ext": keystroke_rows({"ExternalWriteKept": LOST_UPDATE}, [
        ("ExternalNeverAdopted", "ExternalWriteKept"), ("NoConverge", "ExternalWriteKept")]),
    "Keystroke_fresh": keystroke_rows({"ExternalWriteKept": LOST_UPDATE}, [
        ("ExternalNeverAdopted", "ExternalWriteKept")]),
    "Keystroke_quiet": keystroke_rows(),
    "Keystroke_spaceext": keystroke_rows({"NoLostKeystroke": TRAILING, "MonotoneViews": TRAILING,
                                          "ExternalWriteKept": LOST_UPDATE}),
    "Keystroke_split": keystroke_rows(),
    "Keystroke_splitspace": keystroke_rows({"NoLostKeystroke": SPLIT_SPACE}),
    "Keystroke_join": keystroke_rows({"NoLostKeystroke": JOIN_AHEAD}),
    "Keystroke_birth": keystroke_rows(),
    "Keystroke_innerspace": keystroke_rows(),
    "Keystroke_teeth": {"NoLostKeystroke": ("PROPERTY", True, "teeth: no keystroke write lands")},
    "Keystroke_delta": keystroke_rows(),
    "Keystroke_deltateeth": {"ExternalWriteKept": ("PROPERTY", True, "teeth: no echo converges")},
    "Keystroke_innerteeth": {"NoLostKeystroke": ("PROPERTY", True,
                                                 "teeth: a write loses an inner whitespace key while no editor is mounted")},
    "Keystroke_r_enter": replay("2026-07-12-enter-after-typing-intermittently-creates-block",
                                "NoLostKeystroke", "NoClobber", "MonotoneViews"),
    "Keystroke_r_trailing": replay("2026-07-20-typed-trailing-space-deleted-100ms-later",
                                   "NoLostKeystroke", "MonotoneViews"),
    "Keystroke_r_noecho": replay("2026-07-21-editor-stale-buffer-clobber-new-manifestation",
                                 "NoLostKeystroke", "ExternalWriteKept"),
    "Keystroke_r_chord": replay("2026-08-11-structural-chord-flushes-focused-editor-stale",
                                "ExternalWriteKept"),
    "Keystroke_r_unordered": replay("2026-08-12-typing-through-production-fire-forget-dispatch",
                                    "NoLostKeystroke", "NoClobber", "MonotoneViews"),
    "Keystroke_r_noseq": {**replay("2026-08-17-editor-drops-external-write-with-no-write-seq",
                                   "NoLostKeystroke", "ExternalWriteKept"),
                          "NoDropNoSeq": ("INVARIANT", True, "witness: DropNoSeq is reached")},
    "Keystroke_r_detached": replay("2026-10-01-first-keystroke-into-a-slot-races-the-detached-create",
                                   "NoLostKeystroke"),
    "Keystroke_r_strip": replay("2026-10-04-slash-command-strip-drops-a-key-queued-behind-enter",
                                "NoLostKeystroke", "MonotoneViews"),
}
# liveness property -> its witness, an invariant that every config where the
# property's subject occurs violates.
LIVENESS_WITNESS = {"NoLostKeystroke": "NotTypedAndStopped", "ExternalWriteKept": "ExternalNeverAdopted"}


def with_witnesses(spec, rows):
    """Each liveness property that must hold gets its witness row on its own
    config, so a property that holds only because its subject never occurs
    fails. ExternalWriteKept is no row on a config without an external write."""
    out = dict(rows)
    if 'External = "none"' in (HERE / f"{spec}.cfg").read_text():
        dropped = out.pop("ExternalWriteKept", None)
        assert dropped is None or not dropped[1], f"{spec}: ExternalWriteKept expected violated without an external write"
    for prop, witness in LIVENESS_WITNESS.items():
        if prop in out and not out[prop][1]:
            out.setdefault(witness, ("INVARIANT", True, f"witness of {prop}"))
    return out

# net file -> (shape module, environment module, behaviour module): the
# generator writes the shape and behaviour modules; the environment is by hand.
GENERATED = {
    "crates/holon-net/nets/work-runtime.yaml": ("WorkRuntimeShape", "WorkRuntimeEnv", "WorkRuntimeNet"),
}
# net file -> why no module of it is checked in
UNGENERATED = {
    "crates/holon-net/nets/work-runtime-replay.yaml": "no property is stated about it; the generator "
    "PBT covers its constructs",
}
NETS = "crates/holon-net/nets"
# the paths of the generator crate: a change runs every spec
GENERATOR_SOURCES = ("crates/petri-workflow/src/", "crates/petri-workflow/examples/net_to_tla/",
                     "crates/petri-workflow/tests/net_to_tla.rs", "crates/petri-workflow/tests/drawn_net/",
                     "crates/petri-workflow/Cargo.toml")
# every workspace file the build of the generator and its drawn-net test reads, one path per
# line, derived by derive_generator_inputs; a change outside GENERATOR_SOURCES runs the drift check only
GENERATOR_INPUTS = HERE / "generator-inputs.txt"
# file names that cargo or rustup read wherever they lie, also before they exist
CARGO_NAMED = ("build.rs", "Cargo.toml", "Cargo.lock", "rust-toolchain", "rust-toolchain.toml")
CARGO_CONFIG_NAMED = ("config", "config.toml")
# config -> (property, net file, its text, the mutant text, why): the module
# generated from the mutant net file must violate the property.
NET_MUTANTS = {
    "WorkRuntime_l0": ("NoJobWhileStarting", "crates/holon-net/nets/work-runtime.yaml",
                         "    inhibits:\n    - Job\n    produces:\n    - Job\n    on_failure: Stalled\n",
                         "    produces:\n    - Job\n    on_failure: Stalled\n",
                         "StartJob without its inhibitor arc on Job"),
}
# liveness config -> (property, what the module lacks, the generated module
# without what the property promises): on that module TLC must find the
# property violated.
WORK_RUNTIME_TEETH = {
    "WorkRuntime_l0live": ("WaitingStarts", "StartJob never enabled", lambda net: never_enabled(net, "StartJob")),
    "WorkRuntime_l0person": ("BlockedResumes", "no mark clear on a manual firing", lambda net: without_manual_clear(net)),
}
# full model, which only --scheduled checks -> the config whose rows and teeth it has: TLC's run time grows
# with the machine load, so the gate checks smaller models or none (WorkRuntimeSpike.md, "Gate and scheduled models").
SCHEDULED = {"WorkRuntime_l0sched": "WorkRuntime_l0", "WorkRuntime_l0livesched": "WorkRuntime_l0live",
             "WorkRuntime_l0person": "WorkRuntime_l0person",
             "BlockCarriers_drain_user3": "BlockCarriers_drain_user3"}
SCHEDULED |= {config: config for config in FILE_SYNC_LARGE}
WORK_RUNTIME |= {full: WORK_RUNTIME[rows] for full, rows in SCHEDULED.items()}
WORK_RUNTIME_TEETH |= {full: WORK_RUNTIME_TEETH[rows] for full, rows in SCHEDULED.items() if rows in WORK_RUNTIME_TEETH}
# specs whose violating returns windows.py counts by pipeline stage
WINDOWS = ["Writeback_prefix", "Writeback_main"]
QUINT_EXPECTED_VIOLATED = "settledReadsNewest"
# config whose INVARIANT is a red test's oracle on the fixed design -> whether
# TLC must find that oracle violated
RED_TEST_ORACLES = {
    "Writeback_through_oracle": ("RedTestOracle", True),
    "Keystroke_oracle_whole": ("ExtStaysStored", True),
    "Keystroke_oracle_delta": ("ExtStaysStored", False),
    "Keystroke_oracle_spacetrim": ("SpaceStaysInEditor", True),
    "Keystroke_oracle_spacekeep": ("SpaceStaysInEditor", False),
    "Keystroke_oracle_splittrim": ("SplitLands", True),
    "Keystroke_oracle_splitkeep": ("SplitLands", False),
}
# config of a spec with invariants only -> invariant -> whether TLC must find
# it violated. A witness is expected violated: the state it excludes is
# reachable, so the property is not vacuous.
WITNESSES = [
    "QuietReadAfterChangeUnreached",
    "FoldNeverParked",
    "ChannelNeverHolds",
    "ConsumerNeverTakes",
    "CursorNeverApplied",
]
INVARIANT_CHECKS = {
    "HomeBySettle_flag": {INVARIANT: True},
    "HomeBySettle_through": {INVARIANT: False, **{w: True for w in WITNESSES}},
}

TLC_HOLDS, TLC_DEADLOCK, TLC_SAFETY, TLC_LIVENESS = 0, 11, 12, 13
# row key -> time limit in seconds of a violated row whose complete search does not finish: TLC simulates
# it instead, with one worker, because with more workers the seed does not fix the trace. A run that
# reaches the limit before the violation is "not reached", a mismatch.
SIMULATED = {"BlockCarriers_drain_user3.NoEntryStrandedStrict": 1800}
SIMULATION = ("-simulate", "-depth", "60", "-seed", "1670")

# Reader isolation during a take (ReaderIsolation*.tla). A row:
# (label, cfg, Case or None, kind, names, expected), where expected is
# "holds" or the text TLC prints for the violation it must find.
RI_INVARIANTS = ["TypeOK", "I1Exclusive", "I2Dependency", "I3CommitWait", "I4TakeCommits",
                 "I5TakeFails", "I6Sound", "FactSound", "I7Disclosure", "I7NoStaleCondition"]
RI_LIVENESS = ["ReleasedUnlessParked", "ReleasedWhenResolved", "QuiesceEnds", "StaleReleased"]
RI_CASES = {
    "held_token_superseded_by_a_write": "case_reader",
    "absent_read_then_written_and_taken": "case_reader",
    "dirty_absent_read_records_before_the_taker_fails": "case_reader",
    "read_of_a_token_written_during_a_take": "case_reader",
    "run_state_read_then_the_run_starts": "case_running",
    "fact_into_fifo_appended_behind_head": "case_fifo_reader_fact",
    "fifo_append_behind_the_read_head": "case_fifo_reader",
    "read_then_taken_taker_runs": "case_reader",
    "read_then_taken_taker_done": "case_reader",
    "read_then_taken_taker_fails": "case_reader",
    "read_while_taken_taker_done": "case_reader",
    "read_while_taken_taker_fails": "case_reader",
    "read_while_taken_taker_retries": "case_reader",
    "present_fifo_read_whose_held_front_goes_back": "case_fifo",
    "a_stale_reader_puts_no_fact_over_the_restored_token": "case_fact",
    "reader_waits_on_a_parked_take_verify": "case_reader",
    "reader_waits_on_a_parked_take_drop": "case_reader",
    "reader_waits_on_a_parked_take_retry_then_fails": "case_reader",
    "a_wait_condition_goes_when_the_reader_fails": "case_reader",
    "a_reader_stale_by_a_write_is_not_held": "case_reader",
}


def violated(name):
    return f"Invariant {name} is violated"


TEMPORAL_VIOLATED = "Temporal properties were violated"
RI_ROWS = (
    [(f"{d}.invariants", f"ReaderIsolation_{d}", None, "INVARIANT", RI_INVARIANTS, "holds")
     for d in ["single", "register", "fifo", "fact", "purefact", "tworows", "twosubjects", "wide"]]
    + [(f"{d}.{p}", f"ReaderIsolation_{d}", None, "PROPERTY", [p], "holds")
       for d in ["singlelive", "registerlive", "fifolive", "factlive"] for p in RI_LIVENESS]
    + [(f"{d}.{w}", f"ReaderIsolation_{d}", None, "INVARIANT", [w], violated(w))
       for d, ws in [
           ("single", ["NeverHeldToken", "NeverEdge", "NeverHeldReader", "NeverDoneAfterItsTakeCommitted",
                       "NeverStaleByRestore", "NeverDoneRecord", "NeverWaitsParked", "NeverCondition",
                       "NeverHeldStale"]),
           ("fifo", ["NeverEdge", "NeverStaleByRestore"]),
           ("fact", ["NeverFactRefused", "NeverFactLanded"]),
           ("tworows", ["NeverStaleByRestore", "NeverFactRefused"]),
           ("twosubjects", ["NeverWaitsParked"]),
       ] for w in ws]
    + [
        ("singlelive.ReleasedWithoutResolve", "ReaderIsolation_singlelive", None, "PROPERTY",
         ["ReleasedWithoutResolve"], TEMPORAL_VIOLATED),
        ("oldcond.I7NoStaleCondition", "ReaderIsolation_oldcond", None, "INVARIANT",
         ["I7NoStaleCondition"], violated("I7NoStaleCondition")),
        ("holdfirstlive.StaleReleased", "ReaderIsolation_holdfirstlive", None, "PROPERTY",
         ["StaleReleased"], TEMPORAL_VIOLATED),
        ("staleatrecordlive.StaleReleased", "ReaderIsolation_staleatrecordlive", None, "PROPERTY",
         ["StaleReleased"], TEMPORAL_VIOLATED),
        ("nowait.I6Sound", "ReaderIsolation_nowait", None, "INVARIANT", ["I6Sound"], violated("I6Sound")),
        ("nostale.I5TakeFails", "ReaderIsolation_nostale", None, "INVARIANT", ["I5TakeFails"],
         violated("I5TakeFails")),
        ("nostale.I6Sound", "ReaderIsolation_nostale", None, "INVARIANT", ["I6Sound"], violated("I6Sound")),
        ("noadvance.I4TakeCommits", "ReaderIsolation_noadvance", None, "INVARIANT", ["I4TakeCommits"],
         violated("I4TakeCommits")),
        ("keepedge.deadlock", "ReaderIsolation_keepedge", None, "INVARIANT", ["TypeOK"], "Deadlock reached"),
        ("keepedgelive.ReleasedUnlessParked", "ReaderIsolation_keepedgelive", None, "PROPERTY",
         ["ReleasedUnlessParked"], TEMPORAL_VIOLATED),
        ("nocond.I7Disclosure", "ReaderIsolation_nocond", None, "INVARIANT", ["I7Disclosure"],
         violated("I7Disclosure")),
        ("oldtrace.QuiesceEnds", "ReaderIsolation_oldtrace", None, "PROPERTY", ["QuiesceEnds"],
         TEMPORAL_VIOLATED),
        ("answers.production", "ReaderIsolationAnswers_production", None, "INVARIANT",
         ["OneEffectPerAsk"], "holds"),
        ("answers.production.NoAskAnswered", "ReaderIsolationAnswers_production", None, "INVARIANT",
         ["NoAskAnswered"], violated("NoAskAnswered")),
        ("answers.testnet", "ReaderIsolationAnswers_testnet", None, "INVARIANT",
         ["OneEffectPerAsk"], violated("OneEffectPerAsk")),
        ("case.read_of_a_token_written_during_a_take.wide", "ReaderIsolation_case_reader_wide",
         "read_of_a_token_written_during_a_take", "INVARIANT", ["CaseHolds"], violated("CaseHolds")),
    ]
    + [(f"case.{c}", f"ReaderIsolation_{net}", c, "INVARIANT", ["CaseHolds"] + RI_INVARIANTS[3:], "holds")
       for c, net in RI_CASES.items()]
    + [(f"case.{c}.end", f"ReaderIsolation_{net}", c, "INVARIANT", ["ScriptNeverEnds"],
        violated("ScriptNeverEnds"))
       for c, net in RI_CASES.items()]
    + [
        ("supersede.version", "ReaderIsolationSupersede_version", "free", "INVARIANT",
         ["NoRevive", "I6Sound"], "holds"),
        ("supersede.slot", "ReaderIsolationSupersede_slot", "free", "INVARIANT", ["NoRevive"],
         violated("NoRevive")),
        ("supersede.slot.I6Sound", "ReaderIsolationSupersede_slot", "free", "INVARIANT", ["I6Sound"],
         violated("I6Sound")),
        ("case.superseded_token_stays_out_after_the_newer_one_is_consumed.slot",
         "ReaderIsolationSupersede_slot", "superseded_token_stays_out_after_the_newer_one_is_consumed",
         "INVARIANT", ["CaseHolds"], violated("CaseHolds")),
    ]
    + [(f"supersede.version.{w}", "ReaderIsolationSupersede_version", "free", "INVARIANT", [w], violated(w))
       for w in ["NeverRestored", "NeverStale", "NeverNotStale"]]
    + [(f"case.{c}{end}", "ReaderIsolationSupersede_version", c, "INVARIANT", props, expected)
       for c in ["superseded_token_stays_out_when_a_later_take_holds_the_newer_one",
                 "superseded_token_stays_out_after_the_newer_one_is_consumed"]
       for end, props, expected in [("", ["CaseHolds", "NoRevive", "I6Sound"], "holds"),
                                    (".end", ["ScriptNeverEnds"], violated("ScriptNeverEnds"))]]
    + [(f"idle.{d}", f"ReaderIsolationIdle_{d}", None, "INVARIANT", ["IdleRule", "I6Sound"], "holds")
       for d in ["narrow_off", "narrow_on", "absent_on"]]
    + [(f"idle.{d}.IdleRule", f"ReaderIsolationIdle_{d}", None, "INVARIANT", ["IdleRule"], violated("IdleRule"))
       for d in ["wide_off", "wide_on", "absent_off"]]
    + [(f"idle.{d}.I6Sound", f"ReaderIsolationIdle_{d}", None, "INVARIANT", ["I6Sound"], "holds")
       for d in ["wide_off", "wide_on", "absent_off"]]
    + [(f"idle.{d}.NeverAnswered", f"ReaderIsolationIdle_{d}", None, "INVARIANT", ["NeverAnswered"],
        violated("NeverAnswered"))
       for d in ["narrow_on", "absent_on"]]
    + [
        ("fifoask.d", "ReaderIsolationFifoAsk_d", None, "INVARIANT", ["AskConsumesWhatItSaw"], "holds"),
        ("fifoask.current", "ReaderIsolationFifoAsk_current", None, "INVARIANT", ["AskConsumesWhatItSaw"],
         violated("AskConsumesWhatItSaw")),
        ("fifoask.b", "ReaderIsolationFifoAsk_b", None, "INVARIANT", ["AskConsumesWhatItSaw"],
         violated("AskConsumesWhatItSaw")),
        ("fifoask.d.WorkSettlesWhenResolved", "ReaderIsolationFifoAsk_d", None, "PROPERTY",
         ["WorkSettlesWhenResolved"], "holds"),
        ("fifoask.d.WorkSettles", "ReaderIsolationFifoAsk_d", None, "PROPERTY", ["WorkSettles"],
         TEMPORAL_VIOLATED),
        ("fifoask.dnomark.WorkSettlesWhenResolved", "ReaderIsolationFifoAsk_dnomark", None, "PROPERTY",
         ["WorkSettlesWhenResolved"], TEMPORAL_VIOLATED),
        ("fifoask.dnomech.WorkSettlesWhenResolved", "ReaderIsolationFifoAsk_dnomech", None, "PROPERTY",
         ["WorkSettlesWhenResolved"], TEMPORAL_VIOLATED),
    ]
    + [(f"fifoask.d.{w}", "ReaderIsolationFifoAsk_d", None, "INVARIANT", [w], violated(w))
       for w in ["NeverDone", "NeverWaitsParked"]]
    + [(f"waitgraph.{d}", f"ReaderIsolationWaitGraph_{d}", None, "INVARIANT", ["TypeOK", "NoWaitCycle"],
        "holds")
       for d in ["ring2", "ring3"]]
    + [(f"waitgraph.{d}.{w}", f"ReaderIsolationWaitGraph_{d}", None, "INVARIANT", [w], violated(w))
       for d in ["ring2", "ring3"] for w in ["NeverCrossEdge", "NeverHeld"]]
)


class ToolError(Exception):
    pass


class Anchor(NamedTuple):
    path: str
    function: str
    spec: str
    line: int


MODELS_ANCHOR = re.compile(r"(?<![\w./-])([\w./-]+\.rs):(\w+(?:::\w+)*)")
DEPENDS = re.compile(r"\bEXTENDS\s+(\w+(?:\s*,\s*\w+)*)|\bINSTANCE\s+(\w+)")
# a change to these files of the spec folder runs every config
RUNNERS = ("run.py", "tlc.py")
# module -> the files of the spec folder besides its .tla that its checks read
EXTRA_FILES = {"Writeback": ("Writeback.qnt", "windows.py")}
SKIP_MESSAGE = "SKIP: no modelled file touched"
DRIFT_ONLY = "drift check only"


def modelled_files(specs_dir: Path) -> set[Anchor]:
    """The `path:function` anchors of every `Models:` comment in the specs: the
    comment from the `Models:` line to the end of its block of `\\*` lines. Raises
    ToolError for an anchor whose file or function is missing, naming the spec line."""
    anchors = set()
    for tla in sorted(specs_dir.glob("*.tla")):
        lines = tla.read_text().splitlines()
        for i, line in enumerate(lines):
            if not line.lstrip().startswith("\\*") or "Models:" not in line:
                continue
            end = i + 1
            while end < len(lines) and lines[end].lstrip().startswith("\\*"):
                end += 1
            found = MODELS_ANCHOR.findall(line.split("Models:", 1)[1] + "\n" + "\n".join(lines[i + 1:end]))
            if not found:
                raise ToolError(f"{tla.name}:{i + 1}: `Models:` names no <file>.rs:<function>")
            for path, function in found:
                anchors.add(Anchor(path, function, tla.name, i + 1))
    for a in anchors:
        where = f"{a.spec}:{a.line}: {a.path}:{a.function}"
        if not Path(a.path).is_file():
            raise ToolError(f"{where}: file {a.path} does not exist")
        name = a.function.split("::")[-1]
        if not re.search(rf"\bfn\s+{name}\b", Path(a.path).read_text()):
            raise ToolError(f"{where}: no `fn {name}` in {a.path}")
    return anchors


def path_reason(path: str, anchors: set[Anchor], build_inputs: set[str], folder: str) -> str | None:
    """`RUN: <why>` when a change to `path` runs the specs or, marked DRIFT_ONLY, the drift check alone."""
    if path == folder + GENERATOR_INPUTS.name:
        return f"RUN: {path} lists the build inputs of the net-to-TLA+ generator ({DRIFT_ONLY})"
    if path.startswith(folder):
        return f"RUN: {path} is in {folder}"
    if path.startswith(NETS + "/"):
        return f"RUN: {path} is a net file"
    if path.startswith(GENERATOR_SOURCES):
        return f"RUN: {path} is a source of the net-to-TLA+ generator"
    for a in sorted(anchors):
        if a.path == path:
            return f"RUN: {path} is modelled by {a.spec}:{a.line} ({a.function})"
    if path in build_inputs:
        return f"RUN: {path} is a build input of the net-to-TLA+ generator ({DRIFT_ONLY})"
    p = PurePosixPath(path)
    if p.name in CARGO_NAMED or (p.name in CARGO_CONFIG_NAMED and p.parent.name == ".cargo"):
        return f"RUN: {path} is a file cargo or rustup reads by its name ({DRIFT_ONLY})"
    return None


class Reach(NamedTuple):
    files: frozenset[str]
    prefixes: tuple[str, ...]
    anchored: bool


def spec_reach(specs_dir: Path, folder: str, anchors: set[Anchor]) -> dict[str, Reach]:
    """config -> the files and path prefixes whose change runs it: its cfg, the modules it EXTENDS or
    INSTANCEs (transitively) with their EXTRA_FILES and `Models:` anchors, and the net files and generator
    sources of a generated module among them. A config whose modules anchor nothing is not `anchored`."""
    local = {tla.stem: tla.read_text() for tla in specs_dir.glob("*.tla")}
    generated = {m for row in GENERATED.values() for m in row}
    reach = {}
    for cfg in sorted(specs_dir.glob("*.cfg")):
        module = cfg.stem.split("_")[0]
        if module not in local:
            raise ToolError(f"{cfg.name}: no module {module}.tla in {specs_dir}")
        mods = module_closure(local, module)
        code = {a.path for a in anchors if a.spec[:-len(".tla")] in mods}
        prefixes = (NETS + "/", *GENERATOR_SOURCES) if mods & generated else ()
        files = {folder + cfg.name, *(f"{folder}{m}.tla" for m in mods),
                 *(folder + f for m in mods for f in EXTRA_FILES.get(m, ())), *code}
        reach[cfg.stem] = Reach(frozenset(files), prefixes, bool(code or prefixes))
    return reach


def module_closure(local: dict[str, str], root: str) -> set[str]:
    """`root` and every module it EXTENDS or INSTANCEs, transitively, given the texts of the folder's modules.
    A module not in the folder (a standard module, or one a change deletes) is in the set but uses nothing."""
    mods, todo = set(), [root]
    while todo:
        if (m := todo.pop()) not in mods:
            mods.add(m)
            todo += [n.strip() for e, i in DEPENDS.findall(local.get(m, "")) for n in (e.split(",") if e else [i])]
    return mods


def tlc_modules(local: dict[str, str], root: str) -> dict[str, str]:
    """file name -> text of the modules of the folder that a TLC run of `root` reads."""
    return {f"{m}.tla": local[m] for m in module_closure(local, root) if m in local}


def select(changed: list[str], specs_dir: Path, folder: str) -> dict[str, str]:
    """config -> the first changed path that runs it. RUNNERS run every config; a config that is not
    anchored runs on every modelled path (a `Models:` anchor of any spec, a net file, a generator source)."""
    anchors = modelled_files(specs_dir)
    reach = spec_reach(specs_dir, folder, anchors)
    modelled = {a.path for a in anchors}
    picked = {}
    for path in changed:
        # the tree after the change cannot tell whether a deleted code file was a `Models:` anchor
        is_modelled = (path in modelled or path.startswith((NETS + "/", *GENERATOR_SOURCES))
                       or (path.endswith(".rs") and not Path(path).exists()))
        for config, r in reach.items():
            if (path in {folder + f for f in RUNNERS} or path in r.files or path.startswith(r.prefixes)
                    or (not r.anchored and is_modelled)):
                picked.setdefault(config, path)
    return picked


def read_changed(changed_file: Path) -> list[str]:
    """A missing or unreadable list is an error."""
    try:
        return [p for p in changed_file.read_text().splitlines() if p.strip()]
    except OSError as e:
        raise ToolError(f"changed-paths file {changed_file}: {e}")


def touch_reason(changed_file: Path) -> str:
    """`RUN: <why>` for the first path that runs a config, else the DRIFT_ONLY reason of the first such
    path, else a `SKIP: <why>` message. A readable list without a path is a clean tree."""
    changed = read_changed(changed_file)
    if not changed:
        return "SKIP: no changed path"
    anchors = modelled_files(HERE)
    build_inputs = set(GENERATOR_INPUTS.read_text().split())
    folder = spec_folder()
    running = set(select(changed, HERE, folder).values())
    reasons = [r for path in changed if (r := path_reason(path, anchors, build_inputs, folder))
               and (path in running or r.endswith(f"({DRIFT_ONLY})"))]
    if not reasons:
        return SKIP_MESSAGE
    return next((r for r in reasons if not r.endswith(f"({DRIFT_ONLY})")), reasons[0])


def spec_folder() -> str:
    return HERE.relative_to(Path.cwd().resolve()).as_posix() + "/"


def require_java():
    """The java on PATH, which the generator PBT starts for SANY."""
    if shutil.which("java") is None:
        raise ToolError(f"java not found on PATH={os.environ.get('PATH', '')}")


def tla_jar() -> Path:
    if os.environ.get("TLA2TOOLS_JAR"):
        jar = Path(os.environ["TLA2TOOLS_JAR"])
        if not jar.is_file():
            raise ToolError(f"TLA2TOOLS_JAR={jar} is not a file")
        return jar
    jar = TOOLS / "tla2tools-1.7.4.jar"
    if not jar.is_file():
        TOOLS.mkdir(parents=True, exist_ok=True)
        with urllib.request.urlopen(JAR_URL) as response:
            data = response.read()
        digest = hashlib.sha256(data).hexdigest()
        if digest != JAR_SHA256:
            raise ToolError(f"{JAR_URL} has sha256 {digest}, expected {JAR_SHA256}")
        jar.write_bytes(data)
    return jar


def quint_bin() -> Path:
    if os.environ.get("QUINT"):
        quint = Path(os.environ["QUINT"])
        if not quint.is_file():
            raise ToolError(f"QUINT={quint} is not a file")
        return quint
    quint = TOOLS / "node_modules/.bin/quint"
    if not quint.is_file():
        TOOLS.mkdir(parents=True, exist_ok=True)
        done = subprocess.run(
            ["npm", "install", "--prefix", str(TOOLS), "--no-fund", "--no-audit", QUINT_PACKAGE]
        )
        if done.returncode != 0 or not quint.is_file():
            raise ToolError(f"npm install {QUINT_PACKAGE} failed ({done.returncode})")
    return quint


def number(pattern, text, log):
    found = re.findall(pattern, text)
    if not found:
        raise ToolError(f"{log}: no match for {pattern!r}")
    return int(found[-1].replace(",", ""))


class Row(NamedTuple):
    key: str
    config: str
    case: str | None
    kind: str
    names: tuple[str, ...]
    # "holds", "violated", or the text TLC must print for the violation
    expected: str
    why: str


def all_rows() -> list[Row]:
    """Every property check of every table, one row per reported result."""
    out = [Row(f"{spec}.{prop}", spec, None, "PROPERTY" if prop in TEMPORAL else "INVARIANT", (prop,),
               "violated" if prop in expected else "holds", "settle property")
           for spec, expected in EXPECTED.items() for prop in PROPERTIES]
    out += [Row(f"{spec}.{oracle}", spec, None, "INVARIANT", (oracle,), "violated" if v else "holds", "red test oracle")
            for spec, (oracle, v) in RED_TEST_ORACLES.items()]
    out += [Row(f"{spec}.{inv}", spec, None, "INVARIANT", (inv,), "violated" if v else "holds", "invariant")
            for spec, invariants in INVARIANT_CHECKS.items() for inv, v in invariants.items()]
    out += [Row(f"ReaderIsolation.{label}", cfg, case, kind, tuple(names), expected, "reader isolation")
            for label, cfg, case, kind, names, expected in RI_ROWS]
    keystroke = {spec: with_witnesses(spec, r) for spec, r in KEYSTROKE.items()}
    out += [Row(f"{spec}.{prop}", spec, None, kind, (prop,), "violated" if v else "holds", why)
            for spec, props in {**WORK_RUNTIME, **INTEGRATION_SUPERVISOR,
                                **ADVICE_RULE_WATCH, **keystroke}.items() for prop, (kind, v, why) in props.items()]
    keys = [r.key for r in out]
    assert len(keys) == len(set(keys)), sorted(k for k in keys if keys.count(k) > 1)
    return out


def tlc_runs(selected: list[Row]) -> list[tuple[str, list[Row]]]:
    """(run name, rows): the rows expected to hold of one config and case share one run; each row
    expected violated runs alone, as TLC stops at the first violation."""
    runs = {}
    for r in selected:
        name = r.key if r.expected != "holds" else ".".join(p for p in (r.config, r.case, "holds") if p)
        runs.setdefault(name, []).append(r)
    return list(runs.items())


def tlc(jar, out, config, add, name, extra=(), dump=None, workers=2, limit=None):
    """(exit code, log, seconds, cached) of one TLC run of `config` with `add` appended to its cfg. The
    code is None when the run reached `limit` seconds and was killed."""
    local = {tla.stem: tla.read_text() for tla in HERE.glob("*.tla")}
    root = config.split("_")[0]
    # a fixed fingerprint function (-fp 0) keeps liveness traces reproducible
    return tlc_runner.run_tlc(jar, out, name, tlc_modules(local, root), (HERE / f"{config}.cfg").read_text() + add, root,
                              ["-workers", str(workers), "-fp", "0", *extra], dump, limit)


VIOLATED_NAME = re.compile(r"Error: (?:Invariant|Action property|Property) (\w+) is violated")


def check_run(jar, out, name, rows):
    """row -> result of one TLC run that checks every property of `rows` (one config and case), and the
    run's log and seconds. A result is "holds", "violated" for the row whose property TLC found
    violated, "violated other" for a violation that is not the one a row expects, or "not checked" for
    the other rows of a run that stopped at a violation and for every row of a run that stopped without
    naming a property (a deadlock that no row expects). TLC names no temporal property, so a temporal
    violation of a run with several temporal rows is named by a run of each alone. Liveness is checked
    once on the whole graph (-lncheck final). A TLC exit without a verdict is a ToolError. `cached`: the
    result was read from the TLC cache."""
    config, case = rows[0].config, rows[0].case
    assert all((r.config, r.case) == (config, case) for r in rows), rows
    add = f'CONSTANT Case = "{case}"\n' if case else ""
    for kind in ("INVARIANT", "PROPERTY"):
        names = [n for r in rows if r.kind == kind for n in r.names]
        if names:
            add += f"{kind} {' '.join(names)}\n"
    if name in SIMULATED:
        code, log, seconds, cached = tlc(jar, out, config, add, name, SIMULATION, workers=1, limit=SIMULATED[name])
        if code is None:
            return {r: "not reached" for r in rows}, log, seconds, cached
    else:
        code, log, seconds, cached = tlc(jar, out, config, add, name, ("-lncheck", "final"))
    text = log.read_text()
    if code == TLC_HOLDS and "No error has been found" in text:
        return {r: "holds" for r in rows}, log, seconds, cached
    # TLC's own result lines: the CMD line and the file names also hold words such as "holds"
    verdict = "\n".join(line for line in text.splitlines() if line.startswith("Error:"))
    if code not in (TLC_DEADLOCK, TLC_SAFETY, TLC_LIVENESS) or not verdict:
        raise ToolError(f"{log}: TLC exit {code} without a verdict")
    if named := VIOLATED_NAME.search(verdict):
        culprits = [r for r in rows if named.group(1) in r.names]
    elif TEMPORAL_VIOLATED in verdict:
        temporal = [r for r in rows if r.kind == "PROPERTY"]
        culprits = temporal if len(temporal) == 1 else [
            r for r in temporal if check_run(jar, out, f"{name}.{r.names[0]}", [r])[0][r] == "violated"]
    else:
        culprits = [r for r in rows if r.expected not in ("holds", "violated") and r.expected in verdict]
        if not culprits:
            print(f"{name}: TLC stopped without naming a property: {verdict.splitlines()[0]}, log {log}", flush=True)
            return {r: "not checked" for r in rows}, log, seconds, cached
    if not culprits:
        return {r: "violated other" for r in rows}, log, seconds, cached
    return {r: ("not checked" if r not in culprits
                else "violated" if r.expected in ("holds", "violated") or r.expected in verdict else "violated other")
            for r in rows}, log, seconds, cached


def check_rows(jar, out, numbers, selected: list[Row]):
    """One report line and one set of numbers per row."""
    mismatches = []
    for name, run_rows in tlc_runs(selected):
        results, log, seconds, cached = check_run(jar, out, name, run_rows)
        text = log.read_text()
        for r in run_rows:
            result = results[r]
            numbers[f"{r.key}.result"] = result
            numbers[f"{r.key}.seconds"] = f"{seconds:.1f}"
            if result == "not reached":
                print(f"{r.key}: not reached: the simulation found no violation in {SIMULATED[r.key]} s, log {log}",
                      flush=True)
                mismatches.append(f"{r.key}: expected violation not reached in {SIMULATED[r.key]} s")
                continue
            # TLC prints no state counts and no numbered trace when an initial state violates a property
            at_init = "is violated by the initial state" in text
            # a simulation counts no distinct states
            numbers[f"{r.key}.distinct_states"] = (
                0 if at_init else "simulation" if r.key in SIMULATED else number(r"([\d,]+) distinct states found", text, log))
            numbers[f"{r.key}.states_generated"] = 0 if at_init else number(
                r"The number of states generated: ([\d,]+)" if r.key in SIMULATED else r"([\d,]+) states generated",
                text, log)
            numbers[f"{r.key}.cached"] = "true" if cached else "false"
            if result == "violated":
                numbers[f"{r.key}.trace_states"] = 1 if at_init else number(r"\nState (\d+):", text, log)
            print(f"{r.key}: {result} ({r.why}), {numbers[f'{r.key}.distinct_states']} distinct states, "
                  f"{seconds:.1f} s{', cached' if cached else ''}, log {log}", flush=True)
            if result != ("holds" if r.expected == "holds" else "violated"):
                mismatches.append(f"{r.key}: {result}, expected {r.expected}")
    return mismatches


def canon():
    """The justfile's CANON build options: every compiling call takes them, so the gate builds one unit set."""
    done = subprocess.run(["just", "--justfile", str(REPO / "justfile"), "--evaluate", "CANON"],
                          capture_output=True, text=True)
    if done.returncode != 0 or not done.stdout.strip():
        raise ToolError(f"just --evaluate CANON: exit {done.returncode}: {done.stderr.strip()}")
    return shlex.split(done.stdout)


def cargo(args, log, env_extra=None):
    """Runs cargo in this repository; a failure is a ToolError naming the log."""
    cmd = ["nice", "cargo", *args]
    with open(log, "w") as f:
        f.write(f"CMD: {' '.join(cmd)}\n")
        f.flush()
        code = subprocess.run(cmd, stdout=f, stderr=subprocess.STDOUT, cwd=REPO,
                              env=dict(os.environ, **(env_extra or {}))).returncode
    if code != 0:
        raise ToolError(f"{log}: cargo exit {code}")


def generator(out):
    """The built net-to-TLA+ generator of this repository."""
    log = out / "generator-build.log"
    cargo(["build", "--locked", "-j", "2", *canon(), "--example", "net_to_tla"], log)
    target = Path(os.environ.get("CARGO_TARGET_DIR", REPO / "target"))
    return (REPO / target / "debug/examples/net_to_tla").resolve()


def derive_generator_inputs():
    """The workspace files the build of the generator and of its drawn-net test read: the
    dep-info of both binaries (sources, include_str! files), the manifests of the workspace and of
    every workspace package they depend on, the lock file, and the toolchain and cargo config
    files that dep-info does not list. Sorted, relative to the repository."""
    def run_cargo(*args):
        done = subprocess.run(["nice", "cargo", *args], capture_output=True, text=True, cwd=REPO)
        if done.returncode != 0:
            raise ToolError(f"cargo {args[0]}: exit {done.returncode}: {done.stderr.strip()}")
        return done.stdout

    meta = json.loads(run_cargo("metadata", "--format-version", "1", "--locked"))
    built = run_cargo("build", "--locked", "-j", "2", *canon(), "--example", "net_to_tla",
                      "--test", "net_to_tla", "--message-format=json")
    dep_infos = [Path(m["executable"]).with_suffix(".d") for m in map(json.loads, built.splitlines())
                 if m.get("reason") == "compiler-artifact" and m["target"]["name"] == "net_to_tla"
                 and m["executable"]]
    assert len(dep_infos) == 2, dep_infos
    root = Path(meta["workspace_root"])
    files = set()
    for info in dep_infos:
        rule = info.read_text().splitlines()[0]
        assert "\\" not in rule, f"{info}: escaped path"
        files.update(Path(os.path.normpath(root / p)) for p in rule.split(":", 1)[1].split())
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    packages = {p["id"]: p for p in meta["packages"]}
    todo = [next(i for i, p in packages.items() if p["name"] == "petri-workflow")]
    seen = set()
    while todo:
        pkg = todo.pop()
        if pkg not in seen:
            seen.add(pkg)
            todo += [d["pkg"] for d in nodes[pkg]["deps"]]
    files.update(Path(packages[i]["manifest_path"]) for i in seen if packages[i]["source"] is None)
    files.update(root / name for name in ("Cargo.toml", "Cargo.lock", "rust-toolchain.toml", ".cargo/config.toml"))
    target = Path(meta["target_directory"])
    return sorted(f.relative_to(root).as_posix() for f in files
                  if f.is_relative_to(root) and not f.is_relative_to(target))


def check_generator_inputs():
    """A mismatch when GENERATOR_INPUTS is not what the build of the generator reads, or when it
    holds a file of the generator crate outside GENERATOR_SOURCES (a crate file must run the specs)."""
    checked_in = GENERATOR_INPUTS.read_text().split()
    derived = derive_generator_inputs()
    crate_drift_only = [p for p in derived if p.startswith("crates/petri-workflow/") and not p.startswith(GENERATOR_SOURCES)]
    mismatches = []
    if checked_in != derived:
        mismatches.append(f"{GENERATOR_INPUTS.name} is not what the build reads; regenerate with "
                          f"`python3 {HERE.relative_to(REPO) / 'run.py'} --write-generator-inputs`: missing {sorted(set(derived) - set(checked_in))}, "
                          f"extra {sorted(set(checked_in) - set(derived))}")
    if crate_drift_only:
        mismatches.append(f"files of the generator crate outside GENERATOR_SOURCES: {crate_drift_only}")
    return mismatches


def generate(binary, root, net, modules, into):
    """Writes the modules of `net` (a path relative to `root`) into `into`."""
    into.mkdir(parents=True, exist_ok=True)
    shape, env, behaviour = modules
    done = subprocess.run([str(binary), net, shape, env, behaviour, str(into.resolve())],
                          capture_output=True, text=True, cwd=root)
    if done.returncode != 0:
        raise ToolError(f"net_to_tla {net}: exit {done.returncode}: {done.stderr.strip()}")


def check_generated(binary, root, out):
    """Regenerates every generated module under `root` from its net file; each
    module that differs from the checked-in one is a mismatch with its diff.
    A net file in NETS without a row is a ToolError."""
    nets = {p.relative_to(root).as_posix() for p in (root / NETS).glob("*.yaml")}
    if not nets:
        raise ToolError(f"no net file in {root / NETS}")
    unlisted = sorted(nets - GENERATED.keys() - UNGENERATED.keys())
    if unlisted:
        raise ToolError(f"net files without a GENERATED or UNGENERATED row: {', '.join(unlisted)}")
    folder = HERE.relative_to(REPO)
    mismatches = []
    for net, modules in GENERATED.items():
        fresh = out / "generated" / Path(net).stem
        generate(binary, root, net, modules, fresh)
        for module in (modules[0], modules[2]):
            checked_in = root / folder / f"{module}.tla"
            old = checked_in.read_text().splitlines(keepends=True)
            new = (fresh / f"{module}.tla").read_text().splitlines(keepends=True)
            diff = "".join(difflib.unified_diff(old, new, f"{folder}/{module}.tla", f"generated from {net}"))
            print(f"{module}: {'differs from' if diff else 'is'} the output for {net}", flush=True)
            if diff:
                regenerate = (f"cargo run -p petri-workflow --example net_to_tla -- {net} {' '.join(modules)} "
                              f"{folder}")
                mismatches.append(f"{module}.tla is not the generator output for {net}; regenerate with "
                                  f"`{regenerate}`:\n{diff}")
    return mismatches


def check_generator_pbt(jar, out):
    """The drawn-net property of the generator: SANY parses every module or the
    generator names what it cannot express."""
    require_java()
    log = out / "generator-pbt.log"
    cargo(["test", "--locked", "-j", "2", *canon(), "--test", "net_to_tla", "--", "--include-ignored",
           "--test-threads", "2", "--nocapture"], log, {"TLA2TOOLS_JAR": str(jar.resolve())})
    print(f"generator PBT: passed, log {log}", flush=True)


def check_net_mutants(jar, binary, out, numbers, configs):
    mismatches = []
    for spec, (prop, net, old, new, why) in NET_MUTANTS.items():
        if spec not in configs:
            continue
        root = out / f"mutant-{spec}"
        text = (REPO / net).read_text()
        assert text.count(old) == 1, f"{net}: the mutated text is not there once"
        (root / net).parent.mkdir(parents=True, exist_ok=True)
        (root / net).write_text(text.replace(old, new))
        generate(binary, root, net, GENERATED[net], root / "generated")
        local = {tla.stem: tla.read_text() for tla in HERE.glob("*.tla")}
        local.update({tla.stem: tla.read_text() for tla in (root / "generated").glob("*.tla")})
        code, log, _, _ = tlc_runner.run_tlc(
            jar, out, f"mutant-{spec}.{prop}", tlc_modules(local, "WorkRuntime"),
            (HERE / f"{spec}.cfg").read_text() + f"INVARIANT {prop}\n", "WorkRuntime", ["-workers", "2", "-fp", "0"])
        text = log.read_text()
        if code == TLC_HOLDS and "No error has been found" in text:
            verdict = "holds"
        elif code == TLC_SAFETY and f"Invariant {prop} is violated" in text:
            verdict = "violated"
        else:
            raise ToolError(f"{log}: TLC exit {code} without a verdict")
        numbers[f"mutant-{spec}.{prop}.result"] = verdict
        print(f"{spec}.{prop} on the net file with {why}: {verdict}, log {log}", flush=True)
        if verdict != "violated":
            mismatches.append(f"{spec}.{prop}: holds on the net file with {why}")
    return mismatches


def never_enabled(net, transition):
    """The generated module with the enabling of one auto transition FALSE."""
    autos = re.search(r"AutoTransitions == \{([^}]*)\}", net).group(1)
    assert f'"{transition}"' in autos, f"{transition} is no auto transition"
    old = f"Enabled_{transition}(s) == "
    assert net.count(old) == 1, f"no single enabling of {transition}"
    return net.replace(old, f"Enabled_{transition}(s) == FALSE /\\ ")


def without_manual_clear(net):
    """The generated module whose manual firings (Continue, Handoff) keep the
    StartJob failure mark."""
    clear = "StartJob_mark' = [StartJob_mark EXCEPT ![s] = IF StartJob_parked[s] # <<>> THEN @ ELSE FALSE]"
    assert net.count(clear) == 2, f"{net.count(clear)} manual mark clears, expected 2"
    return net.replace(clear, "StartJob_mark' = StartJob_mark")


def check_work_runtime_teeth(jar, out, numbers, configs):
    mismatches = []
    net = (HERE / "WorkRuntimeNet.tla").read_text()
    for spec, (prop, promised, toothless) in WORK_RUNTIME_TEETH.items():
        if spec not in configs:
            continue
        local = {tla.stem: tla.read_text() for tla in HERE.glob("*.tla")}
        local["WorkRuntimeNet"] = toothless(net)
        code, log, _, _ = tlc_runner.run_tlc(
            jar, out, f"teeth-{spec}.{prop}", tlc_modules(local, "WorkRuntime"),
            (HERE / f"{spec}.cfg").read_text() + f"PROPERTY {prop}\n", "WorkRuntime",
            ["-workers", "2", "-fp", "0", "-lncheck", "final"])
        text = log.read_text()
        if code == TLC_HOLDS and "No error has been found" in text:
            verdict = "holds"
        elif code == TLC_LIVENESS and "Temporal properties were violated" in text:
            verdict = "violated"
        else:
            raise ToolError(f"{log}: TLC exit {code} without a verdict")
        print(f"{spec}.{prop} with {promised}: {verdict}, log {log}", flush=True)
        if verdict != "violated":
            mismatches.append(f"{spec}.{prop}: holds with {promised}")
    return mismatches


def check_windows(jar, out, numbers, configs):
    for spec in (s for s in WINDOWS if s in configs):
        graph = (out / f"{spec}.dot").resolve()
        code, log, seconds, _ = tlc(jar, out, spec, "", f"{spec}.graph", dump=graph)
        if code != TLC_HOLDS or "No error has been found" not in log.read_text():
            raise ToolError(f"{log}: TLC state graph dump exit {code}")
        numbers[f"{spec}.graph.seconds"] = f"{seconds:.1f}"
        done = subprocess.run(
            [sys.executable, str(HERE / "windows.py"), str(graph), f"{spec}.window"],
            capture_output=True, text=True,
        )
        if done.returncode != 0:
            raise ToolError(f"windows.py {log}: {done.stderr.strip()}")
        for line in done.stdout.splitlines():
            key, value = line.split(": ")
            numbers[key] = value


def check_quint(quint, out, numbers):
    log = out / "Writeback.qnt.log"
    # a fixed fingerprint function (-fp 0) keeps liveness traces reproducible
    cmd = [
        str(quint), "run", "--invariant", QUINT_EXPECTED_VIOLATED, "--max-samples", "10000",
        "--max-steps", "30", "--seed", "1", "--verbosity", "3", str(HERE / "Writeback.qnt"),
    ]
    started = time.monotonic()
    with open(log, "w") as f:
        f.write(f"CMD: {' '.join(cmd)}\n")
        f.flush()
        code = subprocess.run(cmd, stdout=f, stderr=subprocess.STDOUT).returncode
    numbers["quint.Writeback.seconds"] = f"{time.monotonic() - started:.1f}"
    text = log.read_text()
    if code == 0 and "No violation found" in text:
        numbers["quint.Writeback.result"] = "holds"
        return [f"quint Writeback.{QUINT_EXPECTED_VIOLATED}: holds, expected violated"]
    if code != 0 and f"❌ {QUINT_EXPECTED_VIOLATED}" in text:
        numbers["quint.Writeback.result"] = "violated"
        numbers["quint.Writeback.trace_states"] = number(r"\[State (\d+)\]", text, log) + 1
        return []
    raise ToolError(f"{log}: quint exit {code} without a verdict")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", default=str(TOOLS / "logs"))
    which = parser.add_mutually_exclusive_group()
    which.add_argument("--if-touched", metavar="FILE", help="changed paths, one per line; run only when one is modelled")
    which.add_argument("--scheduled", action="store_true", help="check only the full models of SCHEDULED")
    parser.add_argument("--row", metavar="KEY", help="check only this row of the chosen configs (a key that run prints)")
    parser.add_argument("--write-generator-inputs", action="store_true", help="rewrite GENERATOR_INPUTS from the build")
    parser.add_argument("--fresh", action="store_true", help="run TLC also on a cache hit; a different verdict exits 2")
    args = parser.parse_args()
    tlc_runner.FRESH = args.fresh
    if args.write_generator_inputs:
        GENERATOR_INPUTS.write_text("".join(f"{p}\n" for p in derive_generator_inputs()))
        return
    drift_only = False
    full = set(SCHEDULED)
    configs = full if args.scheduled else {cfg.stem for cfg in HERE.glob("*.cfg")} - full
    if args.if_touched:
        try:
            reason = touch_reason(Path(args.if_touched))
            print(reason)
            if reason.startswith("SKIP:"):
                sys.exit(0)
            picked = {c: p for c, p in select(read_changed(Path(args.if_touched)), HERE, spec_folder()).items()
                      if c not in full}
        except ToolError as e:
            print(f"TOOL ERROR: {e}", file=sys.stderr)
            sys.exit(2)
        drift_only = reason.endswith(f"({DRIFT_ONLY})")
        configs = set(picked)
        for config, path in picked.items():
            print(f"SELECTED: {config} by {path}")
    rows = [r for r in all_rows() if r.config in configs]
    if args.row:
        rows = [r for r in rows if r.key == args.row]
        if not rows:
            print(f"TOOL ERROR: --row {args.row} is no row of the chosen configs", file=sys.stderr)
            sys.exit(2)
        configs = {rows[0].config}
    out = Path(args.out)
    (out / "states").mkdir(parents=True, exist_ok=True)
    numbers = {}
    try:
        tlc_runner.java()
        jar = tla_jar()
        stale = check_generator_inputs()
        if stale:
            for m in stale:
                print(f"MISMATCH: {m}")
            sys.exit(1)
        binary = generator(out)
        stale = check_generated(binary, REPO, out)
        if stale:
            for m in stale:
                print(f"MISMATCH: {m}")
            sys.exit(1)
        if drift_only:
            print("drift check passed; the specs are not run for this change")
            sys.exit(0)
        reach = spec_reach(HERE, spec_folder(), modelled_files(HERE))
        if any(reach[config].prefixes for config in configs):
            check_generator_pbt(jar, out)
        mismatches = []
        mismatches += check_net_mutants(jar, binary, out, numbers, configs)
        mismatches += check_rows(jar, out, numbers, rows)
        mismatches += check_work_runtime_teeth(jar, out, numbers, configs)
        check_windows(jar, out, numbers, configs)
        if any(config.startswith("Writeback_") for config in configs):
            mismatches += check_quint(quint_bin(), out, numbers)
    except Exception as e:
        print(f"TOOL ERROR: {type(e).__name__}: {e}", file=sys.stderr)
        sys.exit(2)
    finally:
        (out / "numbers.txt").write_text("".join(f"{k}: {v}\n" for k, v in numbers.items()))
    for m in mismatches:
        print(f"MISMATCH: {m}")
    print(f"numbers: {out / 'numbers.txt'}")
    sys.exit(1 if mismatches else 0)


if __name__ == "__main__":
    try:
        main()
    except Exception:
        traceback.print_exc()
        sys.exit(2)
