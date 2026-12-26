#!/usr/bin/env python3
"""Property check of `just cargo-free-checks`, the gate checks that build nothing.

Run: `scripts/python311 scripts/test-cargo-free-checks.py` (CASES=<n> draws n rows, default 2).
It works in a copy of this tree, a git repository without jj, whose `cargo` is a stub that records each call. The first
run holds every check but the trigger tests, which take most of its time: the gate runs them itself, and the second
row below shows that the recipe calls them. The other runs skip the checks that their one changed thing does not reach, as `just lane-checks` does:
- the unchanged tree passes the recipe, which prints one PASS line per script and calls no cargo
  subcommand but `fmt` (it reads the tree and builds nothing), and the known-reds property check's
  output names its seed and its classifier draw count;
- a model-checking trigger that skips every changed path fails the recipe with a FAIL line for the
  trigger tests alone, while model-checking itself still passes with its skip;
- a changed build input of the generator, which runs only the drift check of model-checking, passes the recipe (the
  functions of run.py that need cargo or Java are stubs);
- a known-red row whose slug FeatureMap.md does not list fails the recipe with the feature-map drift
  named, a FAIL line for that script alone, and every other script still run (scripts/test-gate-arch-verdicts.py
  shows that a red cargo-free-checks fails `just gate-arch`);
- only the exact subcommand `fmt` passes `forbidden_cargo`, whatever else is drawn;
- with an old first `python3` and a `python3.12` on PATH (stubs of scripts/python_stubs.py), the archlint baseline check
  passes: it runs under the shared Python >= 3.11 picker, not its shebang. Other scripts may fail under that PATH.
Exits non-zero when a property fails; each failing row is printed as an EXAMPLES entry.
"""
import importlib.util
import os
import random
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from jj_read import tree_files
from python_stubs import write_stubs

assert sys.version_info >= (3, 11), f"the python3.12 stub runs scripts under this interpreter, running {sys.version}"

REPO = Path(__file__).resolve().parent.parent
_spec = importlib.util.spec_from_file_location("property_checks", REPO / "scripts/known-reds-property-checks.py")
property_checks = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(property_checks)
PROPERTY_CHECK = "known-reds-property-checks"
REGISTRY = Path("docs/Testing/KeystoneKnownReds.md")
COMPANIONS_HEADER = re.compile(r"^\| Key \|.*\| Companions \|$")
DRIFT = "docs/Architecture/FeatureMap.md has drifted"
DRIFT_SCRIPT = "featuremap"
RECIPE = "cargo-free-checks"
VERDICT = re.compile(r"(?:PASS (\S+)|FAIL (\S+) \(exit \d+\))")
# The one cargo subcommand the recipe may call: it reads the tree and builds nothing.
ALLOWED_CARGO = "fmt"
CARGO_SUBCOMMANDS = ["fmt", "fmt-all", "fmtx", "build", "check", "metadata", "nextest", "test", "clippy", ""]
SLUG_HEAD = "abcdefghijklmnopqrstuvwxyz"
SLUG_TAIL = SLUG_HEAD + "0123456789-"
# (slug, Companions table index, row offset in that table), run before the drawn cases.
EXAMPLES = [("a-new-known-red", 0, 0)]
# The interpreters on PATH before the host's: the old ones shadow the newer host ones of the same name.
OLD_PYTHON3 = {"python3": (3, 9), "python3.14": (3, 9), "python3.13": (3, 9), "python3.12": (3, 12)}
PICKED_CHECK = "archlint-baseline"
TRIGGER_TESTS = "model-checking-trigger"
REGISTRY_READERS = ("known-reds-fixture", "known-reds-property-checks")
RUN_PY = Path("docs/Testing/ModelChecking/run.py")
ALWAYS_SKIP = ("def touch_reason(changed_file: Path) -> str:\n",
               "def touch_reason(changed_file: Path) -> str:\n    return SKIP_MESSAGE\n")
RUN_MAIN = 'if __name__ == "__main__":\n'
DRIFT_PASSES = ("tlc_runner.java = tla_jar = lambda: None\ncheck_generator_inputs = lambda: []\n"
                "generator = lambda out: None\ncheck_generated = lambda *args: []\n\n")


