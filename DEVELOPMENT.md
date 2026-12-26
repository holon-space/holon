# Development Guide

## Testing with Nextest

We use [`cargo-nextest`](https://nexte.st/) as our test runner for faster parallel test execution and better output formatting.

### Installation

cargo-nextest is already installed globally. Verify with:

```bash
cargo nextest --version
```

### Basic Usage

Run all tests in the workspace:

```bash
cargo nextest run
```

Run tests for a specific package (`holon` tests that need `test-helpers` declare
`required-features` and are skipped unless the feature is on):

```bash
cargo nextest run -p holon --features test-helpers
```

Run tests matching a pattern:

```bash
cargo nextest run feature_name
```

List all available tests without running them:

```bash
cargo nextest list
```

### Configuration

Test runner configuration is the SINGLE file `.config/nextest.toml` (the only
path cargo-nextest reads — a root `Nextest.toml` is inert and was deleted, F12).
It defines one `default` profile plus per-binary `slow-timeout` overrides so the
long-running E2E / PBT suites (`general_e2e_composed_pbt`, `turso_storage_pbt`,
…) get a larger hard cap than ordinary tests.

**PBT tests must NEVER carry nextest `retries`.** A property-based test that only
passes on retry is hiding non-determinism — a real flaky-divergence bug the
retry would silently paper over. The live config sets no `retries` anywhere;
keep it that way. (The deleted root `Nextest.toml` carried an inert
`retries = 1/2`; "fixing" a flaky PBT by re-adding retries is the wrong fix —
root-cause the non-determinism instead.)

### Combining with Code Coverage

Nextest works well with `cargo-llvm-cov` for coverage reporting:

```bash
cargo llvm-cov nextest --html --output-dir target/coverage-report
```

### Feature-gated test suites (and the empty-binary trap)

A test file whose first line is `#![cfg(feature = "X")]` compiles to an
**empty** binary — `0 tests, 0 benchmarks` — whenever `X` is off. An empty test
binary is a *green* test binary, so a gated suite silently stops running the
moment nothing enables its feature. BugFunnel row 78: `holon-orgmode`'s
`sync_controller_mutation_pbt.rs` is `#![cfg(feature = "di")]`-gated, `di` is
non-default, and the default `cargo test --workspace` compiled it to 0 tests —
so it rotted for weeks with a real round-trip data-loss bug hidden inside it.

Two mechanisms keep this from recurring:

1. **Coverage** — every gated suite must actually run *somewhere*:
   - `pbt`-gated suites live in `holon-integration-tests`, where `pbt` is a
     **default** feature, so `cargo test --workspace` (CI `rust-checks`) runs them.
   - `di`-gated suites (`holon-orgmode`) are run explicitly, because `di` is
     **non-default**:
     ```bash
     cargo nextest run -p holon-orgmode --features di
     ```
     CI does this in the `gated-suites` job (`.github/workflows/ci.yml`).

2. **Anti-rot guard** — `scripts/check-gated-test-suites.sh` auto-discovers every
   `#![cfg(feature=...)]`-gated file under a `tests/` dir and classifies each by
   whether its gating feature is in the crate's **default** feature set:
   - Feature IS default (e.g. `pbt` in holon-integration-tests) → the default
     `cargo test --workspace` already compiles+runs it. Not at risk; reported only.
   - Feature is **non-default** (e.g. `di`) → at risk. The guard **fails loud**
     unless BOTH hold: (a) some `.github/workflows/` step runs that crate with
     that feature (catches the unwired-suite gap — row 78 itself), and (b) the
     binary lists >0 tests with the feature on (catches an emptied / renamed /
     moved-out suite). It also fails on any `cfg` form it can't parse, rather
     than silently skipping it.

   Only the non-default-gated suites are compiled, so it stays cheap. It is
   self-maintaining — a newly-added gated suite is picked up automatically. Run:
   ```bash
   bash scripts/check-gated-test-suites.sh
   ```
   CI runs it in the same `gated-suites` job.

**When you add a `#![cfg(feature=...)]`-gated test file with a non-default
feature:** add a CI step that runs it with that feature — the guard will fail
until you do. The guard proves the binary is non-empty and wired; only the
actual run (step 1) proves the tests pass.

### Focusing the ONE keystone (composition · alphabet · invariants)

The composed keystone (`general_e2e_composed_pbt`) is env-configured along
three independent axes — there is ONE test, never a per-focus twin binary:

| Env var | Axis | Effect |
|---|---|---|
| `HOLON_PBT_LIVE_MCP=1` | composition | run the keystone through the **live MCP server** (`LiveMcpE2E`, windowless) instead of headless-direct. Same `E2ETransition` alphabet + invariant catalog; every transition is driven via `McpUserDriver` over `http://127.0.0.1:$MCP_SERVER_PORT/mcp`. Wrapper: `just keystone-mcp [port] [cases] [weights]`. The app MUST be launched with `HOLON_MCP_ALLOW_RESET=1` (e.g. `HOLON_MCP_ALLOW_RESET=1 just live-verify 8710`): the flag both un-gates `reset_vault` and routes the desktop launch through the rebindable TEST-MODE window that installs the reset builder — without it every case fails at reset ("no window/pump wired"). |
| `HOLON_PBT_WEIGHTS='glob:mult,…'` | alphabet | reweight transition families by glob × u32 multiplier; `0` removes a family. E.g. an MCP-data-tool-only walk: `HOLON_PBT_WEIGHTS='*:0,DenseProjectionEdit:100'`. A focused run must still draw its target a non-zero number of times — an all-zero alphabet fails loud. |
| `HOLON_PBT_INVARIANTS='glob:mode'` | oracles | per-invariant `skip`/`warn`/`enforce` override — any softening is a DISCLOSED degraded run and is printed as such. |

Plus the generation knobs: `PROPTEST_CASES`, `HOLON_PBT_EXTENDED_GEN=1`,
`HOLON_PBT_SHAPE_PROFILE`, `HOLON_PBT_UNDO_REDO_DENSITY`.

Every keystone run prints its seed on stderr as one line `keystone seed: <u64 decimal>`:
at the start of the run, and again just before the failure panic of a red run.
Without `PROPTEST_RNG_SEED` the seed is random per run. To replay a run, set
the printed seed and keep the other env vars of that run:
`PROPTEST_RNG_SEED=<seed> just pbt general <cases>`. The replay draws the same
cases only on the same tree, because changed generators draw other cases from
the same seed.

"Focus on component X" = compose these — never fork the keystone. If the
component has no transition presence yet (nothing to weight up), that is a
COVERAGE gap: add the transition to the shared catalog first.

### Planted faults (mutation probes in the test build)

A planted fault is a mutant compiled into the CANON test build next to the
code it mutates, so a probe run needs no extra compile:

```rust
planted_faults::fault!("holon-filesystem::store-moved-reads-refused",
    field(c, "base_authority") != REFUSED_READ, // the original, verbatim
    true)                                       // the mutant
```

The crate that holds the site depends on `planted-faults` without features;
`holon-integration-tests`' `test-infra` turns on `planted-faults/on`, and no
shipped package may (`just check-release-shape`). Run one fault against the
tests that must catch it:

```bash
source scripts/cargo-shape-env.sh lane
scripts/planted-fault.sh holon-filesystem::store-moved-reads-refused -- 'package(holon-filesystem) and test(writeback)'
```

It prints `red` (exit 0), `survived` or `not-reached` (exit 1), or
`no-verdict` (exit 2). `not-reached` means no test process hit the fault, so a
green or red run says nothing about it.

## Android window cases on GitHub

`scripts/android/window_lifecycle.py` drives an emulator through every way in which Android keeps, ends or replaces the
window of the app. It runs on GitHub's Linux machines, so that no emulator runs on the Mac:

```sh
gh workflow run android-window-cases.yml --ref <branch> -f commit=<commit id> [-f cases="home back-key"]
```

The app is built from `commit`, which must be public. The cases and the workflow come from the branch. Each case has a
machine of its own and runs two times. The job "Verdict" names each run without a result, so a missing case is red. After a
red run, the thread stacks of the app are in the files of the run.

The tests of the scripts need no emulator:

```sh
cd scripts/android && uv run --no-project --with hypothesis --with pytest python -m pytest -q
```

It does not replace:

- a phone, for a real touch screen, a real keyboard app, ARM graphics and everything that depends on speed
- the Mac, for an app of a commit that is not public yet, for example one with an open security fault

## Code Coverage

Code coverage helps identify dead code for elimination. We use `cargo-llvm-cov` to collect coverage data from tests.

### Prerequisites

```bash
cargo install cargo-llvm-cov
```

### Running Tests with Coverage

Run the property-based integration test with coverage:

```bash
cargo llvm-cov --test general_e2e_pbt -p holon-integration-tests --html --output-dir target/coverage-report
```

If tests fail but you still want the coverage report:

```bash
# Run tests (coverage data is collected even if tests fail)
cargo llvm-cov --test general_e2e_pbt -p holon-integration-tests 2>&1 || true

# Generate report from collected data
cargo llvm-cov report --html --output-dir target/coverage-report
```

### Viewing Coverage Reports

**HTML report** (interactive, best for exploration):
```bash
open target/coverage-report/html/index.html
```

**Text summary** (for quick overview):
```bash
cargo llvm-cov report --summary-only
```

**Holon packages only** (filter out dependencies):
```bash
cargo llvm-cov report --summary-only 2>&1 | grep -E "(^Filename|^----|^pkm/holon)" > target/coverage-report/holon-coverage-summary.txt
```

### Interpreting Results

The summary shows coverage by file with columns:
- **Regions/Cover**: Branch coverage
- **Functions/Executed**: Function coverage
- **Lines/Cover**: Line coverage (most useful for dead code detection)

**Dead code candidates**: Files with 0% line coverage are strong candidates for removal. Before removing, verify:
1. The code isn't used conditionally (feature flags, platform-specific)
2. No other tests exercise the code
3. The code isn't part of a planned feature

### Cleaning Coverage Data

```bash
cargo llvm-cov clean --workspace
```

## UI Action Latency

Measure end-to-end latency of a UI action (indent / outdent / cycle task state /
split / ...) — from the moment the action is dispatched until its result becomes
VISIBLE (the reactive row batch is applied). Instrumentation lives under the
`holon_latency` tracing target and is zero-cost unless that target is enabled.

The stage events are emitted at **INFO** and the target is held at `warn` by
default, so a normal run logs none of them (its fail-loud `warn!` disclosures,
such as `stage=e2e_expired`, still show). Turn them on with
`HOLON_LATENCY_SLO=1` (which also installs the latency-SLO oracle in release
builds) or with an explicit `RUST_LOG=holon_latency=info` directive, which
always wins over the default. INFO is load-bearing: the turso fork's
`workspace-hack` enables `tracing/release_max_level_info`, so a `debug!`
callsite does not exist at all in a release binary — a `debug!` latency event
would be unreachable in exactly the build that gets dogfooded.

```bash
just measure-latency            # 16 random cases (default)
just measure-latency 40         # more cases -> tighter p95/max
```

This drives the REAL pipeline through the headless composed keystone
(`general_e2e_composed_pbt`): `dispatch -> Loro commit -> LoroProjection resample
-> Turso/matview CDC -> reactive rows`. It measures everything EXCEPT final GPU
paint (headless — no window). Output is a per-action `count / p50 / p95 / max /
mean` table plus per-stage cost (dispatch, projection, CDC rows) and a dominator
line. Raw log: `target/gate-logs/holon-latency.log`.

Each stage emits one greppable line under `target="holon_latency"`:

| stage          | emitted at                              | key fields                    |
|----------------|-----------------------------------------|-------------------------------|
| `dispatch`     | `ReactiveEngine::dispatch_intent_sync`  | `action`, `block`, `ms`       |
| `projection`   | `LoroProjection::project` (per commit)  | `ops`, `blocks`, `snapshot_ms`, `ms` |
| `rows`         | `LiveData::subscribe` (CDC batch apply) | `source`, `rows`, `seq`, `ms` |
| `action_total` | composed harness `apply` (per action)   | `action`, `total_ms`          |
| `boot_parse`   | `on_file_changed` (per file, cold boot) | `blocks`, `path`, `ms` (parse+diff) |
| `boot_write`   | `on_file_changed` (per file)            | `blocks`, `path`, `ms` (block_raw ops apply) |
| `boot_feed_wait` | `on_file_changed` feed barrier (A/C)  | `caught_up`, `skipped`, `site`, `ms` |
| `boot_place_wait` | `on_file_changed` ordering replay    | `path`, `ms` (`ordering.children` + `place`) |
| `boot_file`    | `run_file_sync_controller` (per file)   | `path`, `ms` (whole `on_file_changed`) |
| `boot_ingest_total` | `run_file_sync_controller` (once)  | `files`, `ms` (whole initial scan) |
| `boot_feed_converge` | `finish_initial_scan` (once)      | `blocks`, `caught_up`, `ms` (one end-of-scan wait) |

Boot ingest is a per-file serial pipeline; the `boot_*` stages measure a cold
boot (empty Turso + existing org vault). Under Option 1 the per-file
`boot_feed_wait` is deferred (`skipped=true`, `ms=0`) and replaced by one
`boot_feed_converge` at end of scan; `caught_up=false` on any feed stage means
the barrier hit its ceiling. `measure_latency.py` prints a `BOOT INGEST` table
for these and flags any ceiling hits.

To run against a custom log (e.g. the live app with `HOLON_LATENCY_SLO=1`):

```bash
python3 scripts/measure_latency.py /path/to/log
some-command | python3 scripts/measure_latency.py -
```

### Editor key-event traces from a release build

Every editor key event is one trace: `interaction.key` (GPUI keystroke and
Enter) or `interaction.cell_edit` (a CRDT cell keystroke), down to its
`interaction.visible` close on a block mirror. One command, with an OTLP
collector listening on port 4318:

```bash
RUST_LOG=holon=info,holon_latency=info \
  HOLON_LOG=file:///tmp/holon-latency.log,otlp HOLON_LATENCY_SLO=1 \
  OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318 \
  cargo run --release -p holon-gpui \
  && python3 scripts/measure_latency.py /tmp/holon-latency.log
```

`otlp` is required for e2e samples of `cell_edit`, and for any close to join
its key event's trace: the close finds its interaction through the OTel trace
context the write carries, which exists only with the OTel layer on. A capture
with key events of an action but no e2e sample of it exits 3 with a
`RUN INVALID` line that names the cause. That check needs the
`holon_frontend` spans in the log (`holon=info` matches every `holon*`
target): an unset `RUST_LOG` gives the same filter, but a narrower one set in
the shell, such as `holon_latency=info` alone, drops the `interaction.key`
context and the check never fires.

## Scale Soak

`just measure-latency` runs the keystone against a 3-block focus doc, so vault-scale
behaviour never manifests — the projection/CDC/consolidator latency cliff
(`pass_ms ≈ 11.3 + 0.221×blocks`) and RSS growth at 5–10k blocks are found by hand. The
soak reproduces that regime automatically: it boots the SAME headless composed keystone
(the real `dispatch → Loro commit → projection → Turso/matview CDC → reactive rows`
pipeline, **CRDT on** — `full_headless` forces `crdt.enabled = Some(true)`) against a
seeded synthetic vault, then drives a few hundred mixed actions and grades each action
type against the **p95 < 200ms SLO**.

```bash
just soak                 # 5000 blocks, ~320 mixed actions, 30s settle budget
just soak 10000 480       # 10k blocks, ~480 actions
just soak 5000 320 30000 200   # size, actions, settle_ms, blocks-per-doc
```

What it does:

- **Seeds** a deterministic synthetic vault of `size` extra blocks (`scripts` →
  `crates/holon-integration-tests/src/pbt/composed/soak_seed.rs`): many pages, deep
  trees, `TODO`/`DONE`/`DOING` tasks, intra-vault links, and unicode (CJK / RTL / emoji /
  math). Same bytes every run. The extra blocks are seeded as separate org **docs** the
  SUT boots but the oracle folds into its scaffold seed-set, so the invariant catalog
  stays green while every action still pays the whole-vault projection/CDC cost.
- **Raises the settle budget** to `settle_ms` (default 30000). The keystone's 150ms
  `converge_projections` cap is far below a multi-second vault-scale drain; too small a
  budget would silently cap `action_total` below the true latency and hide the cliff.
- **Drives** ~`actions` mixed actions (edit / indent / outdent / split / toggle task
  state / navigate) via the production `E2ETransition` alphabet.
- **Measures** per-action-type p50/p95/max + per-stage cost + dominator
  (`measure_latency.py --fail-over-p95 200`) and samples process RSS over time
  (`scripts/soak_rss_sampler.sh` — the OS RSS, since the headless run emits no
  `MemoryMonitor` lines).

Results (per-action latency table, SLO gate verdict, RSS start→peak→end) are written to
`docs/Testing/soak/soak-<size>-blocks-<stamp>.txt` and echoed to the console. Runtime is
minutes: the vault is re-seeded once per proptest case (~20 actions each), so boot
overhead dominates wall time — boot is excluded from `action_total`, but the
`stage=boot_*` events (above) time boot ingest directly under the same
`holon_latency` target. For a cold-boot many-file benchmark:

```bash
HOLON_SOAK_SEED_FILES=200 HOLON_SOAK_BLOCKS_PER_FILE=10 \
  RUST_LOG=holon_latency=debug \
  cargo run --release --example diag_harness -p holon-integration-tests \
  --features boot-bench 2>&1 | tee /tmp/boot.log
python3 scripts/measure_latency.py /tmp/boot.log   # BOOT INGEST table
```

`TestEnvironmentBuilder` builds a fresh empty Turso per run, so this is cold by
construction (the warm-boot `file.content_hash` fast-path cannot engage).

**Nightly:** run `just soak` (5k) or `just soak 10000 480` and commit the result file
under `docs/Testing/soak/`. No CI/cron wiring — it is a single reliable command; diff
the newest result against the prior committed one to spot regressions.

**Not covered** (disclosed casualties): final GPU paint (headless — no window), real
file-watcher churn (the vault is seeded once, not edited on disk mid-run), multi-peer
CRDT sync/merge latency (single in-process peer), and platform differences (measured on
the dev host only). The soak stresses **block count**; it does not vary editor buffer
size or query complexity.
## Memory & Async-Stall Profiling

Two profilers sit alongside the latency tooling above. Together the four tools
answer four different "why is it slow / heavy?" questions:

| tool                | question it answers                          | how to run              |
|---------------------|----------------------------------------------|-------------------------|
| **latency** (above) | which *stage* of a UI action is slow?        | `just measure-latency`  |
| **chrome-trace**    | wall-clock timeline of spans (flamechart)    | `--features chrome-trace` (see `memory_monitor::chrome_trace`) |
| **heap (dhat)**     | *what allocates* the memory / where it grows | `just heap-profile`     |
| **stall (tokio-console)** | which async *task* stalls / never yields | `just tokio-console-*`   |

Both are feature-gated and zero-cost in normal builds.

### Heap profiling — dhat

Answers "where did the 4 GB go?". dhat installs a `#[global_allocator]` that
records every allocation's size and call stack, and writes `dhat-heap.json` on
a clean exit or Ctrl+C.

The allocator + profiler live in `holon-frontend`
(`memory_monitor::heap_profile`) behind the `heap-profile` feature, and are
already wired into the **real GPUI app** (`frontends/gpui/src/main.rs` calls
`heap_profile::start()`). For a scriptable, headless run there is a dedicated
harness that boots the same engine (org parse -> Loro -> CDC -> Turso, incl. the
async `DatabaseActor`) and ingests a synthetic vault:

```bash
just heap-profile            # seeds 2000 blocks, writes + summarizes dhat-heap.json
just heap-profile 8000       # bigger workload

# equivalent raw invocation:
HOLON_SOAK_SEED_BLOCKS=2000 \
  cargo run --release --example diag_harness -p holon-integration-tests \
  --features heap-profile
```

To profile the **live desktop app** instead, build it with the feature and use
the UI, then Ctrl+C:

```bash
cargo run -p holon-gpui --features heap-profile   # exercise the UI, then Ctrl+C
```

`HOLON_RSS_ABORT_MB` (default 1024) makes the `MemoryMonitor` self-abort — and
flush dhat — if RSS blows past the threshold, so a runaway leak still produces a
profile.

**Reading the output** — the web viewer at
<https://nnethercote.github.io/dh_view/dh_view.html> is the richest view, but
offline you can summarize with:

```bash
bash scripts/analyze_dhat.sh dhat-heap.json      # total bytes + top 15 sites
bash scripts/analyze_dhat.sh dhat-heap.json 40   # top 40
```

It prints lifetime total bytes/allocations and the top allocation sites by total
bytes at their leaf frame. A *true negative* (flat total, allocations dominated
by expected sites) is a useful result — it rules memory out.

### Async-stall profiling — tokio-console

Answers "which task starved the runtime?" (e.g. the `DatabaseActor` starvation
deadlock). `console_subscriber` exposes per-task poll/idle/busy times over a gRPC
port; the `tokio-console` TUI attaches to a live process. It only records real
data when built with `--cfg tokio_unstable`.

It is wired into `holon-frontend::logging::init()` behind the `tokio-console`
feature, so it attaches to the **live GPUI app**:

```bash
cargo install tokio-console                       # one-time (the CLI)

# 1) run the real app with the console runtime enabled:
just tokio-console-app
#    (= RUSTFLAGS="--cfg tokio_unstable" cargo run -p holon-gpui --features tokio-console)

# 2) in another shell, attach:
tokio-console http://127.0.0.1:6669
```

For a headless, scriptable run against the same engine boot (no window), use the
harness — it holds the process open so you can attach:

```bash
just tokio-console-harness 2000 120               # 2000 blocks, hold 120s
tokio-console http://127.0.0.1:6669               # attach from another shell
```

The task list shows total polls, busy time, and last-poll — a task that is
`RUNNING` with a large busy time and few polls is monopolizing a worker thread
(the starvation signature). Bind address overridable via `TOKIO_CONSOLE_BIND`.

## `target/` disk usage

Cargo names each intermediate build directory
(`target/<profile>/build/<crate>/<hash>/`) by a hash over its resolved feature
set. Every host-profile gate in the Justfile now resolves the SAME set via the
`CANON`/`CANON_FEATURES` variables (D85.c) — an off-shape invocation (a bare
`cargo check --workspace`, a different `--features` spelling) mints a fresh,
never-reclaimed directory instead of reusing one; one such mismatch was
measured adding 711 directories in a single run. Compose `CANON` in new
recipes rather than retyping `-p`/`--features`; narrow what RUNS with
`--test <name>` or nextest's `-E`, never with `-p` (that narrows the feature
resolve too). The gate checks this, together with the build-script env:
see "One compile shape" in docs/Testing/TimingCritical.md.

