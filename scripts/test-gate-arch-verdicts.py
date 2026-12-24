#!/usr/bin/env python3
"""`just gate-arch` runs every check, prints one verdict line per check and fails iff a check failed.

Run: `python3 scripts/test-gate-arch-verdicts.py`.
Each example runs the real recipe text in a scratch folder where every check is a stub that prints one line and
exits with the example's code, and asserts:
- one `PASS <check>` or `FAIL <check> (exit N)` line per check, in recipe order, N the stub's own exit;
- the recipe exits non-zero iff a check failed;
- each check's log holds the check's output.
An example list, not drawn cases: the input is which checks are red, and the list holds one example per class
(none, the first, two, the last, one in between).
"""
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
# (check name, what the stub replaces, its log under target/gate-logs or None), in recipe order.
# `cargo <word>`: the one cargo stub answers as this check when its arguments hold <word>.
CHECKS = [
    ("gate-arch-verdicts", "scripts/test-gate-arch-verdicts.py", "gate-arch-verdicts.log"),
    ("run-step-header", "scripts/flow-checks/test-run-step-header.py", "gate-arch-run-step-header.log"),
    ("select-tests-registry-data", "scripts/test-select-tests-registry-data.py",
     "gate-arch-select-tests-registry-data.log"),
    ("select-tests-dev-edges", "scripts/test-select-tests-dev-edges.py", "gate-arch-select-tests-dev-edges.log"),
    ("light-paths-gate", "scripts/test-light-paths-gate.py", "gate-arch-light-paths-gate.log"),
    ("release-shape-shipped-shapes", "scripts/test-release-shape-shipped-shapes.py",
     "gate-arch-release-shape-shipped-shapes.log"),
    ("planted-faults-off", "cargo planted-faults", "gate-arch-planted-faults-off.log"),
    ("gate-integrate-tmpdir", "scripts/test-gate-integrate-tmpdir.py", "gate-arch-gate-integrate-tmpdir.log"),
    ("gate-integrate-reuse", "scripts/test-gate-integrate-reuse.py", "gate-arch-gate-integrate-reuse.log"),
    ("windowed-gate-logs", "scripts/flow-checks/test-windowed-gate-logs.py", "gate-arch-windowed-gate-logs.log"),
    ("windowed-gate-unit-logs", "scripts/test-windowed-gate-unit-logs.py", "gate-arch-windowed-gate-unit-logs.log"),
    ("lane-nextest", "scripts/test-lane-nextest.py", "gate-arch-lane-nextest.log"),
    ("architecture_rules", "cargo architecture_rules", "gate-arch.log"),
]
HELPERS = ("scripts/side-by-side.sh", "scripts/side-by-side.py")
NAMES = [name for name, _, _ in CHECKS]
EXAMPLES = [
    set(),
    {"gate-arch-verdicts"},
    {"run-step-header", "windowed-gate-logs", "windowed-gate-unit-logs"},
    {"architecture_rules"},
    {"gate-integrate-tmpdir"},
    {"planted-faults-off"},
]
VERDICT = re.compile(r"PASS [\w-]+|FAIL [\w-]+ \(exit \d+\)")


def last_lines(recipe):
    """check name -> a last line that the recipe takes for green."""
    found = re.findall(r"^ *check \w+ ([\w-]+) \S+ '([^']+)' ", recipe, re.M)
    return {name: last.split("|")[0].replace("*", "0") for name, last in found}


def stub(name, code, last):
    # Python, so the stub also runs when the recipe calls it as `python3 <script>`.
    return f'#!/usr/bin/env python3\nprint("stub {name} ran")\nprint({last!r})\nraise SystemExit({code})\n'


def cargo_stub(exits, last):
    cases = [(replaces.split()[1], name, exits[name], last[name]) for name, replaces, _ in CHECKS if replaces.startswith("cargo ")]
    return ("#!/usr/bin/env python3\nimport sys\nargs = sys.argv[1:]\n"
            f"for word, name, code, last in {cases!r}:\n"
            "    if word in args:\n        print(f'stub {name} ran')\n        print(last)\n        raise SystemExit(code)\n"
            "raise SystemExit(f'cargo stub: no check matches {args}')\n")


def run(scratch, recipe, red):
    exits = {name: 3 + i if name in red else 0 for i, name in enumerate(NAMES)}
    last = last_lines(recipe)
    (scratch / "stubs").mkdir(exist_ok=True)
    (scratch / "scripts").mkdir(exist_ok=True)
    for helper in HELPERS:
        shutil.copy2(REPO / helper, scratch / helper)
    for name, replaces, _ in CHECKS:
        cargo = replaces.startswith("cargo ")
        path = scratch / ("stubs/cargo" if cargo else replaces)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(cargo_stub(exits, last) if cargo else stub(name, exits[name], last[name]))
        path.chmod(0o755)
    (scratch / "justfile").write_text(f'CANON := "--stubbed"\n\n{recipe}')
    logs = scratch / "target/gate-logs"
    for log in logs.glob("*.log") if logs.exists() else []:
        log.unlink()
    env = {**os.environ, "PATH": f"{scratch / 'stubs'}:{os.environ['PATH']}"}
    r = subprocess.run(["just", "gate-arch"], cwd=scratch, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                       text=True)
    return r.returncode, r.stdout, exits


def problems(rc, out, exits, scratch):
    want = [f"FAIL {n} (exit {exits[n]})" if exits[n] else f"PASS {n}" for n in NAMES]
    got = [line for line in out.splitlines() if VERDICT.fullmatch(line)]
    bad = []
    if got != want:
        bad.append(f"verdict lines {got}, want {want}")
    if (rc != 0) != any(exits.values()):
        bad.append(f"exit {rc} with red checks {[n for n in NAMES if exits[n]]}")
    for name, _, log in CHECKS:
        path = scratch / "target/gate-logs" / log if log else None
        if path and f"stub {name} ran" not in (path.read_text() if path.exists() else ""):
            bad.append(f"log {log} lacks the output of {name}")
    return bad


def main():
    recipe = subprocess.run(["just", "--show", "gate-arch"], cwd=REPO, check=True, capture_output=True,
                            text=True).stdout
    failures = []
    with tempfile.TemporaryDirectory() as scratch:
        scratch = Path(scratch)
        for red in EXAMPLES:
            rc, out, exits = run(scratch, recipe, red)
            bad = problems(rc, out, exits, scratch)
            print(f"red {sorted(red)}: exit {rc}, {'PASS' if not bad else 'FAIL'}")
            failures += [f"EXAMPLES entry {sorted(red)}: {b}\n" + "\n".join("  | " + line for line in
                                                                           out.splitlines()[-20:]) for b in bad]
    for failure in failures:
        print(f"FAIL: {failure}")
    print(f"test-gate-arch-verdicts: {len(failures)} failure(s)")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
