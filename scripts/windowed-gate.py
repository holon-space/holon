#!/usr/bin/env python3
"""Windowed GPUI gate: every holon-gpui test binary as its own process.

Usage: scripts/windowed-gate.py --features <cargo features> --log-dir <dir> --tree <40-hex commit id>
       [--jobs N] [--timeout SECONDS] [--unit UNIT ...]

--unit (repeatable; default: the lines of $WINDOWED_GATE_UNITS) runs only those units; an
unknown unit exits 2.

The windowed suite is every test binary of the holon-gpui package (the lib,
the one `main` binary of `frontends/gpui/tests/*.rs` and the `harness = false`
targets; `windowed_log_capture` pins that each one declares the shared
`test_init`). The unit is a binary, except that a `main` binary splits into one
unit per top-level module, the former per-file binary. Each unit runs alone under
`cargo nextest run --test-threads 1`, up to JOBS units at once, and is killed
(whole process group) after TIMEOUT seconds and reported HUNG.

A failing binary's nextest log is classified by scripts/keystone-known-reds.sh
against docs/Testing/KeystoneKnownReds.md (see docs/Testing/WindowedKnownReds.md):
all signatures registered -> KNOWN-RED (pass with note); anything else -> RED.
Every log that did not hang prints the classifier's `--stale` reports.

Exit 0: every binary PASS or KNOWN-RED. Exit 1: any RED or HUNG.
With $GATE_IDS_FILE set, a run whose bad units are all RED writes `failed <unit>` per RED unit
there; a HUNG unit names no test, so a run with one writes none.
After the FAIL line of each RED or HUNG unit, one `unit-log: <unit> <log> sha256=<hex>` line per log of that unit
(first run and rerun) records the log's hash when the gate ends; scripts/flow-checks/tests-cover-diff.py reads it.
A run first deletes the unit logs and classifier files of earlier runs in its log dir, so the dir holds this run's only.
Each unit log starts with the BASE:/TREE:/STARTED: header of scripts/flow-checks/run-step.sh; BASE is $BASE, else `(unset)`;
TREE is the required `--tree` argument (the caller names the commit under test; the gate runs no VCS command for it).

The hang-watchdog proof (frontends/gpui/tests/support/watchdog.rs), over the tests of the units that did not hang;
a failing test makes its unit RED and is named:
- W1: every test that ran has an arm record (binary id, test name, budget) in $HOLON_WATCHDOG_RECORD, which the
  gate sets to `<log dir>/watchdog-records.tsv` and empties first.
- W2: each recorded budget + MARGIN s is at or below the nextest cap of its test: `period x terminate-after` of the
  first `[[profile.default.overrides]]` with a `slow-timeout` whose filter nextest matches to the test (one
  `cargo nextest list` per such override), else of `[profile.default]`. A cap or filter it cannot read stops the gate.
- TIMEOUT net: a nextest TIMEOUT of a holon-gpui test, registered known red or not.
"""
import argparse
import hashlib
import json
import os
import re
import signal
import subprocess
import sys
import time
import tomllib
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
CLASSIFIER = REPO / "scripts" / "keystone-known-reds.sh"
# The suite this gate runs; `timing-split.py resolve` reads it to check that
# every one of these tests is in the `windowed` test group.
INVENTORY = "package(holon-gpui)"
NEXTEST_TOML = REPO / ".config" / "nextest.toml"
# The watchdog must abort, and print its line, this long before nextest's cap kills the test.
MARGIN = 10
SLOW_KEYS = {"period", "terminate-after", "grace-period"}
MILLIS = {"ms": 1, "msec": 1, "s": 1000, "sec": 1000, "secs": 1000, "second": 1000, "seconds": 1000,
          "m": 60_000, "min": 60_000, "mins": 60_000, "minute": 60_000, "minutes": 60_000,
          "h": 3_600_000, "hr": 3_600_000, "hrs": 3_600_000, "hour": 3_600_000, "hours": 3_600_000}
