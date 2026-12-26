# Model checking: write-back and settle

TLA+ specs of the org write-back pipeline and of the settle waits that tests
use, checked with TLC. One model is also written in Quint.

How model checking, the Petri-net executor and the tests fit together:
[ModelVerification.md](ModelVerification.md).

## Files

| File | What it holds |
|---|---|
| `SettleProperties.tla` | The user-level properties every spec checks |
| `Writeback.tla` | Org write-back of one block, a test that settles and reads the file |
| `SettleWake.tla` | A windowed settle that waits on `UiWatermark::changed` |
| `HomeBySettle.tla` | The `home_by` fold, its write-back consumer and the delivery cursor; the action alphabet of the PBT in `crates/holon-api/src/live_data/home_by/tests/supervision/settle_spec.rs` |
| `HomeBySettle_trace.cfg` | The design that PBT replays its recorded runs against, in process (tla-checker) |
| `ShareFileBase.tla` | The org file of a shared page, its persisted Base, Intent and swap write, and which file Holon takes the swapped-out text from, and the two steps of a hold exit; the action alphabet of the harness PBT in `crates/holon-orgmode/tests/a_registered_mount_file_takes_edits_after_boot.rs`. `NoOwnWriteIngested` (`ownRead = {}`) lets an ingest read a peer's edit in only when a user put that edit back on the page (`putBack`). It does not cover a block that a peer deleted, several versions of one block, an edit that the user discarded (`NeverDiscardedEditBack` shows that one), and a stop between a read beside an open "publish it here" and the end of it. `NoSilentReplacement`: a file at the slot goes on the page only when an exchange is recorded, and Holon's text goes to a kept copy first when that file is not the recorded one |
| `RefusedFile.tla` | A page file that the user saves with text Holon cannot read, while the page is edited in Holon |
| `ShareFileBase_trace.cfg` | The design that harness PBT replays its recorded runs against, in process (tla-checker) |
| `BlockCarriers.tla` | Devices that sync Loro batches and create one block id offline: the import path, the carrier merge step and delete; see [ModelVerification.md](ModelVerification.md#block-carriers-after-sync) |
| `PeerHeal.tla` | A failed push to a peer and its later retry: today's forgotten push, the heal loop of [DeviceSyncReach.md](../../Architecture/DeviceSyncReach.md), and a planted bug |
| `ShareEndKeeps.tla` | The end of a share by its owner, who keeps the page: the order of its steps, the order of its two write guards, a reader that asks the main document and then the share, the refusal while the page's file is held, a share without a recorded role, and the rows of the page: the last pass of the share, the lock of the main projection's passes around the move, and the first main pass, which compares every row. A hold that begins after the last question is in the model and is not refused. A step that returns an error is not in the model, but a pass that SQL refuses is |
| `AdviceRuleWatch.tla` | The hand-over of one advice rule from its reconciler to the weaver, with the lock around the DROP and build of its view. A CREATE that waits for a table other than the rule's view is not in the model |
| `OccurrenceRetention.tla` | When the net executor may drop its entry of a firing: attempts that answer late, a parked firing that a person resolves, a second fire of an id |
| `DueWake.tla` | The wait of the owner of a net shell for the next due time, against calls on other threads that queue an effect or make an earlier time due |
| `Writeback.qnt` | The pre-fix settle of `Writeback.tla` in Quint |
| `*.cfg` | One design of a spec each: constants only |
| `Writeback_through_oracle.cfg` | The oracle of a red test, checked on the design that closes its race |
| `run.py` | Checks the configs a change reaches, with one TLC run per config for the properties that must hold, and compares each property with its expected outcome |
| `tlc.py` | The only place that starts TLC: the result cache and the java check |
| `test_tlc_cache.py` | The cache gives what TLC gives on the same input and starts TLC once per input; `just cargo-free-checks` runs it |
| `test_run_exit_codes.py` | Pins the exit codes of `run.py` and the run level its `--if-touched` trigger picks; `just cargo-free-checks` runs the tests that call no cargo; `python3 docs/Testing/ModelChecking/test_run_exit_codes.py --cargo` runs the others |
| `windows.py` | Counts the violating settle returns by the stage that holds the newest edit |

Each action in a spec names the code it models (`Models: <file>:<function>`)
or says why it has no anchor (`Modelling choice: ...`).

## Run

From the repository root:

```sh
python3 docs/Testing/ModelChecking/run.py --out target/model-checking/logs
```

This run, and the `--if-touched` run of the gate, leave out the full models of
`SCHEDULED` (WorkRuntimeSpike.md, "Gate and scheduled models"). The steward
checks them in a scheduled flow job:

```sh
python3 docs/Testing/ModelChecking/run.py --scheduled --out target/model-checking/scheduled
```

The script exits 0 when every outcome is the expected one, 1 when an outcome
differs, and 2 when it has no verdict: a tool fails, the command line is
wrong, or the script crashes. It writes one log per run and
numbers.txt into the `--out` folder.

## Result cache

TLC is a pure function of its input, so `tlc.py` keeps the result of every
finished run and gives it again for the same input, in every workspace of
the machine.

- Key: the sha256 over exactly the bytes TLC gets (the modules of the run,
  its config, the options, the root module), the jar and `tlc.py` itself.
  Each run gets a new folder of exactly these modules, so a module that the
  key misses is missing for TLC too, and TLC fails.
- Stored: only a complete verdict (no error found, or a deadlock, safety or
  liveness violation with its `Error:` line). Never a crash or a kill.
- Hit: the log starts with `CACHED: <key> from <time>, <seconds> s`, the
  report line says `cached`, and numbers.txt has `<row>.cached: true` with the
  seconds of the original run. The expected rows are compared at every run,
  so an edit of one model's expected rows starts no other model.
- A damaged entry is a tool error (exit 2) that names the file. Delete the
  file to run TLC again.
- `--fresh` runs TLC also on a hit; when the verdict (exit code and `Error:`
  lines) differs from the stored one, it exits 2 and names both.
- The state graph dump for `windows.py` is never cached.
- Folder: ~/.cache/holon-tlc, or `TLC_CACHE_DIR`. Tests and probes always
  set `TLC_CACHE_DIR`. A probe that edits `tlc.py` gets keys of its own.

## Tools

- Java 27 or newer for TLC: `TLC_JAVA`, else
  `/opt/homebrew/opt/openjdk/bin/java` (`brew install openjdk`). A missing or
  older java is a tool error (exit 2); there is no fallback to the java on
  `PATH`. `_JAVA_OPTIONS`, `JAVA_TOOL_OPTIONS` and `JDK_JAVA_OPTIONS` are
  removed from the environment of TLC.
- Java on `PATH` for the generator PBT (SANY in the Rust test).
- TLC: `tla2tools.jar` of TLA+ release v1.7.4. `run.py` downloads it to
  `target/model-checking/` and checks its sha256, or takes the path in
  `TLA2TOOLS_JAR`.
- Quint 0.34.0 (npm package @informalsystems/quint). `run.py` installs it
  under `target/model-checking/`, or takes the binary in `QUINT`. On its first
  run Quint downloads its Rust evaluator to `~/.quint/`.
- Nothing is installed into the tracked tree.

## Rules

- A replay names the commit whose code has the replayed shape; a design that
  no commit held (a hybrid or a mutant) is reported as such, never as a
  replay.
- A spec bound to a PBT shares its action names with the PBT's action enum;
  a test compares the two.
- A red test of a race that TLC finds is a red-first test only if its oracle
  holds on the design that closes the race. `run.py` checks the oracle as an
  invariant of that design (`RED_TEST_ORACLES`, with the expected verdict).
