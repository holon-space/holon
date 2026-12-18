#!/usr/bin/env python3
"""Properties of the verdict of scripts/planted-fault.sh, over drawn nextest outcomes.

Run: `python3 scripts/test-planted-fault.py` (CASES=<n>, SEED=<s>).
Each case builds a temp tree with a copy of the script, a justfile that defines CANON, and a stub `cargo` first on
PATH. The stub appends the drawn hit lines to $HOLON_PLANTED_FAULT_HITS, prints the drawn log (a compile error, a
"no tests to run" line or test results) and exits with the drawn nextest exit code.
Properties, per case:
- (a) the verdict line and exit are: no-verdict/2 when nextest exited with neither 0 nor 100; else not-reached/1
  with 0 hit lines; else red/0 on 100 and survived/1 on 0;
- (b) the line reports the hit count and nextest exit;
- (c) cargo ran once as `nextest run <CANON> --no-tests=fail -E <filter>`, with the fault switched on and an
  absolute hits path.
Generators: exit codes 0, 100, 101 (with a compile-error log), 4 (no tests) or another code; 0-3 hit lines, one per
drawn pid. The fixed examples run first through the same properties.
"""
import os
import random
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
SCRIPT = Path("scripts/planted-fault.sh")
FAULT = "holon-filesystem::store-moved-reads-refused"
FILTER = "package(holon-filesystem) and test(writeback)"
CANON = "--workspace --features a/pbt,b/pbt"
LOGS = {
    101: "error[E0308]: mismatched types\nerror: could not compile `holon-filesystem`\n",
    4: "error: no tests to run\n",
}

# (nextest exit, hit lines)
EXAMPLES = {
    "a red with a hit": (100, 1),
    "a red with no hit is not-reached": (100, 0),
    "a green with a hit survived": (0, 2),
    "a green with no hit is not-reached": (0, 0),
    "a compile error": (101, 0),
    "no tests ran": (4, 0),
    "a hit, then the run aborted with an unknown code": (96, 1),
}


def expected(rc, hits):
    if rc not in (0, 100):
        return "no-verdict", 2
    if hits == 0:
        return "not-reached", 1
    return ("red", 0) if rc == 100 else ("survived", 1)


def stub(calls, rc, hits, log):
    lines = "".join(f'echo "$HOLON_PLANTED_FAULT {4000 + i}" >> "$HOLON_PLANTED_FAULT_HITS"\n' for i in range(hits))
    return (f'#!/bin/sh\nprintf "%s\\n" "$HOLON_PLANTED_FAULT" "$HOLON_PLANTED_FAULT_HITS" "$@" > "{calls}"\n'
            f"{lines}printf '%s' '{log}'\nexit {rc}\n")


def check(label, rc, hits):
    with tempfile.TemporaryDirectory() as d:
        root = Path(d)
        (root / SCRIPT).parent.mkdir(parents=True)
        shutil.copy(REPO / SCRIPT, root / SCRIPT)
        (root / "justfile").write_text(f'CANON := "{CANON}"\n')
        stubs = root / "stubs"
        stubs.mkdir()
        calls = root / "cargo-call"
        log = LOGS.get(rc, "test result: ok\n" if rc == 0 else "FAIL [ 0.1s] holon-filesystem t\n")
        (stubs / "cargo").write_text(stub(calls, rc, hits, log))
        (stubs / "cargo").chmod(0o755)
        env = {k: v for k, v in os.environ.items() if not k.startswith("HOLON_PLANTED_FAULT")}
        env["PATH"] = f"{stubs}:{env['PATH']}"
        r = subprocess.run(["bash", str(SCRIPT), FAULT, "--", FILTER], cwd=root, env=env,
                           capture_output=True, text=True)
        call = calls.read_text().splitlines() if calls.exists() else None
    verdict, code = expected(rc, hits)
    problems = []
    lines = [line for line in r.stdout.splitlines() if line.startswith("planted-fault: ")]
    if len(lines) != 1 or lines[0].split()[1] != verdict or r.returncode != code:
        problems.append(f"(a) verdict lines {lines}, exit {r.returncode}; want {verdict}, exit {code}")
    elif f" hits={hits} " not in lines[0] or f" nextest-exit={rc} " not in lines[0]:
        problems.append(f"(b) {lines[0]!r} does not report hits={hits} nextest-exit={rc}")
    want_args = ["nextest", "run", *CANON.split(), "--no-tests=fail", "-E", FILTER]
    if call is None or call[0] != FAULT or not call[1].startswith("/") or call[2:] != want_args:
        problems.append(f"(c) cargo call {call}, want [{FAULT}, <absolute hits path>, *{want_args}]")
    return [f"{label}: rc={rc} hits={hits}: {p}\n  stdout: {r.stdout!r}\n  stderr: {r.stderr!r}"
            for p in problems]


def draw(rng):
    rc = rng.choice([0, 100, 101, 4, rng.choice([1, 2, 96, 102, 255])])
    return rc, rng.randint(0, 3)


def main():
    seed = int(os.environ.get("SEED", random.randrange(2**32)))
    cases = int(os.environ.get("CASES", "40"))
    print(f"SEED={seed} CASES={cases}")
    rng = random.Random(seed)
    failures = []
    for label, (rc, hits) in EXAMPLES.items():
        failures += check(f"example '{label}'", rc, hits)
    for i in range(cases):
        failures += check(f"draw {i}", *draw(rng))
    for f in failures:
        print(f"FAIL {f}")
    if failures:
        sys.exit(1)
    print(f"PASS {len(EXAMPLES)} examples and {cases} draws")


if __name__ == "__main__":
    main()