PERIOD_PART = re.compile(r"\s*(\d+)\s*([a-z]+)")
TIMEOUT_LINE = re.compile(r"\s*TIMEOUT \[[^\]]*\] (?:\(\s*\d+/\d+\) )?(holon-gpui\S*) (\S+)\s*")


class ConfigError(Exception):
    """A nextest cap or filter the gate cannot read: the gate stops rather than skip it."""


def period_seconds(text: str) -> float:
    """The seconds of a nextest `period` (humantime: `30s`, `1m`, `1m 30s`, `1min30s`)."""
    pos, millis = 0, 0
    while pos < len(text.rstrip()):
        m = PERIOD_PART.match(text, pos)
        if not m or m.group(2) not in MILLIS:
            raise ValueError(f"cannot read the period {text!r} at {text[pos:]!r}")
        millis += int(m.group(1)) * MILLIS[m.group(2)]
        pos = m.end()
    if pos == 0:
        raise ValueError(f"empty period {text!r}")
    return millis / 1000


def cap_seconds(slow, where: str) -> float:
    """`period x terminate-after` of one `slow-timeout` value."""
    if not isinstance(slow, dict):
        raise ConfigError(f"{where}: slow-timeout {slow!r} has no terminate-after, so it sets no cap")
    if unknown := sorted(set(slow) - SLOW_KEYS):
        raise ConfigError(f"{where}: slow-timeout has keys the gate cannot read: {unknown}")
    after = slow.get("terminate-after")
    if type(after) is not int or after < 1:
        raise ConfigError(f"{where}: slow-timeout needs a positive integer terminate-after, got {after!r}")
    if not isinstance(slow.get("period"), str):
        raise ConfigError(f"{where}: slow-timeout needs a period string, got {slow.get('period')!r}")
    try:
        return period_seconds(slow["period"]) * after
    except ValueError as e:
        raise ConfigError(f"{where}: {e}") from e


def cap_rules(config: dict):
    """(the cap of [profile.default], [(where, filter, cap)] of its overrides that set one, in order)."""
    profile = config.get("profile", {}).get("default")
    if not isinstance(profile, dict) or "slow-timeout" not in profile:
        raise ConfigError("[profile.default] sets no slow-timeout")
    rules = []
    for i, o in enumerate(profile.get("overrides", []), 1):
        if "slow-timeout" not in o:
            continue
        where = f"[[profile.default.overrides]] #{i} (filter {o.get('filter')!r})"
        if "platform" in o:
            raise ConfigError(f"{where}: a platform key, which the gate cannot evaluate")
        if not isinstance(o.get("filter"), str):
            raise ConfigError(f"{where}: no filter")
        rules.append((where, o["filter"], cap_seconds(o["slow-timeout"], where)))
    return cap_seconds(profile["slow-timeout"], "[profile.default]"), rules


def caps_of(tests, default_cap: float, rules, matches) -> dict:
    """{test: cap} for each (binary id, name) of `tests`; `matches[i]` is the set nextest matches to `rules[i]`."""
    caps = {}
    for test in tests:
        caps[test] = next((cap for (_, _, cap), m in zip(rules, matches, strict=True) if test in m), default_cap)
    return caps


def unarmed(tests, records: dict) -> list:
    """W1: the tests that ran with no arm record."""
    return sorted(t for t in tests if t not in records)


def over_cap(records: dict, caps: dict) -> list:
    """W2: (test, budget, cap) of each recorded test of `caps` whose budget + MARGIN exceeds its cap."""
    return sorted((t, b, caps[t]) for t, b in records.items() if t in caps and b + MARGIN > caps[t])


def timeouts(log_text: str) -> list:
    """The net: (binary id, name) of each holon-gpui test nextest ended by TIMEOUT."""
    return sorted({m.groups() for line in log_text.splitlines() if (m := TIMEOUT_LINE.fullmatch(line))})


def read_records(text: str) -> dict:
    """{(binary id, test): budget} of the arm records; a line that is not a record stops the gate."""
    records = {}
    for line in text.splitlines():
        parts = line.split("\t")
        if len(parts) != 3 or not parts[2].isdigit():
            raise ConfigError(f"not an arm record: {line!r}")
        key, budget = (parts[0], parts[1]), int(parts[2])
        if records.setdefault(key, budget) != budget:
            raise ConfigError(f"two budgets for {key}: {records[key]} and {budget}")
    return records