`just target-gc [target-dir]` (`scripts/target-gc.py`) reclaims whatever churn
still accumulates. It never deletes a directory the recorded cargo calls
(`$HOLON_CARGO_RECORD`, by default `target/cargo-shape/calls.jsonl`) use: it
replays them as `--no-run` builds and keeps every unit cargo reports. For each
(crate, target) it keeps those plus the newest unused directories up to 2 and
deletes the rest; below `--floor <GiB>` free (the gates pass
`$GATE_DISK_FLOOR_GIB`) the unused ones go too, oldest first. Dry run by default; `just target-gc` itself passes
`--apply` since it runs as the last step of `landing-gate`. It refuses to run
(exit 3) while any process, not only cargo, holds a file below `debug` or
`release` of the target directory open; the first gate start of the next tip then
repeats the clean-up (`--retry`).
Run `python3 scripts/target-gc.py <dir>` directly for a dry-run report without
deleting anything.

## Gatekeeper "Verifying ..." windows during test runs

While a test suite runs, macOS may stack up progress windows titled
`Verifying "<test binary>-<hash>"`. Each one is a Gatekeeper first-launch
assessment of a binary the system has never seen, and during a full run the
machine can become unusable.

### Why it happens

Every test binary cargo links is ad-hoc (linker) signed: no Developer ID, no
team identifier, no notarization ticket. macOS records the app that started
the process chain as *responsible* for it, and exempts binaries whose
responsible app holds the **Developer Tools** privacy grant. Without that
grant, `syspolicyd` assesses every binary on first exec:

