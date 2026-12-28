#!/usr/bin/env python3
"""`just gate-arch` runs every check, prints one verdict line per check and fails iff a check failed.

Run: `python3 scripts/test-gate-arch-verdicts.py`.
Each example runs the real recipe text in a scratch folder where every check is a stub that prints one line and
exits with the example's code, and asserts:
- one `PASS <check>` or `FAIL <check> (exit N)` line per check, in recipe order, N the stub's own exit;
- the recipe exits non-zero iff a check failed;
- each check's log holds the check's output;
- a check of CONDITIONAL is left out only for a list of changed paths that names others; it runs for an empty list and is
  red with the list program's exit when that fails. No list decides whether another check runs.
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
    ("select-tests-self-check", "scripts/select-tests.py", "gate-arch-select-tests-self-check.log"),
    ("own-locks", "scripts/test_own_locks_resolve.py", "gate-arch-own-locks.log"),
    ("owned-known-reds", "scripts/flow-checks/test-owned-known-reds.py", "gate-arch-owned-known-reds.log"),
    ("tests-cover-diff", "scripts/flow-checks/test-tests-cover-diff.py", "gate-arch-tests-cover-diff.log"),
    ("undeclared-test-files", "scripts/flow-checks/test-undeclared-test-files.py", "gate-arch-undeclared-test-files.log"),
    ("select-tests-nextest-line", "scripts/test-select-tests-nextest-line.py", "gate-arch-select-tests-nextest-line.log"),
    ("gate-extra-nextest", "scripts/test-gate-extra-nextest.py", "gate-arch-gate-extra-nextest.log"),
    ("gate-integrate-attestations", "scripts/test-gate-integrate-attestations.py", "gate-arch-gate-integrate-attestations.log"),
    ("merged-binaries-one-process", "scripts/test-merged-binaries-one-process.py", "gate-arch-merged-binaries-one-process.log"),
    ("cargo-free-checks-recipe", "scripts/test-cargo-free-checks.py", "gate-arch-cargo-free-checks-recipe.log"),
    ("known-reds-mutants", "scripts/test-known-reds-mutants.py", "gate-arch-known-reds-mutants.log"),
    ("known-reds-draw-floor", "scripts/test-known-reds-draw-floor.py", "gate-arch-known-reds-draw-floor.log"),
    ("test-input-key", "scripts/test-test-input-key.py", "gate-arch-test-input-key.log"),
    ("architecture_rules", "cargo architecture_rules", "gate-arch.log"),
]
# check that runs only for some diffs -> a changed path that makes it run
CONDITIONAL = {"known-reds-mutants": "scripts/known_reds_logs.py",
               "known-reds-draw-floor": "scripts/known_reds_logs.py", "test-input-key": "scripts/test-input-key.py"}
LIST_FAILS = 9
HELPERS = ("scripts/side-by-side.sh", "scripts/side-by-side.py", "scripts/lane-check-map.py")
NAMES = [name for name, _, _ in CHECKS]
EXAMPLES = [
    set(),
    {"select-tests-self-check"},
    {"known-reds-mutants", "test-input-key"},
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


def run(scratch, recipe, red, changed):
    """`changed` is the list of changed paths; None stands for a list program that fails."""
    exits = {name: 3 + i if name in red else 0 for i, name in enumerate(NAMES)}
    last = last_lines(recipe)
    (scratch / "stubs").mkdir(exist_ok=True)
    (scratch / "scripts").mkdir(exist_ok=True)
    (scratch / "docs/Testing/ModelChecking").mkdir(parents=True, exist_ok=True)  # the map lists it
    for helper in HELPERS:
        shutil.copy2(REPO / helper, scratch / helper)
    for name, replaces, _ in CHECKS:
        cargo = replaces.startswith("cargo ")
        path = scratch / ("stubs/cargo" if cargo else replaces)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(cargo_stub(exits, last) if cargo else stub(name, exits[name], last[name]))
        path.chmod(0o755)
    # The recipe reads the changed paths from the script that select-tests-self-check runs too.
    selector = scratch / "scripts/select-tests.py"
    selector.write_text(f"#!/usr/bin/env python3\nimport sys\nif sys.argv[1] == '--changed-paths':\n    print({chr(10).join(changed or [])!r})\n"
                        f"    raise SystemExit({LIST_FAILS if changed is None else 0})\n" + selector.read_text())
    (scratch / "stubs/uv").write_text('#!/bin/sh\nwhile [ "$1" != python ]; do shift; done\nshift\nexec python3 "$@"\n')
    (scratch / "stubs/uv").chmod(0o755)
    shutil.copy2(REPO / "scripts/python311", scratch / "scripts/python311")
    (scratch / "justfile").write_text(f'CANON := "--stubbed"\nUV_RUN := "uv run"\n\n{recipe}')
    logs = scratch / "target/gate-logs"
    for log in logs.glob("*.log") if logs.exists() else []:
        log.unlink()
    env = {**os.environ, "PATH": f"{scratch / 'stubs'}:{os.environ['PATH']}"}
    r = subprocess.run(["just", "gate-arch"], cwd=scratch, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                       text=True)
    return r.returncode, r.stdout, exits | (dict.fromkeys(CONDITIONAL, LIST_FAILS) if changed is None else {})


def problems(rc, out, exits, scratch, changed):
    want = [f"FAIL {n} (exit {exits[n]})" if exits[n] else f"PASS {n}" for n in NAMES]
    got = [line for line in out.splitlines() if VERDICT.fullmatch(line)]
    bad = []
    if got != want:
        bad.append(f"verdict lines {got}, want {want}")
    if (rc != 0) != any(exits.values()):
        bad.append(f"exit {rc} with red checks {[n for n in NAMES if exits[n]]}")
    for name, _, log in CHECKS:
        path = scratch / "target/gate-logs" / log if log else None
        runs = name not in CONDITIONAL or changed == [] or CONDITIONAL[name] in (changed or [])
        if path and (f"stub {name} ran" in (path.read_text() if path.exists() else "")) != runs:
            bad.append(f"log {log} {'lacks' if runs else 'holds'} the output of {name}")
    return bad


def main():
    recipe = subprocess.run(["just", "--show", "gate-arch"], cwd=REPO, check=True, capture_output=True,
                            text=True).stdout
    failures = []
    with tempfile.TemporaryDirectory() as scratch:
        scratch = Path(scratch)
        touched = sorted(set(CONDITIONAL.values()))
        for red, changed in [(red, touched) for red in EXAMPLES] + [
                (set(), ["docs/a.md"]), (set(), ["justfile"]), (set(), []), (set(), None)]:
            rc, out, exits = run(scratch, recipe, red, changed)
            bad = problems(rc, out, exits, scratch, changed)
            print(f"red {sorted(red)}, changed {changed}: exit {rc}, {'PASS' if not bad else 'FAIL'}")
            failures += [f"EXAMPLES entry {sorted(red)}: {b}\n" + "\n".join("  | " + line for line in
                                                                           out.splitlines()[-20:]) for b in bad]
    for failure in failures:
        print(f"FAIL: {failure}")
    print(f"test-gate-arch-verdicts: {len(failures)} failure(s)")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