def default_jobs() -> int:
    """The host default, capped by the job's core share when $FLOW_JOB_CORES names one."""
    host = max(1, min(4, (os.cpu_count() or 4) // 4))
    cores = os.environ.get("FLOW_JOB_CORES")
    if cores is None:
        return host
    if not cores.isascii() or not cores.isdigit() or cores.startswith("0"):
        sys.exit(f"windowed-gate: FLOW_JOB_CORES must be a positive integer, got '{cores}'")
    return min(host, int(cores))


def build(features: str, log_dir: Path) -> list[str]:
    """Compile once; every later nextest call reuses the build via the two
    metadata files, so a binary's wall time is its tests, not a cargo re-check."""
    bm, cm = log_dir / "binaries-metadata.json", log_dir / "cargo-metadata.json"
    with open(bm, "wb") as fh:
        subprocess.run(["cargo", "nextest", "list", "--workspace", "--features", features,
                        "--list-type", "binaries-only", "--message-format", "json",
                        "--cargo-quiet"], cwd=REPO, check=True, stdout=fh)
    with open(cm, "wb") as fh:
        subprocess.run(["cargo", "metadata", "--format-version", "1", "--locked"],
                       cwd=REPO, check=True, stdout=fh)
    return ["--binaries-metadata", str(bm), "--cargo-metadata", str(cm), "--workspace-remap", "."]


def nextest_args(reuse: list[str], filt: str) -> list[str]:
    return ["cargo", "nextest", "run", *reuse, "-E", filt, "--no-fail-fast", "--no-tests=fail",
            "--test-threads", "1", "--color", "never"]


def matching(suites: dict) -> set:
    """(binary id, test name) of every test of nextest's list output that its filter matches."""
    return {(binary_id, name) for binary_id, suite in suites.items()
            for name, tc in suite["testcases"].items()
            if not tc.get("ignored") and tc.get("filter-match", {}).get("status") == "matches"}


def units(suites: dict) -> list[tuple[str, str, tuple]]:
    """(unit, nextest filter, its tests as (binary id, name)) per binary, or per
    top-level module of a `main` binary."""
    found: dict[str, list] = {}
    for binary_id, name in sorted(matching(suites)):
        if suites[binary_id]["binary-name"] == "main":
            module = name.split("::", 1)[0]
            unit = f"{binary_id} {module}"
            filt = f"binary_id(={binary_id}) & test(/^{module}::/)"
        else:
            unit, filt = binary_id, f"binary_id(={binary_id})"
        found.setdefault(unit, [unit, filt, ()])[2] += ((binary_id, name),)
    return sorted(tuple(u) for u in found.values())


def nextest_list(reuse: list[str], filt: str) -> subprocess.CompletedProcess:
    return subprocess.run(["cargo", "nextest", "list", *reuse, "-E", filt, "--message-format", "json"],
                          cwd=REPO, capture_output=True, text=True, check=False)


def inventory(reuse: list[str]) -> list[tuple[str, str, tuple]]:
    out = nextest_list(reuse, INVENTORY)
    if out.returncode != 0:
        raise ConfigError(f"nextest refused the inventory filter {INVENTORY!r}: {out.stderr.strip()}")
    return units(json.loads(out.stdout)["rust-suites"])


def test_caps(reuse: list[str], tests) -> dict:
    """{test: cap} for `tests`, from .config/nextest.toml and one nextest list per override that sets a cap."""
    default_cap, rules = cap_rules(tomllib.loads(NEXTEST_TOML.read_text()))
    start, matches = time.monotonic(), []
    for where, filt, _ in rules:
        out = nextest_list(reuse, f"{INVENTORY} & ({filt})")
        if out.returncode != 0:
            raise ConfigError(f"{where}: nextest refused the filter: {out.stderr.strip()}")
        matches.append(matching(json.loads(out.stdout)["rust-suites"]))
    print(f"windowed-gate: caps: {len(rules)} overrides with a slow-timeout, {len(rules)} nextest list calls in "
          f"{time.monotonic() - start:.1f}s", flush=True)
    return caps_of(tests, default_cap, rules, matches)


def descendants(root: int) -> list[int]:
    """All transitive children of `root`, from one `ps` snapshot. nextest puts
    each test in its own process group, so a group kill of nextest misses them."""
    out = subprocess.run(["ps", "-axo", "pid=,ppid="], check=True,
                         stdout=subprocess.PIPE, text=True).stdout
    kids: dict[int, list[int]] = {}
    for line in out.splitlines():
        pid, ppid = map(int, line.split())
        kids.setdefault(ppid, []).append(pid)
    found, todo = [], [root]
    while todo:
        for kid in kids.get(todo.pop(), []):
            found.append(kid)
            todo.append(kid)
    return found


def alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


# BASE and TREE of every unit log's header: read once in main, before the units run in parallel.
RUN: dict[str, str] = {}


def log_header() -> bytes:
    return (f"BASE: {RUN['base']}\nTREE: {RUN['tree']}\n"
            f"STARTED: {time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime())}\n").encode()


def run_cmd(cmd: list[str], log: Path, timeout: int) -> tuple[int, bool, int]:
    """Returns (rc, hung, killed_descendants). On timeout the whole descendant
    tree is snapshotted BEFORE anything dies (killing nextest first would
    re-parent the tests to init and hide them), killed, and verified gone."""
    with open(log, "wb") as fh:
        fh.write(log_header())
        fh.flush()
        proc = subprocess.Popen(cmd, cwd=REPO, stdout=fh, stderr=subprocess.STDOUT,
                                start_new_session=True)
        try:
            return proc.wait(timeout=timeout), False, 0
        except subprocess.TimeoutExpired:
            pass
        tree = descendants(proc.pid)
        for pid in tree:
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        os.killpg(proc.pid, signal.SIGKILL)
        proc.wait()
        deadline = time.monotonic() + 10
        while any(alive(p) for p in tree) and time.monotonic() < deadline:
            time.sleep(0.2)
        survivors = [p for p in tree if alive(p)]
        if survivors:
            raise RuntimeError(f"windowed-gate: processes survived the timeout kill: {survivors} ({log})")
        return -9, True, len(tree)


def run_one(unit: str, filt: str, tests: int, reuse: list[str], log_dir: Path, timeout: int,
            suffix: str = "") -> dict:
    log = log_dir / (unit.replace("::", "__").replace(" ", "__").replace("/", "_") + suffix + ".log")
    start = time.monotonic()
    rc, hung, killed = run_cmd(nextest_args(reuse, filt), log, timeout)
    wall = time.monotonic() - start
    if not hung:
        sys.stdout.write(subprocess.run([str(CLASSIFIER), "--stale", str(log)], cwd=REPO, stdout=subprocess.PIPE,
                                        text=True, check=True).stdout)
    if hung:
        verdict = "HUNG"
    elif rc == 0:
        verdict = "PASS"
    else:
        cls = subprocess.run([str(CLASSIFIER), str(log)], cwd=REPO,
                             stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        (log_dir / (log.stem + ".classified")).write_text(cls.stdout)
        verdict = "KNOWN-RED" if cls.returncode == 0 and "known-red:" in cls.stdout else "RED"
    return {"binary": unit, "filter": filt, "tests": tests, "wall": wall, "verdict": verdict,
            "log": log, "orphans_killed": killed}


def settle(first: dict, rerun) -> dict:
    """A RED or HUNG binary is re-run once alone; a pass there makes it FLAKY."""
    if first["verdict"] not in ("RED", "HUNG"):
        return first
    second = rerun(first)
    second["first"] = first
    if second["verdict"] == "PASS":
        second["verdict"] = "FLAKY"
    return second


LEDGER = Path.home() / ".holon-gate" / "windowed-ledger.tsv"


def commit_id() -> str:
    out = subprocess.run(["jj", "--ignore-working-copy", "log", "-r", "@-", "--no-graph",
                          "-T", "commit_id.short()"], cwd=REPO, stdout=subprocess.PIPE, text=True)
    return out.stdout.strip() if out.returncode == 0 and out.stdout.strip() else "unknown"


def record_and_report(results: list[dict], ledger: Path = LEDGER) -> None:
    """Append FLAKY/RED/HUNG verdicts, then show the last 30 days' top flakes."""
    ledger.parent.mkdir(parents=True, exist_ok=True)
    today, commit = time.strftime("%Y-%m-%d"), commit_id()
    with open(ledger, "a") as fh:
        for r in results:
            if r["verdict"] in ("FLAKY", "RED", "HUNG"):
                logs = ",".join(str(x) for x in (r["first"]["log"], r["log"])) if "first" in r else str(r["log"])
                fh.write("\t".join([today, commit, r["binary"], r["verdict"], logs]) + "\n")
    cutoff = time.strftime("%Y-%m-%d", time.localtime(time.time() - 30 * 86400))
    flaky: dict[str, int] = {}
    for line in ledger.read_text().splitlines():
        date, _, binary, verdict, *_ = line.split("\t")
        if verdict == "FLAKY" and date >= cutoff:
            flaky[binary] = flaky.get(binary, 0) + 1
    if flaky:
        print(f"windowed-gate: top FLAKY binaries, last 30 days ({ledger}):")
        for binary, n in sorted(flaky.items(), key=lambda kv: -kv[1])[:5]:
            print(f"  {n:>3}x {binary}")


def commit_hex(text: str) -> str:
    if not re.fullmatch(r"[0-9a-f]{40}", text):
        raise argparse.ArgumentTypeError(f"not a 40-hex commit id: {text!r}")
    return text


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--features", required=True)
    ap.add_argument("--log-dir", required=True, type=Path)
    ap.add_argument("--jobs", type=int, default=int(os.environ.get("WINDOWED_GATE_JOBS", default_jobs())))
    ap.add_argument("--timeout", type=int, default=int(os.environ.get("WINDOWED_GATE_TIMEOUT", 900)))
    ap.add_argument("--unit", action="append")
    ap.add_argument("--tree", required=True, type=commit_hex)
    args = ap.parse_args()
    wanted = args.unit or [u for u in os.environ.get("WINDOWED_GATE_UNITS", "").splitlines() if u]
    args.log_dir.mkdir(parents=True, exist_ok=True)
    for old in [*args.log_dir.glob("*.log"), *args.log_dir.glob("*.classified")]:
        old.unlink()
    RUN["base"] = os.environ.get("BASE") or "(unset)"
    RUN["tree"] = args.tree
    # Test processes start in their package dir, so a relative path would miss the file.
    record_file = (args.log_dir / "watchdog-records.tsv").resolve()
    record_file.write_text("")
    os.environ["HOLON_WATCHDOG_RECORD"] = str(record_file)

    reuse = build(args.features, args.log_dir)
    try:
        binaries = inventory(reuse)
    except ConfigError as e:
        print(f"windowed-gate: {e}", file=sys.stderr)
        return 1
    if not binaries:
        print("windowed-gate: the holon-gpui inventory is empty — the filter is wrong", file=sys.stderr)
        return 1
    if wanted:
        if unknown := sorted(set(wanted) - {b for b, *_ in binaries}):
            print(f"windowed-gate: no such unit: {', '.join(unknown)}", file=sys.stderr)
            return 2
        binaries = [u for u in binaries if u[0] in wanted]
    try:
        caps = test_caps(reuse, [t for *_, tests in binaries for t in tests])
    except ConfigError as e:
        print(f"windowed-gate: {e}", file=sys.stderr)
        return 1
    print(f"windowed-gate: {len(binaries)} units, {sum(len(t) for *_, t in binaries)} tests, "
          f"jobs={args.jobs}, per-unit timeout={args.timeout}s", flush=True)

    t0 = time.monotonic()
    results = []
    with ThreadPoolExecutor(max_workers=args.jobs) as pool:
        futures = [pool.submit(run_one, b, f, len(t), reuse, args.log_dir, args.timeout)
                   for b, f, t in binaries]
        for fut in futures:
            r = fut.result()
            results.append(r)
            print(f"{r['verdict']:<9} {r['binary']}  tests={r['tests']}  wall={r['wall']:.1f}s  log={r['log']}",
                  flush=True)
    suspects = [r for r in results if r["verdict"] in ("RED", "HUNG")]
    if suspects:
        print(f"windowed-gate: re-running {len(suspects)} red/hung binaries alone, once", flush=True)
    settled = []
    for r in results:
        r = settle(r, lambda f: run_one(f["binary"], f["filter"], f["tests"], reuse, args.log_dir,
                                        args.timeout, suffix=".rerun"))
        if "first" in r:
            print(f"{r['verdict']:<9} {r['binary']}  rerun wall={r['wall']:.1f}s  "
                  f"logs={r['first']['log']} {r['log']}", flush=True)
        settled.append(r)
    results = settled
    wall = time.monotonic() - t0
    try:
        records = read_records(record_file.read_text())
    except (ConfigError, OSError) as e:
        print(f"windowed-gate: the arm records {record_file}: {e}", file=sys.stderr)
        return 1
    tests_of = {b: t for b, _, t in binaries}
    checked = [r for r in results if r["verdict"] != "HUNG"]
    for r in checked:
        logs = [r["first"]["log"], r["log"]] if "first" in r else [r["log"]]
        r["proof"] = ([f"W1 no arm record: {b} {n}" for b, n in unarmed(tests_of[r["binary"]], records)] +
                      [f"W2 budget {budget} s + {MARGIN} s is over the nextest cap {cap:g} s: {b} {n}"
                       for (b, n), budget, cap in over_cap(records, {t: caps[t] for t in tests_of[r["binary"]]})] +
                      [f"TIMEOUT net: nextest killed {b} {n} at its cap"
                       for b, n in sorted({t for log in logs for t in timeouts(log.read_text(errors="replace"))})])
        if r["proof"]:
            r["verdict"] = "RED"
    proved = [t for r in checked for t in tests_of[r["binary"]]]
    print(f"windowed-gate: watchdog proof: {len(proved)} tests, {sum(t in records for t in proved)} with a record, "
          f"{len(proved)} caps checked, {sum(len(r['proof']) for r in checked)} failures", flush=True)

    serial = sum(r["wall"] for r in results)
    count = {v: sum(r["verdict"] == v for r in results)
             for v in ("PASS", "KNOWN-RED", "FLAKY", "RED", "HUNG")}
    bad = [r for r in results if r["verdict"] in ("RED", "HUNG")]
    print(f"windowed-gate: wall={wall:.1f}s serial-sum={serial:.1f}s " +
          " ".join(f"{k}={v}" for k, v in count.items()))
    for r in results:
        if r["verdict"] == "KNOWN-RED":
            print(f"  note: {r['binary']} is a registered known red "
                  f"(see {r['log'].with_suffix('.classified')})")
        elif r["verdict"] == "FLAKY":
            print(f"  note: {r['binary']} FLAKY: failed ({r['first']['verdict']}, {r['first']['log']}), "
                  f"passed alone on re-run ({r['log']})")
    for r in results:
        if r.get("orphans_killed") or r.get("first", {}).get("orphans_killed"):
            print(f"  note: ORPHAN-KILLED {r['binary']}: descendant processes outlived the timeout "
                  f"and were killed (all verified gone)")
    record_and_report(results)
    for r in bad:
        print(f"  FAIL: {r['verdict']} {r['binary']} (log {r['log']})", file=sys.stderr)
        for why in r.get("proof", []):
            print(f"    {why}", file=sys.stderr)
    for r in bad:
        for log in ([r["first"]["log"]] if "first" in r else []) + [r["log"]]:
            print(f"  unit-log: {r['binary']} {log} sha256={hashlib.sha256(log.read_bytes()).hexdigest()}")
    if bad and os.environ.get("GATE_IDS_FILE") and all(r["verdict"] == "RED" for r in bad):
        with open(os.environ["GATE_IDS_FILE"], "a") as fh:
            fh.writelines(f"failed {r['binary']}\n" for r in bad)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