```
syspolicyd  GK evaluateScanResult: 2, PST: (team: (null)),
            (id: action_bar_windowed-caf19069fbfe470b), (bundle_id: NOT_A_BUNDLE)
tccd        AUTHREQ_ATTRIBUTION: responsible={identifier=com.stablyai.orca,
            responsible_path=/Applications/Orca.app/Contents/MacOS/Orca, ...},
            requesting={identifier=com.apple.syspolicyd}
tccd        Service kTCCServiceDeveloperTool does not allow prompting; returning denied.
syspolicyd  Error Domain=GatekeeperPolicyScanError "Code did not match any
            currently allowed policy"
```

The assessment hashes the whole file, so its cost tracks binary size, and our
binaries are large (`holon-gpui` is ~482 MB, of which ~293 MB is `__LINKEDIT`
symbols). The verdict is cached per code-directory hash, so the cost is paid
once per binary and then again after every relink.

Windowed GPUI tests are the ones that produce a *visible* window: they attach
to the window server, so `CoreServicesUIAgent` shows the assessment progress
UI. Headless binaries pay the same delay silently.

### The fix (one-time, per launching app)

Grant **Developer Tools** to the application that launches the test run, in
System Settings > Privacy & Security > Developer Tools. Add the app with `+`
if it is not already listed, switch it on, and restart it. Apple describes the
setting as allowing the app "to run software locally that does not meet the
system's security policy", which is exactly what a freshly linked test binary
is.

