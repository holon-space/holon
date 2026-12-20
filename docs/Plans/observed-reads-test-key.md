# Key test runs by the files each run really opens (observed reads)

Design note of card #2045. It gives options and recommendations. The
decisions are Martin's. The implementation is a later card. It starts after
#2007 lands.

## Goal

- Skip a test binary only when nothing it reads changed since its last green
  run. The CPU is the bottleneck of the flow.
- A source scan cannot know what a test reads. Under a safe scan only about 1
  to 3 of 155 binaries keep a key (#2007 step 0). So the key must come from
  the reads that a run really does.
- A missed input must be impossible, or it must make the binary always-run.
  A silent miss skips a test that would turn red. That is worse than main.

## Experiment

Setup: macOS 27.3, SIP on, no root, bare metal. Base 49af8717, lane tree
9ce79e44. Test profile (`cargo test --no-run`, `target/debug`). Each binary
ran directly (not through cargo) with `--test-threads=1`, `CARGO_MANIFEST_DIR`
set and the crate dir as cwd. Scripts and raw lists: `target/c2045/` of the
lane (not committed).

Methods:

- M1: a `DYLD_INSERT_LIBRARIES` interpose shim (`target/c2045/shim/obsreads.c`).
  It records `open`, `openat`, `open$NOCANCEL`, `openat$NOCANCEL`, `stat`,
  `lstat`, `fstatat`, `access`, `faccessat`, `opendir`, `getattrlist`,
  `readlink`, `getenv`, `execve`, `posix_spawn(p)` and `fork`, with the
  result (found or absent). Each process that loads the shim writes a
  `HELLO` line. A spawn without a `HELLO` of the child is "child unseen".
- M2: `sandbox-exec` with `(allow file-read* file-test-existence
  process-exec* (with report))`, read back with `/usr/bin/log show`. The
  kernel sandbox is inherited by every child, SIP binaries included.

### Results per binary

| Binary | Kind | Plain wall / user s | M1 wall / user s | M2 wall / user s | M1 paths (absent) outside temp and system | M2 paths | Seen by M2, not by M1 |
|---|---|---|---|---|---|---|---|
| petri-net `--test main` | pure (proptest) | 8.25 / 7.33 | 8.17 / 7.48 | 8.67 / 7.45 | 6 (4) | 13 | the explained paths below |
| holon-logseq-db `--test main` | fixtures under `tests/fixtures/` | 16.94 / 15.42 | 16.59 / 15.36 | 16.29 / 15.34 | 38 (10) | 43 | the explained paths below |
| holon-conditions `--test main` | spawns `panic-unwind-probe` | 0.025 / 0.009 | 0.025 / 0.010 | 0.034 / 0.018 | 7 (4) | 16 | the explained paths below |

- Source: cost and test counts from the experiment job log
  (`c2045.experiment.20261220T161403Z`); path counts and the full M1-only
  and M2-only lists outside temp and system from the analyse job log
  (`c2045.analyse.20261220T173320Z`), which runs `target/c2045/analyse.py` over the raw lists of
  the experiment job.
- Load average during the runs: 40 to 55 (shared machine). The cost of M1
  and M2 is inside the noise for these binaries.
- All 3 binaries passed the same tests in all 3 modes (37, 97 + 14 ignored,
  14).
- Raw line cites: pn, ldb and cond are the run dirs
  `target/c2045/out/petri-net-171416`,
  `target/c2045/out/holon-logseq-db-171457` and
  `target/c2045/out/holon-conditions-171609`; planted is
  `target/c2045/out/planted-171035`. "pn/m2.raw:52" is line 52 of the M2
  raw list of petri-net.
- M2 gives 3 kinds of report for one access through a symlink: the path that
  the caller gave, a `file-read-metadata` report for each symlink component,
  and the resolved path. Example: M1 reports one `stat` of /etc/terminfo
  (pn/m1.raw:8). M2 reports /etc/terminfo (pn/m2.raw:52), /etc
  (pn/m2.raw:53) and /private/etc/terminfo (pn/m2.raw:54). The same 3 lines
  are in ldb/m2.raw:58-60 (ldb/m1.raw:36) and cond/m2.raw:55-57
  (cond/m1.raw:36). So `/etc` and /private/etc/terminfo are no miss of M1.
- Explained M2-only paths. This list explains each path that M2 reports
  and M1 does not, in the 4 run dirs, outside temp and system. It is a list
  of these runs, not a rule: the calibration (Q1) reports every such path.

  | Path | Process | Raw lines | Explanation |
  |---|---|---|---|
  | the binary | parent of pn, ldb, cond, planted | pn/m2.raw:1-2, 8, 27-32, 37-38, 42-44; ldb/m2.raw:1-2, 8, 27-32, 43-44, 48-50; cond/m2.raw:1-2, 8, 27-32, 40-41, 45-47; planted/m2.raw:1-2, 8, 27-32, 34-37, 41-43 | exec of the binary (1-2) and dyld; M1 has the binary only in its `HELLO` line (pn/m1.raw:1, planted/m1.raw:1), which is no path read |
  | the wrapper script `target/c2045/record.sh` | parent of pn, ldb, cond, planted | pn/m2.raw:4; ldb/m2.raw:4; cond/m2.raw:4; planted/m2.raw:4 | exec through the wrapper |
  | `/` | same | pn/m2.raw:10-11; ldb/m2.raw:10-11; cond/m2.raw:10-11; planted/m2.raw:10-11 | dyld probe |
  | the dir of the binary | same | pn/m2.raw:45-48; ldb/m2.raw:51-54; cond/m2.raw:48-51; planted/m2.raw:44-47 | after the last library load; the raw lines do not show which code reads it |
  | `Info.plist` beside the binary | same | pn/m2.raw:50; ldb/m2.raw:56; cond/m2.raw:53; planted/m2.raw:49 | same as the dir |
  | `/etc`, /private/etc/terminfo | parent of pn, ldb, cond | pn/m2.raw:53-54; ldb/m2.raw:59-60; cond/m2.raw:56-57 | symlink part and resolved path of the M1 read /etc/terminfo (see above) |
  | every path of `panic-unwind-probe` | child of cond | cond/m2.raw:72-122 | the child has the shim (cond/m1.raw:48) but M1 has 0 paths for it. Its M2-only lines are 3 kinds of the parent rows: exec (the wrapper script, cond/m2.raw:72), dyld (`/`, cond/m2.raw:79-80) and after the last library load (`target/debug` and its `Info.plist`, cond/m2.raw:117-122) |
  | `/bin/sh` | planted (parent) | planted/m2.raw:50-51 | the parent's spawn of `/bin/sh`; M1 has it as a `spawn` line (planted/m1.raw:2), which is no path read |
  | every path of `sh`, `bash`, `cat` | SIP children of planted | planted/m2.raw:53-241 | no shim in a SIP child; the spawn is in M1 (planted/m1.raw:2), so the run is always-run (P1) |
  | `target/c2045/out/planted-171035/m2.stdout` | planted | planted/m2.raw:247 | the stdout file of the run |
  | `target/c2045/planted/P2-raw-syscall.txt` | planted | planted/m2.raw:243-244 | the planted silent miss P2: a shim hole that the calibration must report |

  P2 comes before the first path that both M1 and M2 report (P3:
  planted/m2.raw:245, planted/m1.raw:3). The child of cond has no path that
  both report. So an order rule ("M2-only before the first shared path is
  start-up") would hide P2 and is not defined for the child. The note uses
  no such rule; see the open question in Q1.
- M1 saw 2 relative paths in ldb: an `open` of `.` (ldb/m1.raw:44) and an
  `openat` of `copy` on a dirfd (ldb/m1.raw:780). M1 must turn a dirfd or the
  cwd into a path (`fcntl(F_GETPATH)`, `getcwd`), else the key is
  incomplete.
- Temp paths differ by run (random names), so the lists compare them only
  outside `$TMPDIR`.
- The child of holon-conditions loaded the shim and wrote its `HELLO`
  (cond/m1.raw:48, `CHILD-SEEN`). Its own reads: 0 paths outside the system.

What the runs read that a source scan does not show:

- holon-logseq-db read `crates/holon-org-format/profile.yaml`: a file of
  another crate (ldb/m1.raw:1130).
- holon-logseq-db probed absent paths: proptest-regressions/decode_pbt.txt,
  tests/lib.rs, `holontest.sqlite-journal`, `holontest.sqlite-wal`
  (ldb/m1.raw:51, 49, 344, 345). A file that appears there later changes the
  run.
- Every binary probed terminfo (~/.terminfo, /etc/terminfo,
  `/usr/share/terminfo/...`) and read `TERM`, `TERMINFO`, `HOME`
  (pn/m1.raw:3-12, ldb/m1.raw:31-40, cond/m1.raw:31-40): the libtest
  harness does this.
- holon-logseq-db read 41 env names (distinct names of the `env` and
  `env-absent` lines of ldb/m1.raw), for example `HOLON_CAPABILITY_PROFILE`
  (ldb/m1.raw:1029), `SQLITE_TMPDIR` (:64), `TOKIO_WORKER_THREADS` (:1028),
  `TZ` (:4). M2 sees no env read.

Draw dependence (Q3): a second M1 run of each binary read the same paths
outside the temp dir: petri-net 6 vs 6, holon-logseq-db 39 vs 39,
holon-conditions 8 vs 8, 0 differ (analyse job log). These counts use one
filter only: they leave out temp paths (`TMP` in `target/c2045/analyse.py`).
The table above uses 2 filters: it leaves out temp paths and system paths
(`TMP` and `SYS`). So the table gives 38 and 7 where the draw counts give 39
and 8. With temp paths,
holon-logseq-db read 150 vs 150 paths, and 212 temp paths differ (random
names; experiment job log).

### Planted misses

A C program (`target/c2045/planted/planted.c`) reads P1 through a SIP child
(`/bin/sh -c cat P1`), P2 through a raw `syscall(SYS_open)`, and P3 through
`fopen` (control).

| Path | M1 | M2 | Verdict for M1 |
|---|---|---|---|
| P1 (SIP child) | not seen (planted/m1.raw:2 is the spawn) | seen (planted/m2.raw:240-241, by `cat`) | visible: the spawn of `/bin/sh` has no child `HELLO`, so always-run |
| P2 (raw syscall) | not seen (planted/m1.raw has 3 lines) | seen (planted/m2.raw:243-244) | silent: nothing in the M1 log tells of the read |
| P3 (fopen) | seen (planted/m1.raw:3) | seen (planted/m2.raw:245-246) | (control) |

- Desk (smoke runs, no job log): a first smoke run without `open$NOCANCEL` in the shim missed P3 too:
  `fopen` calls `open$NOCANCEL` inside libSystem. So a missing symbol in the
  shim is a silent miss.
- Desk (smoke runs, no job log): `/usr/bin/time` and every other SIP binary between the runner and the test
  strip `DYLD_INSERT_LIBRARIES`. The first smoke run recorded nothing for this
  reason. The runner must start the test binary itself.

### M2 loses reports under volume

- A probe program made 20001 `stat` calls on distinct absent paths, the last
  one an end mark, under M2.
- Desk run: 3756 of 20001 reported, 44 gaps, end mark lost.
- Job run (log of `c2045.planted.20261220T161015Z`): "M2 FLOOD: 20001 probes,
  2533 distinct reported, end mark reported=0, gaps=57, drop markers=0".
- The losses are in the middle of the run, not only at the end, and the log
  has no marker for them. So M2 alone cannot give a key: its misses are
  silent.

## Q1 Recording

Options:

- a. DYLD interpose shim (M1). Sees every libc call of the test process and of
  each child that keeps the shim. Misses: raw syscalls (silent), libSystem
  symbols that the shim does not interpose (silent), SIP children and children
  with a cleared environment (visible: no `HELLO`), `dlopen` (must be added),
  whole-environment reads through `_NSGetEnviron` (silent; see Q2). Cost:
  inside the noise in the experiment.
- b. Kernel sandbox report (M2). Sees raw syscalls and every child. Misses:
  env reads, and it drops reports silently under volume (see above). Cannot
  be the recorder.
- c. `fs_usage`, `dtrace`, Endpoint Security: need root or an entitlement.
  The lanes have neither. Excluded.
- d. atime or FSEvents diff: no record of `stat` or absent probes; atime is
  lazy on APFS. Excluded.
- e. Linux container with `strace` or fanotify: the flow guard refuses
  docker and OrbStack. Excluded.

Two checks turn the silent misses of (a) into visible ones:

- Import check (static, exact): list the undefined symbols of the test binary
  (`nm -u`). Each import must be on an allow-list: either interposed, or known
  to do no file or env read, or known to read only through interposed
  symbols. An import outside the list (for example `syscall`, or a new libc
  call) gives always-run. The experiment binaries import, among others,
  `_NSGetEnviron`, `dlopen`, `execvp`, `fclonefileat`, `fcopyfile`, `statfs`,
  `chdir`. This list is finite and the linker gives it; it is not a grammar.
- Calibration (periodic): run a sample of binaries under M1 and M2 at the
  same time. The calibration reports EVERY path that M2 sees and M1 does
  not. A person checks each report against the explained list of the
  experiment; a report that is not explained is a shim hole: always-run for
  that binary until the shim covers it. M2
  losses can only hide a hole, never make a false hole. The comparison must
  do 2 steps first. Resolve symlinks on both sides (`realpath`): M2 reports
  /private/etc/terminfo where M1 reports /etc/terminfo (pn/m2.raw:54,
  pn/m1.raw:8). Drop each M2 symlink-component report (`file-read-metadata`
  of a symlink) of a path that M1 saw: M2 reports `/etc` for the same read
  (pn/m2.raw:53). Without these steps every binary shows a false hole (safe,
  but always-run).

Raw `svc` instructions inline (not through `syscall`) are invisible to the
import check. The calibration sees them only in the binaries that it samples. No crate in the experiment does this; Rust std and `rustix` on macOS
go through libc.

Open question (Martin decides): an automatic rule that separates the
start-up paths from the shim holes, so that the calibration needs no person.

- a. Separate baseline run: run the same binary under M2 with a test filter
  that selects no test. A path of the main run that the baseline run of the
  same executable also reports is start-up. Required checks, not tested:
  - it reports the planted P2 (planted/m2.raw:243-244), so the planted reads
    must run inside a test, not at process start;
  - it is defined for a process with no shared path, for example the child of
    cond (cond/m2.raw:72-122): the baseline must cover each executable that
    the run spawns.
- b. No rule: each calibration report goes to a person, who checks it
  against the explained list.

Recommendation for the start-up question: no recommendation until option a
passes its 2 checks; until then b.

Recommendation for Q1: (a) with the import check and the calibration.

## Q2 The key

The key of a binary run is a hash of:

- the test binary and every non-system dylib it loads (this covers
  `include_str!`, `include_bytes!`, `env!` and all compiled code);
- the macOS build version (system dylibs and the dyld shared cache);
- for each path that the run read: its content hash (a file), its sorted
  entry names (a directory read with `opendir`), its type (a `stat` only);
- for each path that the run probed and did not find: the fact "absent" (a
  file that appears later changes the key);
- for each env name that the run read: its value, or "unset";
- the arguments of the run (test filter, `--test-threads`, `--ignored`);
- for each child: the hash of its binary; its reads are in the lists above.

Paths under the run's own private `$TMPDIR` are not in the key. The runner
gives each run a new empty `$TMPDIR`, so every file there was made by the
run.

Whole-environment reads (`_NSGetEnviron`, Rust `std::env::vars_os`, and the
environment that `Command` passes to a child) are not visible per name.
Options:

- a. Key the whole environment, less a fixed list of names that the runner
  sets per run (for example the lane path). Safe; a key changes when an
  unrelated variable changes.
- b. Always-run when the binary imports `_NSGetEnviron`. Safe, but every
  libtest binary imports it: petri-net spawns nothing in its tests and still
  imports it (analyse job log, `IMPORTS` lines). So (b) gives always-run for
  all binaries.
- c. Key only the names that `getenv` saw. Not safe: a `vars_os` loop sees
  every name (`duration_budget_pbt.rs:915`).

Recommendation: (a). The flow runs tests with a fixed environment, so the
key stays stable in practice.

## Q3 Inputs that vary by draw

Proptest seeds each run from the OS random source, so a PBT can read
different files on different draws.

Options:

- a. Key = union of the reads of every recorded run. Each run that does run
  adds its reads. A file that only a rare draw reads can stay out of the
  union; a change to it is then missed for that draw.
- b. Always-run when two recordings of a binary differ outside the temp dir;
  else (a).
- c. Always-run for every binary that uses proptest.
- d. A fixed seed per key: the run is then the same function of its inputs,
  and the skip is exact. A skipped PBT does not draw new cases; that is a
  loss of search, not of correctness.

Evidence: 2 runs of each experiment binary read the same paths outside the
temp dir: 0 of 6 (petri-net), 0 of 39 (holon-logseq-db), 0 of 8
(holon-conditions) differ (analyse job log; temp paths left out, system
paths kept, see Draw dependence). Only 2 PBT binaries, 2 runs
each: a rare draw is not excluded.

Recommendation: (b) for the first version. Each skip loses only new draws;
the key still sees every file that a draw read in the past. (c) would put
most binaries back to always-run.

## Q4 Nondeterminism and outside state

The question: what does the key do with a read of a path outside the repo,
the toolchain, the system dirs and the run's private `$TMPDIR` (for example
the user's vault or `~/.config`), with a network call, and with a device or
socket path (`/dev/` other than `null`, `zero`, `random`, `urandom`)?

Options:

- a. Always-run on each of these. Exception: a fixed list of harness probes
  (terminfo under `HOME`), keyed like other files. Safe. Cost: a test that
  reads such a path runs every time.
- b. Key outside files by content like repo files; always-run only on the
  network and on devices or sockets. More keyed runs. Risk: an outside file
  that changes between the read and the end of the run, or that another
  process writes (a vault under sync), gives a key that does not match what
  the test saw.
- c. Always-run on outside reads and devices; key the network by the address
  that `connect` saw. Not safe: the reply of a server is not in the key.

Evidence: the 3 experiment binaries read no path outside the repo, the
toolchain, the system dirs and their temp dir, other than the terminfo
probes (analyse job log). The network and device rules are desk, not tested:
the experiment shim does not interpose `connect` or `getaddrinfo`.

Recommendation: (a). An outside read is rare in this repo (tests use temp
dirs), so (b) gains little for its risk.

Time and process ids are not inputs to a key. A test whose result depends on
time is flaky with or without a key.

## Q5 Granularity

Options:

- a. Per binary: one record per binary run. Simple; the flow already selects
  binaries.
- b. Per test: nextest starts one process per test, and each process would
  write its own `HELLO` with its argv. A skip then is a nextest filter. Desk,
  not tested: the experiment ran each binary with libtest in one process.
  The per-test records must also hold the reads of the shared harness start.

Recommendation: (a) first; (b) as a later step when the data shows large
binaries with mostly unchanged tests (for example `holon-integration-tests`).

## Q6 Failure mode

The question: what happens when the recording itself is not complete?
Failure cases:

- no `HELLO` of the test binary (the shim did not load);
- a spawn or exec without a `HELLO` of the child;
- an import outside the allow-list;
- a relative path that the shim cannot turn into an absolute path;
- a log line that does not parse, or a log write error;
- a read under Q4;
- a calibration hole for this binary;
- a red or cancelled run.

Options:

- a. Always-run on each case, never a key; the runner writes the reason on
  one line. Safe. Cost: a case that stays (for example a SIP child) makes
  the binary run every time.
- b. Retry the recording once on a case of the log kind (no `HELLO` of the
  test binary, a log line that does not parse, a log write error); always-run
  if the retry fails too; (a) for the other cases. Safe; costs one more run
  only when a recording fails.
- c. Store a key without the missing part and mark it "partial". Not safe: a
  change in the missing part is a silent miss.

Evidence: the planted job shows case 2 (`CHILD-UNSEEN -> always-run`) and a
silent raw-syscall read that only the import check turns into case 3. The
log-kind cases did not occur in the experiment; (b) is desk, not tested.

Recommendation: (a). (b) when the data shows that log failures are frequent.

## Section 5: every instance of the class

Keyword query (`test-input-key|input.key`): no reader of the #2007 key is on
the base. The hits are `input.key_cloned`, `answer_input(key…)`, a devlog
line, a built JS bundle and `prompt_text_input(key…)`. The #2007 key is not
yet on main, so no caller needs a change. Observed reads replace the
allow-list scan of the #2007 script test-input-key.py and keep its dep-info part as
the binary hash.

Shape query (630 hits on the base):

| Shape | Hits | Seen by M1 | Seen by M2 | Note |
|---|---|---|---|---|
| `env!("CARGO_MANIFEST_DIR")` | 8 | n/a | n/a | compile time; in the binary hash. The path it forms is read at run time: both see that read |
| `include_str!` | 188 | n/a | n/a | compile time; in the binary hash (dep-info) |
| `include_bytes!` | 10 | n/a | n/a | compile time; in the binary hash |
| `std::env::var` | 367 (106 of them `CARGO_MANIFEST_DIR`) | yes (`getenv`) | no | M2 sees no env |
| `Command::new` of a non-SIP binary (`current_exe`, `CARGO_BIN_EXE_*`, `env!("CARGO")`, `nbb`, `archlint`, PATH `bash`/`python3` from Homebrew) | 38 | yes (child `HELLO`) | yes | child reads seen; a PATH name can resolve to a SIP binary on another machine: the `HELLO` check catches it |
| `Command::new` of a SIP binary (`/bin/sh`, `sh`, `ps`, `/bin/ps`, `mkfifo`, `uptime`, `/bin/sleep`, `cp`, `footprint`, `chflags`, `open`, `/usr/bin/python3`) | 19 | spawn yes, child reads no: visible always-run | yes | |
| `Command::new` with `env_clear` (`holon-net-shell/src/effect.rs:768`, `probe.rs:25`) | inside the rows above | visible always-run (no `HELLO`) | yes | |
| `Command::new` of `xdg-open`, `rundll32` | 2 | not on macOS | not on macOS | |

A script with a `#!/usr/bin/env` shebang counts as a SIP spawn: `/usr/bin/env`
is a SIP binary, so the child drops the shim (visible always-run). Example:
the `nbb-logseq` children of holon-logseq-db (npm `.bin` entries; in tests
that are ignored by default). Desk, not tested: `nbb-logseq` is not
installed here.

Not in the shape query, but seen by the experiment: `std::env::vars_os`
(`duration_budget_pbt.rs:915`, `:1358`) is a whole-environment read; see Q2.

## Expected keyed share

Estimate on the base (159 test targets from `cargo metadata`: 86
integration test targets, 73 lib or bin targets with tests):

- Always-run by a SIP child at run time: the test targets that spawn a SIP
  binary in their own test code. From the shape query: holon-net-shell (7
  targets), holon-filesystem (`state_folder_bases`,
  `state_folder_staged_names`: `mkfifo` only when a draw picks a fifo),
  holon-netd `netd_start_pid_file`, holon `main`, holon-turso `main`,
  holon-loro `main`, holon-views `main`, holon-orgmode `main`,
  holon-integration-tests (1 to 3 targets; src spawns `cp`, `ps`,
  `footprint`), holon-mcp-client lib (spawns `/usr/bin/python3` in
  `child_transport.rs`). About 17 to 19 targets.
- Always-run by outside state or network: not measured beyond the 3
  binaries (0 of 3). Tests in this repo use temp dirs; the estimate takes a
  margin of 5 to 10 targets.
- Always-run by draw dependence (Q3 b): 0 of 2 PBT binaries in the
  experiment.
- So about 130 to 137 of 159 targets (82 to 86 %) keep a key, against about
  1 to 3 under the safe scan of #2007.

Assumption: the implementation shim interposes every path-taking import of
the test binaries, or the allow-list of Q1 holds each such import as "reads
only through interposed symbols". The experiment shim interposes 17 symbols
and none of `statfs`, `dlopen`, `fclonefileat`, `fcopyfile`, `fdopendir`,
`chdir`; holon-logseq-db imports all of them, and 15 of 44 built executables
in the lane `target/debug` import both `statfs` and `dlopen` (analyse job
log). Under the experiment shim, these binaries (for example those that link
sqlite or turso) fall to always-run by the import check, and the share falls
to well below the estimate. Not measured: an `nm -u` pass over all 159 test
binaries makes this term exact.

How to make it exact: the implementation card records every binary once
under M1 (one full test run, cost about equal to a normal run) and counts the
always-run reasons of Q6.

Options to raise the share later: spawn tools through non-SIP builds
(Homebrew `coreutils`, `procps`) in the tests; this is not proved here,
because a copied Apple binary keeps its signature and may still strip
`DYLD_*`.

## Option sets for Martin

- Q1: a (shim + import check + calibration: resolved symlinks, symlink
  components dropped, every M2-only path reported; start-up rule open) / a without calibration / b alone. Recommendation: a.
- Q1 start-up rule: a (separate baseline run; 2 required checks, not tested)
  / b (no rule; a person checks each report). Recommendation: none until a
  passes its 2 checks; until then b.
- Q2 whole env: a (whole env less the runner list) / b (always-run on
  `_NSGetEnviron`: every libtest binary) / c (only the `getenv` names; not
  safe). Recommendation: a.
- Q3: a / b / c / d. Recommendation: b.
- Q4: a (always-run on outside reads, network, devices) / b (key outside
  files by content) / c (key the network by address; not safe).
  Recommendation: a.
- Q5: a (per binary first) / b (per test now). Recommendation: a.
- Q6: a (always-run on every failure case) / b (retry the recording once on
  a log failure) / c (partial key; not safe). Recommendation: a.