def copy_tree(dest):
    """The files of this tree, committed in a git repository of their own (check-known-red-evidence.py and check-nextest-no-tests.py ask git)."""
    for rel in tree_files(REPO):
        (dest / rel).parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(REPO / rel, dest / rel, follow_symlinks=False)
    for args in (["init", "-q", "-b", "main"], ["add", "-A", "-f"],
                 ["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "commit", "-q", "-m", "tree"]):
        subprocess.run(["git", *args], cwd=dest, check=True)


def cargo_stub(stubs, calls):
    stubs.mkdir()
    cargo = stubs / "cargo"
    cargo.write_text(f'#!/bin/sh\necho "cargo $*" >> "{calls}"\n[ "$1" = {ALLOWED_CARGO} ] && exit 0\nexit 97\n')
    cargo.chmod(0o755)


def forbidden_cargo(calls):
    """The recorded cargo calls whose subcommand is not exactly the allowed one."""
    return [c for c in calls if c.split()[1:2] != [ALLOWED_CARGO]]


def verdicts(out):
    """(passed, failed) script names of the recipe's verdict lines."""
    found = [m.groups() for line in out.splitlines() if (m := VERDICT.fullmatch(line))]
    return [p for p, _ in found if p], [f for _, f in found if f]


def all_but(tree, *kept):
    """The names of the checks that a caller may skip, without `kept`."""
    recipe = subprocess.run(["just", "--show", RECIPE], cwd=tree, check=True, capture_output=True, text=True).stdout
    names = re.findall(r"^ *check (?:scoped|script) ([\w-]+) ", recipe, re.M)
    assert set(kept) <= set(names), f"no check that can be skipped: {set(kept) - set(names)}"
    return [name for name in names if name not in kept]


def run(tree, env, calls, skip=()):
    """(exit code, combined output, the cargo calls) of the recipe in `tree`."""
    calls.write_text("")
    r = subprocess.run(["just", RECIPE, *skip], cwd=tree, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    return r.returncode, r.stdout, calls.read_text().splitlines()


def tail(out):
    return "\n".join("  | " + line for line in out.splitlines()[-40:])


def tables(lines):
    """(first row index, row count) of every registry table with a Companions column."""
    found = []
    for i, line in enumerate(lines):
        if COMPANIONS_HEADER.match(line):
            first = i + 2
            end = first
            while end < len(lines) and lines[end].startswith("|"):
                end += 1
            found.append((first, end - first))
    assert found, f"{REGISTRY}: no table with a Companions column"
    return found


def known_keys(lines):
    return {m.group(1) for line in lines if (m := re.match(r"^\|\s*`([^`]+)`", line))}


def draw(rng, lines):
    # A slug that is already a key is not a missing one: the map may already list it.
    keys = known_keys(lines)
    while True:
        slug = rng.choice(SLUG_HEAD) + "".join(rng.choice(SLUG_TAIL) for _ in range(rng.randrange(40)))
        if slug not in keys:
            break
    table = rng.randrange(len(tables(lines)))
    return slug, table, rng.randrange(tables(lines)[table][1] + 1)


def with_row(lines, slug, table, offset):
    """The registry with one lint-clean known-red row for `slug` at `offset` of Companions table `table`."""
    first, count = tables(lines)[table]
    assert offset <= count, f"table {table} has {count} rows, offset {offset}"
    row = f"| `{slug}` | known-red | `{slug}-signature` | — | a generated red | — | — | — | — |"
    return lines[: first + offset] + [row] + lines[first + offset :]


def main():
    cases = int(os.environ.get("CASES", "2"))
    seed = random.randrange(2**32)
    rng = random.Random(seed)
    failures = []
    with tempfile.TemporaryDirectory() as scratch:
        scratch = Path(scratch)
        tree, calls = scratch / "tree", scratch / "cargo-calls"
        copy_tree(tree)
        cargo_stub(scratch / "stubs", calls)
        untouched = scratch / "changed-paths"
        untouched.write_text("README.md\n")
        # CASES and SEED are this test's own; the tests in the recipe read variables of the same names.
        env = {k: v for k, v in os.environ.items() if k not in ("CASES", "SEED")} | {"PATH": f"{scratch / 'stubs'}:{os.environ['PATH']}", "MODEL_CHECK_CHANGED": str(untouched)}

        for _ in range(cases):
            subs = [rng.choice(CARGO_SUBCOMMANDS) for _ in range(rng.randrange(1, 5))]
            got = forbidden_cargo([f"cargo {sub}".strip() for sub in subs])
            if got != [f"cargo {sub}".strip() for sub in subs if sub != ALLOWED_CARGO]:
                failures.append(f"forbidden_cargo of subcommands {subs} is {got}")

        rc, out, called = run(tree, env, calls, [TRIGGER_TESTS])
        passed, failed = verdicts(out)
        print(f"unchanged tree: exit {rc}, cargo calls {called}, {len(passed)} scripts passed")
        scripts = [*passed, TRIGGER_TESTS]
        if rc != 0 or failed or not passed:
            failures.append(f"the unchanged tree fails the recipe:\n{out}")
        if forbidden_cargo(called):
            failures.append(f"the recipe calls cargo: {called}")
        if "model-checking" not in passed or "SKIP: no modelled file touched" not in out:
            failures.append(f"the recipe does not pass model-checking with its skip reason named:\n{tail(out)}")
        drawn_line = re.search(rf"drawn with seed \d+ \({property_checks.CLASSIFIER_CASES} classifier cases", out)
        if PROPERTY_CHECK not in passed or not drawn_line:
            failures.append(f"the recipe does not pass {PROPERTY_CHECK} with its seed and draw count named:\n{tail(out)}")

        write_stubs(scratch / "pystubs", OLD_PYTHON3, scratch / "python-record")
        old_env = {**env, "PATH": f"{scratch / 'pystubs'}:{env['PATH']}"}
        rc, out, called = run(tree, old_env, calls, all_but(tree, PICKED_CHECK))
        passed, failed = verdicts(out)
        print(f"old first python3: exit {rc}, failed {failed}")
        if PICKED_CHECK not in passed:
            failures.append(f"old first python3 beside a python3.12: no PASS {PICKED_CHECK}, failed {failed}\n{tail(out)}")

        run_py = tree / RUN_PY
        run_text = run_py.read_text()
        assert run_text.count(ALWAYS_SKIP[0]) == 1, f"{RUN_PY}: no single `{ALWAYS_SKIP[0].strip()}`"
        run_py.write_text(run_text.replace(*ALWAYS_SKIP))
        rc, out, called = run(tree, env, calls, all_but(tree, TRIGGER_TESTS))
        passed, failed = verdicts(out)
        print(f"always-skip trigger: exit {rc}, cargo calls {called}, failed {failed}")
        if rc == 0 or forbidden_cargo(called) or failed != [TRIGGER_TESTS] or "model-checking" not in passed:
            failures.append(f"an always-skip trigger: exit {rc}, cargo calls {called}, failed {failed}\n{tail(out)}")

        inputs = (tree / RUN_PY.parent / "generator-inputs.txt").read_text().split()
        changed = rng.choice([p for p in inputs if not p.startswith("crates/petri-workflow/")])
        untouched.write_text(f"{changed}\n")
        assert run_text.count(RUN_MAIN) == 1, f"{RUN_PY}: no single `{RUN_MAIN.strip()}`"
        run_py.write_text(run_text.replace(RUN_MAIN, DRIFT_PASSES + RUN_MAIN))
        rc, out, called = run(tree, env, calls, all_but(tree))
        passed, failed = verdicts(out)
        print(f"drift check only, {changed} changed: exit {rc}, failed {failed}")
        if rc != 0 or "model-checking" not in passed or "(drift check only)" not in out:
            failures.append(f"a change of {changed} runs the drift check only: exit {rc}, failed {failed}\n{tail(out)}")
        run_py.write_text(run_text)
        untouched.write_text("README.md\n")

        registry = tree / REGISTRY
        original = registry.read_text()
        lines = original.splitlines()
        drawn = [draw(rng, lines) for _ in range(cases)]
        print(f"drawn with seed {seed}: {drawn}")
        for case in EXAMPLES + drawn:
            skip = all_but(tree, *(REGISTRY_READERS if case in EXAMPLES else ()))
            registry.write_text("\n".join(with_row(lines, *case)) + "\n")
            rc, out, called = run(tree, env, calls, skip)
            passed, failed = verdicts(out)
            print(f"{case}: exit {rc}, cargo calls {called}, failed {failed}")
            if (rc == 0 or forbidden_cargo(called) or DRIFT not in out or failed != [DRIFT_SCRIPT]
                    or sorted(passed + failed + skip) != sorted(scripts)):
                failures.append(f"EXAMPLES entry {case}: exit {rc}, cargo calls {called}, "
                                f"drift named: {DRIFT in out}, failed {failed}, passed {passed}\n{tail(out)}")
            registry.write_text(original)
    for failure in failures:
        print(f"FAIL: {failure}")
    print(f"test-cargo-free-checks: {len(failures)} failure(s)")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