Grant it to whatever actually launches cargo, which is the app at the top of
the process chain, not the shell. Check with:

```bash
p=$(pgrep -x cargo-nextest | head -1)
while [ -n "$p" ] && [ "$p" != 1 ]; do
  ps -o comm= -p "$p"; p=$(ps -o ppid= -p "$p" | tr -d ' ')
done
```

The grant is scoped to that one app. It does not disable Gatekeeper, and it
does not change how anything outside that app is assessed.

### Measuring it

`scripts/gatekeeper-assessment-cost.sh` links ad-hoc-signed binaries at our
test-binary sizes with a fresh hash each run, then times the first exec
against the second:

```bash
scripts/gatekeeper-assessment-cost.sh
```

Without the grant, the first exec of a 405 MB binary costs about 4.7 s against
400 ms for the second. With the grant it costs about 2.3 s against 25 ms, so
the two columns do not agree. The grant removes the `Verifying` windows and the
policy-scan storm; the first-exec cost that remains is not explained yet. Run
it before and after so the change is measured rather than assumed.

## Log Analysis

The application logs to `/tmp/holon.log` using the `tracing` crate (format: `timestamp LEVEL module: [Component] message`).

### Scripts

**Process mining** (PM4Py) — discovers execution patterns, timing bottlenecks, sync cycle stats:

```bash
uv run scripts/analyze-log-pm4py.py /tmp/holon.log
uv run scripts/analyze-log-pm4py.py /tmp/holon.log --case-strategy sync_cycle
uv run scripts/analyze-log-pm4py.py /tmp/holon.log --min-level TRACE --export-csv /tmp/events.csv
```

Case strategies: `component` (default, groups by `[Component]` tag), `time_window` (2s proximity), `sync_cycle` (MCP sync boundaries).

**Template mining** (Drain3) — clusters log lines into templates, surfaces rare/anomalous patterns:

```bash
uv run scripts/analyze-log-drain3.py /tmp/holon.log --show-rare
uv run scripts/analyze-log-drain3.py /tmp/holon.log --min-level INFO --top 30
```

**Coarse GROUP BY** (`normalize-log.py`) — strips timestamps, ANSI colour codes, UUIDs/ULIDs, `block:` URIs, paths, large integers and inline JSON/SQL param blobs, then groups and counts. Collapses ~16k raw lines into ~1k unique normalized lines, so the top of the output is almost always the bottleneck:

```bash
python3 scripts/normalize-log.py /tmp/holon.log | head -80
```

Reach for this first when investigating "why is startup slow" or "what is the app actually doing". Pure stdlib Python, no deps.

**Metric sparklines** — extracts numeric time-series (RSS memory, sync durations, tx latencies, event rate) and renders ASCII sparklines with outlier detection:

```bash
uv run scripts/analyze-log-metrics.py /tmp/holon.log
uv run scripts/analyze-log-metrics.py /tmp/holon.log --width 60
```

All scripts are self-contained uv scripts with inline dependencies — no virtualenv setup needed.

### JSON Log Format

Append `:json` to any `HOLON_LOG` destination for structured JSON output (one JSON object per line, includes span context):

```bash
HOLON_LOG=file:///tmp/holon.json:json   # JSON to file
HOLON_LOG=stderr:json                   # JSON to stderr
HOLON_LOG=stderr,file:///tmp/h.json:json  # human stderr + JSON file
```

JSON logs include span fields (`entity`, `provider`, `uri`) from instrumented sync cycles, making `jq` queries straightforward:

```bash
# Sync cycle durations by entity
jq 'select(.spans[]?.name == "sync_entity") | {entity: .spans[0].entity, ts: .timestamp}' /tmp/holon.json

# All warnings/errors
jq 'select(.level == "WARN" or .level == "ERROR")' /tmp/holon.json
```

### Span-Instrumented Operations

The MCP sync pipeline carries span context through the full cycle:
- `mcp_full_sync{provider}` — initial full sync of all entities
- `sync_entity{entity, provider}` — per-entity sync with diff stats
- `resource_fetch{uri}` — individual MCP resource read
- `subscription_resync{uri}` — notification-triggered resync

### Per-interaction traces

One user interaction opens one `interaction.dispatch` span (every
`dispatch_intent*` seam in `crates/holon-frontend/src/reactive.rs`), and the
detached operation runs instrumented with it. Its write path shares one trace
id: `interaction.dispatch` → `dispatcher.execute_operation` →
`backend.execute_operation` → the fingerprinted Turso `query`/`execute` spans →
the Loro commit → `provider.orgmode.sync_changes`.

Build with `--features otel` and point `HOLON_LOG=otlp` at an OTLP collector
(`OTEL_EXPORTER_OTLP_ENDPOINT`, default `http://localhost:4318`) to view them.
`HOLON_LOG=stderr:json` shows the same span context without a collector.

Reading the change back is a second trace. `SqlOperationProvider`'s batch writer
stamps `_change_origin` with the writing span's trace context, which survives
Turso's CDC hop and re-parents `live_data.apply_batch`, so a mirror apply and its
`stage="rows"` event belong to the trace of the pass that wrote the row.

That is the PROJECTION's trace, not the interaction's: the Loro→SQL projection
runs on its own long-lived pass, and one pass may consolidate ops from several
interactions. Joining the two halves needs the interaction's context carried on
the projection queue entry.
`crates/holon-integration-tests/tests/interaction_trace_connectivity.rs` pins
both halves and the seam between them.

## Quality gates (two-tier)

This is a colocated jj+git repo: **git hooks do not fire for jj commits**, so the
gates are `just` recipes you run yourself. Plain-git contributors can wire them
into hooks with `scripts/install-git-hooks.sh` (bypass a run with `--no-verify`).

| Tier | Command | When | What runs |
|------|---------|------|-----------|
| 1 | `just precommit` | every commit | justfile pipefail guard · defensive-code ratchet · `just gate-compile` · `check-frontend-wasm` · out-of-workspace worker |
| 2 | `just prepush` | every push | `just cargo-free-checks` · `just gate-arch` · `just check-frontend-wasm` · the full keystone (`PROPTEST_CASES=16`, incl. persisted regression seeds) |
| L | `just landing-gate` | before reporting a lane done, and before weaving | fmt · `gate-compile` · `check-frontend-wasm` · `gate-arch` · `arch-validate` · `cargo-free-checks` · `analyze-arch` (archlint) · `keystone-smoke` · `loro-suite` · `hand-authored` |
| L | `just cargo-free-checks` | before handing a lane to review (no cargo; median 109 s on a busy host) | the gate's checks that build nothing: the tree checks and `featuremap.py check`; integrate step 9, landing step 9 and `prepush` run it, once per gate (`scripts/check-just-calls-once.py` fails the integrate gate on a repeated `just` call) |
| L | `cargo nextest run --no-fail-fast -p holon -p holon-app` | per land, in parallel with `landing-gate` (D43.a form) | the `holon` and `holon-app` integration suites, classified against the known reds (D64.a) |
| L | `cargo nextest run -p holon-integration-tests --features holon-integration-tests/pbt --test integration -E 'test(/^two_instance_composed_pbt::/)' --no-fail-fast` | per weave | the two-instance sharing slice — the only thing that runs the sharing transport end to end |

Notes:

- **The per-land nextest leg runs both crates in ONE invocation** (D64.a,
  2026-09-02). `-p holon` alone does not compile its tests: its `test-helpers`
  feature is unified only when `holon-app` is in the same invocation. Always
  run the two together.
- **Classify its failures against the known-red list; never judge it by exit
  code.** The five registered `e2e_backend_engine_test` matview reds are
  pass-with-note. Sanctioned load-sensitive flakes today:
  `concurrent_keystrokes_keep_every_undo_step` (OPEN ORACLE entry) and
  `test_multi_peer_sync_iroh` (measured 2026-09-02 at 5/5 PASS isolated,
  111–179s; its single red coincided with a load average above 200 and was a
  QUIC transport timeout). Any other failure blocks the land. The signatures
  live in `docs/Testing/HolonCrateReds-2026-09-01.md`.
- **`holon-gpui` is in NO gate and is red** (measured 2026-09-10). `gate-compile`
  typechecks it; nothing executes its 390 windowed tests. Four runs of
  `cargo nextest run --no-fail-fast -p holon-gpui --features holon-gpui/pbt`
  found 16 deterministic and 42 load-sensitive failures. The register — every
  signature, its class and rate, a root-cause hypothesis per family, and a
  proposed gate step with its two known-signature regex tiers — is
  `docs/Testing/GpuiCrateReds-2026-09-10.md`. Bug-funnel entry:
  `2026-09-10-holon-gpui-suite-red-at-main-and-ungated` (ENVIRONMENT, OPEN).
- **The two-instance binary is in the weave list because it was in nothing
  else** (2026-09-02). It is not in `gate-compile` (which only compiles and lints), not
  in `keystone-smoke`, not in `loro-suite`, not in the land battery — so it
  compiled on every workspace check, ran on none, and sat red on `main` with
  nothing reporting it (BugFunnel
  `2026-09-02-two-instance-binary-is-red-on-main-and-in-no-gate`, the same shape
  as the 25 un-gated `-p holon` reds). Two timing facts before wiring it into a
  recipe: it already carries a 20-minute `slow-timeout` override in
  `.config/nextest.toml`, and it boots TWO full sessions per case, so running it
  beside the rest of the suite wants a concurrency pin or a test-group rather
  than a bare parallel invocation.
- **Two more load-sensitive, pass-with-note flakes under the parallel land leg**
  (D64.a). Both pass isolated; a red on either is classified, not judged:
  - `turso_block_query_source_round_trip_pbt` — times out under the parallel
    leg; 21s isolated.
  - `turso_storage_repros::tabs_main_panel_delivery::cursor_filtered_main_panel_delivers_at_vault_scale`
    — 853ms isolated against a 5s budget, 7.5s contended.
- **The vault-scale latency guard runs in the nextest test-group
  `vault-scale-latency`** (`max-threads = 1`) because it is load-sensitive:
  853ms isolated against a 5s budget, 7.5s contended.
- **The keystone's `inv-sql-budget` pin on `OpenTabViaModifierClick` is
  pass-with-note** (`opentab-sql-reads-budget` in
  `docs/Testing/KeystoneKnownReds.md`). Its raw read count varies 22–24 against
  a pin of 23, so it reds at ~1/32 runs independently of load: a 32-run vs
  31-run population A/B measured 1/32 on pure main and 1/31 on the chain with
  `crates/holon-pbt-core/src/budget.rs` byte-unchanged between them.
- **A/B baseline**: run the identical command on a main-base tree and on the
  lane tip, then compare the two failure-name sets with `comm -23`. A name that
  appears only on the lane tip is the lane's regression.

- **Why `gate-compile` and not `cargo check --workspace`**: the bare form builds
  only lib and bin targets, so a test binary that no longer compiles is
  indistinguishable from a green one. `gate-compile` adds `--all-targets` and
  the two pbt features — the minimum needed to compile a test target at all.
  Measured 2026-08-15: warm 5.4s, the same as the bare check it replaced; only
  the first run after a rebase pays the test-target compile.
- **Every gate recipe needs a shebang.** A `just` recipe body without
  `#!/usr/bin/env bash` runs under `sh -cu`, which has no `pipefail`, so a body
  ending in `| tee` exits with *tee's* status — the gate passes however red the
  command was. Every recipe that pipes into `tee` therefore carries the shebang
  and `set -euo pipefail`, and `scripts/check-justfile-pipefail.sh` enforces it
  as Tier 1 step 1 — the check costs ~10ms and a never-fail recipe would
  invalidate every later verdict in the file. See the 2026-08-15 BugFunnel
  ORACLE row for the nine recipes that carried the defect.
  The guard credits `pipefail` only when a real `set` command enables it, and a
  later `set +o pipefail` takes it away again — the word inside an echo string
  or a comment protects nothing. It also fails loudly on a file it parses to
  zero recipes, since reporting OK there would be the same false green it
  exists to prevent. Its adversarial fixture is
  `lane-logs/t40-guard-adversarial-fixture.justfile`.
- **Why `check-frontend-wasm` is separate from `check-worker-wasm`**: they are
  different targets. The worker check covers `wasm32-wasip1-threads`; nothing
  covered `wasm32-unknown-unknown`, so a crate that compiled native and wasi but
  not the browser was caught by no gate — `tracing-appender` pulled the
  unmaintained `symlink` crate into holon-frontend's browser graph and sat there
  until someone checked by hand (BugFunnel 2026-08-15 D15.b). Measured
  2026-08-15: warm 2s; only the first build of the wasm dep graph costs minutes —
  the same warm/cold profile `gate-compile` has, which is why it earns a Tier 1
  slot and still runs again at Tier 2 and landing: a 2s check is free insurance.
- **Why `gate-arch` sits in Tier 2 and not Tier 1**: it shells out to
  `archlint`, which scans the tree — measured 2026-08-14 at ~35s (25s of it the
  scan) regardless of build warmth, too slow for a per-commit tier and cheap
  against Tier 2's five-minute keystone leg. It runs first within Tier 2 so a
  structural red lands before that leg starts. Cheap enough that even a
  hand-picked, partial gate list for a lane or a landing should still include
  it — two pre-existing arch reds escaped by running a custom gate list that
  omitted it.
- **Why lanes should compose `landing-gate` rather than their own string**: the
  gate strings drifted per lane, and a lane spelling the feature list
  differently is a lane running a different gate. Its body is recipe names and
  bare flags only — no parens, no nested quotes — so it survives being passed
  through `parallel … -- <cmd>`, which sheds a quote layer.
- **Defensive-code ratchet** (`scripts/defensive-ratchet.sh`): runs
  `scripts/check-defensive-code.sh` and compares against the committed baseline
  `scripts/defensive-baseline.txt` (the pre-existing stock of violations).
  Only NEW violations fail the gate. Fix them or annotate with
  `// ALLOW(<reason>)`; after a reviewed intentional change run
  `scripts/defensive-ratchet.sh --update` and commit the baseline.
- **Why no keystone smoke in Tier 1**: measured 2026-07-07, even
  `PROPTEST_CASES=2` on the keystone takes ~4.5 min — proptest unconditionally
  replays the persisted regression seeds
  (`tests/general_e2e_composed_pbt.proptest-regressions`, 11 seeds) and every
  case pays full composed-SUT boot. A "smoke" is barely cheaper than the full
  16-case run, so the keystone lives entirely in Tier 2.
- Timings assume a **warm build cache**; the first run after a rebase that
  touches many crates pays the compile cost once.

### Which landing steps a batch runs

The landing gate runs only the steps a batch can reach. flow lists the
batch's changed paths (its `changed` command) and runs
`scripts/select-tests.py --gate integrate` (or `--gate timing`) on them;
`scripts/gate-integrate.sh` and `scripts/gate-timing.sh` start themselves
under `gate-step.sh run`, and a step the selection does not name writes a `"skipped": true` row and returns 0.
Each gate script declares its step names with `gate_steps` and prints them
with `--steps`.

The scoped rule, per changed path:

- the tree checks (fmt, deny, machete, the arch checks, guests-verify) run for every
  batch;
- a path inside a workspace crate reaches that crate and every crate that
  depends on it; a crate that reaches it only through a dev-dependency is
  reached without its own dependents, since its library does not change, unless
  a changed path is a `Cargo.toml` (then every edge carries on); each step runs when it builds or tests a reached crate, and
  extra-nextest runs only those crates' tests (`package(...)` filter set),
  less the crates a `package()` term of the load-tolerant default filter
  excludes, and does not run when none is left;
  a path under a crate's `tests/` reaches only that crate;
- a file outside the crates runs the steps whose sources (recipe, script,
  path table of `scripts/timing-split.py`) name it, and the steps of every
  crate that names it in a string literal;
- the timing steps run when a reached crate is in their dependency closure,
  or when their sources name the path.

The full-run rules: the selection is the one line `* <path>`, which runs every
step, when a path is a root build file (`Cargo.toml`, `Cargo.lock`,
`rust-toolchain*`, `justfile`, `proptest.toml`), any crate manifest, a path
under `.cargo/`, `.config/` or `workspace-hack/`, a gate script or
`select-tests.py`, or a path under no crate and no known root. A release or
the daily run on main sets `GATE_FULL=1`, which runs every step whatever the
selection says. Without a selection, each gate script sets `GATE_FULL=1`
itself.

Every full run of `scripts/gate-integrate.sh` writes the gate-ends row of its
job, and every step row carries the job, the tip and `cont`. A run that is red
only in steps after gate-compile ends with exit 1 from the runner and exit 0
of its own (`own`), so flow accepts `batch integrate green --ruling` for it.
A red before gate-compile, a track that ended early, a wrong tree, low disk
or a usage error ends with a non-zero `own`, and flow refuses a ruling.

Every run of `scripts/gate-timing.sh` writes its gate-ends row the same way.
It prints `step [n] <name>: exit <code>` for each step it reaches. A red
`timing-gate` step that the runner's record names prints
`RED STEP [16] timing-gate: exit <code>` and ends with exit 1 and own 0, so
flow accepts `batch gate green --ruling` for it; the ruling names evidence
that the over-budget check is load noise (the same check green on the base
tip under the same load, or a population A/B). A red `timing-gate-build`, a
step that returned without running (`RED STEP ... without running`), a build
that compiled (exit 10), a wrong tree or a usage error ends with a non-zero
`own`. Only a green `timing-gate` runs the target GC.

The selection's self-check is `scripts/select-tests.py --self-check`.

## iOS live-MCP E2E gate (`general_e2e_composed_pbt_live_mcp`)

The out-of-process twin of the headless keystone: the SAME transitions +
invariant catalog, driven against a **live Holon app on the iOS simulator** over
its embedded MCP server. This is how iOS joins the E2E gate — it exercises the
real platform input/render/store wiring the headless keystone cannot see.

**Recipe** (wrapped by [`scripts/run_ios_live_mcp_e2e.sh`](scripts/run_ios_live_mcp_e2e.sh)):

1. The app must be built + installed on the sim already (this is a *launch*, not
   a build/install).
2. Relaunch it with reset + MCP enabled. `simctl launch` forwards `SIMCTL_CHILD_*`
   env into the app process:
   ```sh
   xcrun simctl terminate <SIM_UDID> space.holon.gpui
   SIMCTL_CHILD_MCP_SERVER_PORT=8521 \
   SIMCTL_CHILD_HOLON_MCP_ALLOW_RESET=1 \
     xcrun simctl launch <SIM_UDID> space.holon.gpui
   ```
   `HOLON_MCP_ALLOW_RESET=1` is REQUIRED — the keystone does a per-case
   `reset_vault`, which the app refuses without it (fails with
   "reset_vault is disabled — set HOLON_MCP_ALLOW_RESET=1").
3. Run the test (note: **NOT** `--ignored` — `general_e2e_composed_pbt_live_mcp`
   is a plain `#[test]` that self-skips unless `HOLON_PBT_LIVE_MCP` is set, so
   `--ignored` filters it OUT):
   ```sh
   HOLON_PBT_LIVE_MCP=1 MCP_SERVER_PORT=8521 PROPTEST_CASES=3 \
     cargo test -p holon-integration-tests \
       --test integration general_e2e_composed_pbt::general_e2e_composed_pbt_live_mcp \
       -- --nocapture --test-threads=1
   ```
   The server's reset budget is 20/process, so keep `PROPTEST_CASES` small and
   never shrink live (`max_shrink_iters: 0` in the test).

**Status (2026-07-09): NOT yet green.** The keystone connects, resets, and drives
transitions for ~50s, then panics in the `SplitBlock` transition
(`crates/holon-integration-tests/src/pbt/composed/live_mcp.rs` `focus_editor`):
the driver geometry-clicks the split target by its `BoundsRegistry` bounds, but
if that block lives under a page other than the focused `main` root it is never
rendered → `click_entity` returns "no bounds recorded" and the 10s budget
expires. To reach green the live driver must navigate the target block's page
into `main` (or focus it) before geometry-driving it. Re-run the script to
reproduce and to re-check once that harness gap closes.

## The machine's keychain is a capability

A process reaches the macOS login keychain (or Credential Manager, or the Secret
Service) only after a production `main` calls
`holon_secrets::grant_login_keychain`. The three native frontends, the Android
and iOS entry points of the GPUI app, and the `holon_secret` CLI do; nothing
else can. Every other process — every test
binary, every PBT harness — is refused at the operation with an error naming the
service and account it tried.

So a test that needs a secret store injects one: `InMemoryKeychainStore` for a
session's secrets, `ShareCredentials::in_memory(<namespace>)` for share custody
that has to survive a simulated restart. The headless harnesses already do it.

`inv-no-machine-keychain-access` runs on every composed case and reports any
process that asked the machine for a credential. It cannot fail on its own,
though, because no drawn transition performs a keychain operation: the seam that
does is `assert_no_machine_keychain_access` in the two-instance keystone target,
which runs the same invariant body right after `share_subtree`.

Why it is a runtime grant and not `cfg(test)`: `cfg(test)` does not reach across
crates, so an integration-test binary linking production wiring is
indistinguishable from the app at compile time.

The dialog this replaced came back on every build because a Rust test binary is
ad-hoc signed with a per-build code identity, and a keychain ACL entry
("Always allow") is keyed on the applicant's identity. Nothing you click makes
it stick. The installed, Developer-ID-signed app has ONE stable identity, so the
user authorises it once.

If you must clear the items earlier runs left behind, list them first — they are
service `space.holon.share-capability` (accounts `share/<uuid>`) and
`space.holon.owner-identity` (account `founding-device`):

```
security dump-keychain ~/Library/Keychains/login.keychain-db \
  | grep -o '"svce"<blob>="space.holon[^"]*"' | sort | uniq -c
```

Delete only the ones you recognise as fixture runs; a real share you accepted
lives under the same service.

## Panic strategy

Every profile unwinds, so a catch boundary (`spawn_disclosing_panic`, the
element-builder boundary) turns a panic into a condition in the shipped app.
`cargo test --release -p holon-conditions --test main release_build_unwinds` proves it for
the release profile. Android and iOS unwind. Both wasm targets
(`wasm32-unknown-unknown`, `wasm32-wasip1-threads`, so the browser frontend and
`holon-worker`) abort: their target spec sets `panic-strategy: abort` and the
prebuilt std has no unwind runtime, so a panic there ends the instance.

## Android cross-compilation

Always cross-compile for Android through **`cargo ndk`**, never bare
`cargo --target aarch64-linux-android`. Bare cargo fails inside `ring`'s build
script, long before the linker runs: cc-rs defaults to the unversioned tool name
`aarch64-linux-android-clang`, and the NDK ships only API-versioned binaries
(`aarch64-linux-android33-clang`). `cargo ndk` puts the NDK toolchain on `PATH`
and exports the versioned `CC_*` / `AR_*` / `CARGO_TARGET_*_LINKER` for the API
level given by `-P`.

`cargo ndk` is installed by `just setup`. It locates the NDK itself — from
`ANDROID_NDK_HOME`, else the highest `$ANDROID_HOME/ndk/*` (on macOS
`~/Library/Android/sdk/ndk/*`) — so no NDK version is pinned in this repo. Set
`ANDROID_NDK_HOME` to override, e.g. to point at a Homebrew cask install.

```sh
# Typecheck rot guard: the crate graph that actually drives the NDK C toolchain.
just check-android

# Build the Android .so and package it (see frontends/gpui/justfile).
just -f frontends/gpui/justfile build
just -f frontends/gpui/justfile apk
```

The `[target.*-linux-android] linker = …` entries in `.cargo/config.toml` are
inert under `cargo ndk`, which overrides them via env.

## WASM format plugins

A vault format can be served by a `.wasm` guest plus a yaml sidecar instead of
by a Rust crate (`crates/holon-plugin-host`, ADR 0034). The sidecar declares the
extensions, the row scopes and their columns; the host refuses anything the
guest emits that the sidecar does not declare.

Guest sources live in `guests/<name>/`, each its own workspace and `Cargo.lock`,
excluded from the root workspace. The built artifact is checked in beside its
sidecar:

```
guests/build.sh cooklang                    # → crates/holon-plugin-host/plugins/cooklang.wasm
guests/build.sh testkit crates/holon-plugin-host/tests/fixtures
```

A rebuild of unchanged sources reproduces the tracked bytes: `guests/build.sh`
builds with the channel pinned in `rust-toolchain.toml` (the staged tree sits
outside the repository, so that file does not apply on its own) and stages the
sources at `$HOLON_GUEST_STAGE/<guest>`. No post-processing is applied;
`wasm-opt` would make the hash depend on what is installed. A guest must stay
under 1 MiB: that is jj's `snapshot.max-new-file-size`, and above it the
artifact is silently left out of the commit.

The tracked `.wasm` files are build outputs living in the tree, so nothing but
a gate ties one to its source — edit `guests/cooklang/src/lib.rs`, skip the
rebuild, and the whole plugin suite stays green on the old binary:

```
just guests-verify     # rebuild every guest into a scratch dir, compare sha256
```

It is step 14 of `just landing-gate`. **Inc 3 — deleting
`crates/holon-kitchen/src/cook.rs` — requires it green**: after that the guest
IS the cooklang parser, and no native leg is left to disagree with a stale one.

It is a landing gate rather than a CI step because the build is only
bit-reproducible on a machine whose paths match the one that produced the
tracked artifact: `panic!` locations embed absolute source paths of the
registry deps, which differ on a CI runner.

The interpreter's cost is measured, not assumed:

```
cargo nextest run --release -p holon-plugin-host --test-threads 1 \
  --run-ignored all --no-capture -E 'binary_id(holon-plugin-host::main) & test(/^vault_scan_latency::/)'
```

Cross-target rot guards. The host itself compiles for both wasm targets, but
`cargo check -p holon-plugin-host --target wasm32-unknown-unknown` alone fails
in `getrandom 0.2` — a PRE-EXISTING property of `holon-core`'s graph, not of the
plugin host. The browser feature set is only reachable through the frontend, so
the honest check is:

```
cargo check -p holon-frontend -p holon-plugin-host --target wasm32-unknown-unknown
cargo check -p holon-plugin-host --target wasm32-wasip1-threads
```
