#!/usr/bin/env python3
"""Property check of `just cargo-free-checks`, the gate checks that build nothing.

Run: `scripts/python311 scripts/test-cargo-free-checks.py` (CASES=<n> draws n rows, default 2).
It works in a copy of the files that the recipe and the real checks below read (`listed`: the paths that their text
names and the rows of scripts/lane-check-map.py of the real checks), a git repository without jj, whose `cargo` is a
stub that records each call. In the copy every check of the recipe is a stand-in that prints its own last line, as the
gate runs the real ones itself; a run keeps at most one real check, and the functions of the recipe, `check`,
scripts/side-by-side.sh and the python picker stay real. A named path that is no file of the tree under test fails
this test with its name, also in a check line that a stand-in replaces. A run skips the checks that its one changed
thing does not reach, as `just lane-checks` does; the runs with a wrong last line and with `cargo build` skip nothing:
- the unchanged tree passes the recipe with one PASS line per check but the skipped trigger tests, and calls no cargo
  subcommand but `fmt`; the real feature-map check passes on a made-up feature map world, rendered once in the copy;
- a model-checking trigger that skips every changed path fails the recipe with a FAIL line for the real trigger tests
  alone, while model-checking itself still passes with its skip;
- a changed build input of the generator, which runs only the drift check of model-checking, passes the recipe (the
  functions of run.py that need cargo or Java are stubs);
- a known-red row whose slug the feature map does not list fails the recipe with the real feature-map drift named, a
  FAIL line for that check alone, and every other check still run (scripts/test-gate-arch-verdicts.py shows that a red
  cargo-free-checks fails `just gate-arch`);
- a drawn check whose stand-in prints another last line, and a drawn check whose stand-in calls `cargo build` and drops
  its failure, each fail the recipe with a FAIL line for that check alone;
- only the exact subcommand `fmt` passes `forbidden_cargo`, whatever else is drawn;
- with an old first `python3` and a `python3.12` on PATH (stubs of scripts/python_stubs.py), the real archlint baseline
  check passes: it runs under the shared Python >= 3.11 picker, not its shebang.
Exits non-zero when a property fails; each failing row is printed as an EXAMPLES entry.
"""
import importlib.util
import os
import random
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from python_stubs import write_stubs

assert sys.version_info >= (3, 11), f"the python3.12 stub runs scripts under this interpreter, running {sys.version}"

REPO = Path(__file__).resolve().parent.parent
_spec = importlib.util.spec_from_file_location("lane_check_map", REPO / "scripts/lane-check-map.py")
lane_check_map = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(lane_check_map)
REGISTRY = Path("docs/Testing/KeystoneKnownReds.md")
COMPANIONS_HEADER = re.compile(r"^\| Key \|.*\| Companions \|$")
DRIFT = "docs/Architecture/FeatureMap.md has drifted"
DRIFT_SCRIPT = "featuremap"
RECIPE = "cargo-free-checks"
VERDICT = re.compile(r"(?:PASS (\S+)|FAIL (\S+) \(exit \d+\))")
CHECK_LINE = re.compile(r" *check (?:tree|scoped|script) ([\w-]+) \S+ '([^']*)' (.+)")
WRONG_LAST_LINE = "stand-in: not the last line"
# The text of a `*` in a stand-in's last line: two words, so that `PASS *` is no verdict line of a check named `1`.
STAR = "1 1"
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
REGISTRY_READERS = ("known-reds-fixture", "known-reds-property-checks")
TRIGGER_TESTS = "model-checking-trigger"
RUN_PY = Path("docs/Testing/ModelChecking/run.py")
ALWAYS_SKIP = ("def touch_reason(changed_file: Path) -> str:\n",
               "def touch_reason(changed_file: Path) -> str:\n    return SKIP_MESSAGE\n")
RUN_MAIN = 'if __name__ == "__main__":\n'
DRIFT_PASSES = ("tlc_runner.java = tla_jar = lambda: None\ncheck_generator_inputs = lambda: []\n"
                "generator = lambda out: None\ncheck_generated = lambda *args: []\n\n")
# A relative path word of a recipe or script text; the recipe writes below OUTPUT.
PATH_WORD = re.compile(r"(?<![\w/.$-])(?:\./)?([A-Za-z_][\w.-]*(?:/[\w.][\w.-]*)+)(?![\w/*.-])")
OUTPUT = "target/"
TRANSITIONS = "crates/holon-integration-tests/src/pbt/transitions/mod.rs"
# A feature map world in the shapes that scripts/featuremap.py scans, beside the real registry.
FEATURE_WORLD = {
    "docs/Architecture/featuremap.yaml": """title: A made-up feature map
generated_banner: Rendered by scripts/featuremap.py from a made-up overlay.
lead: One area with one feature.
sections:
  - heading: About
    body: A made-up world of the recipe test.
legend:
  - column: Feature
    holds: Its name.
keystone_note: The keystone has {transitions} transitions, {invariants} invariants and {families} families.
areas:
  - name: Made up
    rows:
      - feature: Typing
        what: A key lands.
        ruled_by: nothing
        mode_axes: none
        entry: none
        transitions: [Type]
        invariants: [inv-made-up]
unpinned_lead: Features that no keystone pin observes.
unclaimed_lead: What no row claims.
sources_lead: Where each part comes from.
source_table:
  - content: Transitions
    source: the transitions module
sources_closing: End.
""",
    TRANSITIONS: "crate::declare_e2e_transitions! {\n    pub enum E2ETransition {\n        Type(String),\n    }\n}\n",
    "crates/featuremap-world/src/lib.rs": 'pub const I: InvariantId = InvariantId("inv-made-up");\n',
}


def named(text):
    return {m.group(1) for m in PATH_WORD.finditer(text) if not m.group(1).startswith(OUTPUT)}


def listed():
    """The globs and paths of the files that the recipe and its real checks read: the paths that the recipe text names
    outside the check lines that stand-ins replace, and that the scripts it sources and the real checks without a row
    of scripts/lane-check-map.py name; and the globs of the rows of the real checks. The feature map world replaces
    its own files."""
    justfile = (REPO / "justfile").read_text()
    recipe = subprocess.run(["just", "--show", RECIPE], cwd=REPO, check=True, capture_output=True, text=True).stdout
    real = (TRIGGER_TESTS, PICKED_CHECK, DRIFT_SCRIPT)
    checks = check_lines(justfile, recipe)
    assert set(real) <= {c[1] for c in checks}, f"the real checks {real} are not all checks of the recipe"
    stood = {name for _, name, _, command in checks if command is not None and name not in real}
    kept = [line for line in recipe.splitlines() if (m := re.match(r" *check \w+ ([\w-]+) ", line)) is None or m[1] not in stood]
    paths = {p: "the recipe" for p in named("\n".join(kept))}
    scripts = re.findall(r"^ *source (\S+)$", recipe, re.M)
    scripts += [p for _, name, _, command in checks if name in real and name not in lane_check_map.SCOPES for p in named(command)]
    for script in scripts:
        assert (REPO / script).is_file(), f"{script}, run by the recipe, is no file of the tree under test"
        paths |= {p: script for p in named((REPO / script).read_text())}
    for path, source in sorted(paths.items()):
        assert (REPO / path).is_file(), f"{path}, named by {source}, is no file of the tree under test"
    rows = {g for name in real for g in lane_check_map.SCOPES.get(name, ())}
    return sorted((set(paths) | rows | {"justfile"}) - set(FEATURE_WORLD))


def copy_tree(dest, globs):
    """Copies the files of this tree that `globs` match to `dest`, read from its disk; returns them."""
    found = set()
    for g in globs:
        if "**" in g:
            regex = lane_check_map.glob_regex(g)
            below = REPO / g.split("*")[0].rpartition("/")[0]
            found |= {p for p in below.rglob("*") if regex.match(p.relative_to(REPO).as_posix())}
        else:
            found |= set(REPO.glob(g))
    files = sorted(p.relative_to(REPO) for p in found if (p.is_file() or p.is_symlink()) and "__pycache__" not in p.parts)
    for rel in files:
        (dest / rel).parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(REPO / rel, dest / rel, follow_symlinks=False)
    return files


def make_world(dest):
    """The feature map world beside the copied files, rendered once, all committed in a git repository of their own
    (`share_sink_docs` asks git for the changed paths)."""
    for rel, text in FEATURE_WORLD.items():
        assert not (dest / rel).exists(), f"{rel} is a copied file, the feature map world would replace it"
        (dest / rel).parent.mkdir(parents=True, exist_ok=True)
        (dest / rel).write_text(text)
    subprocess.run(["/usr/bin/python3", "scripts/featuremap.py", "generate"], cwd=dest, check=True)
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


def all_but(recipe, *kept):
    """The names of the checks that a caller may skip, without `kept`."""
    names = re.findall(r"^ *check (?:scoped|script) ([\w-]+) ", recipe, re.M)
    assert set(kept) <= set(names), f"no check that can be skipped: {set(kept) - set(names)}"
    return [name for name in names if name not in kept]


def check_lines(justfile, recipe):
    """(line, name, last line, command) of each check of the recipe in the justfile text, in the order of the names
    that `just --show` gives; a function of the recipe as command is None."""
    body = re.search(rf"^{RECIPE} .*:\n(?:(?:[ \t].*)?\n)*", justfile, re.M).group(0)
    functions = set(re.findall(r"^ *(\w+)\(\) \{", recipe, re.M))
    found = []
    for line in re.findall(r"^ *check .*$", body, re.M):
        m = CHECK_LINE.fullmatch(line)
        assert m, f"no stand-in for the check line: {line}"
        name, last, command = m.groups()
        found.append((line, name, last, None if command in functions else command))
    names = re.findall(r"^ *check (?:tree|scoped|script) ([\w-]+) ", recipe, re.M)
    assert [f[1] for f in found] == names, f"the justfile's checks {[f[1] for f in found]} are not those of the recipe {names}"
    return found


def stand_ins(justfile, recipe, real=(), wrong=(), cargo=()):
    """The justfile with a stand-in that prints its last line (`*` as text, the first form of `|`) for each check of
    the recipe but `real` and the functions; a check in `wrong` prints another line, one in `cargo` first calls
    `cargo build` and drops its failure. A command that names no file of the tree has no stand-in."""
    for line, name, last, command in check_lines(justfile, recipe):
        if name in real or command is None:
            continue
        paths = [w for w in command.split() if "/" in w and not w.startswith("/")]
        assert paths, f"no stand-in for {name}: {command} names no file of the tree"
        for path in paths:
            assert (REPO / path).is_file(), f"no stand-in for {name}: {path} is no file of the tree under test"
        stand_in = f"printf '%s\\n' {shlex.quote(WRONG_LAST_LINE if name in wrong else last.split('|')[0].replace('*', STAR))}"
        if name in cargo:
            stand_in = f"sh -c {shlex.quote(f'cargo build; {stand_in}')}"
        assert justfile.count(line + "\n") == 1, f"the check line of {name} stands more than once in the justfile"
        justfile = justfile.replace(line + "\n", line[: -len(command)] + stand_in + "\n")
    return justfile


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
        globs = listed()
        files = copy_tree(tree, globs)
        make_world(tree)
        print(f"copied {len(files)} files of {' '.join(globs)}")
        cargo_stub(scratch / "stubs", calls)
        untouched = scratch / "changed-paths"
        untouched.write_text("README.md\n")
        # CASES and SEED are this test's own; the tests in the recipe read variables of the same names.
        env = {k: v for k, v in os.environ.items() if k not in ("CASES", "SEED")} | {"PATH": f"{scratch / 'stubs'}:{os.environ['PATH']}", "MODEL_CHECK_CHANGED": str(untouched)}
        justfile = (tree / "justfile").read_text()
        recipe = subprocess.run(["just", "--show", RECIPE], cwd=tree, check=True, capture_output=True, text=True).stdout
        names = re.findall(r"^ *check (?:tree|scoped|script) ([\w-]+) ", recipe, re.M)
        stood = [name for _, name, _, command in check_lines(justfile, recipe) if command is not None]

        def run(label, skip=(), real=(), run_env=env, **stand_in):
            """(exit code, combined output, the cargo calls, passed, failed) of the recipe in the copy with stand-ins."""
            (tree / "justfile").write_text(stand_ins(justfile, recipe, real, **stand_in))
            calls.write_text("")
            r = subprocess.run(["just", RECIPE, *skip], cwd=tree, env=run_env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
            called = calls.read_text().splitlines()
            passed, failed = verdicts(r.stdout)
            print(f"{label}: exit {r.returncode}, cargo calls {called}, failed {failed}, {len(passed)} passed")
            return r.returncode, r.stdout, called, passed, failed

        for _ in range(cases):
            subs = [rng.choice(CARGO_SUBCOMMANDS) for _ in range(rng.randrange(1, 5))]
            got = forbidden_cargo([f"cargo {sub}".strip() for sub in subs])
            if got != [f"cargo {sub}".strip() for sub in subs if sub != ALLOWED_CARGO]:
                failures.append(f"forbidden_cargo of subcommands {subs} is {got}")

        rc, out, called, passed, failed = run("unchanged tree", [TRIGGER_TESTS], real=[DRIFT_SCRIPT])
        if rc != 0 or failed or sorted(passed) != sorted(n for n in names if n != TRIGGER_TESTS):
            failures.append(f"the unchanged tree does not pass every check of the recipe: passed {passed}\n{out}")
        if forbidden_cargo(called):
            failures.append(f"the recipe calls cargo: {called}")
        if "model-checking" not in passed or "SKIP: no modelled file touched" not in out:
            failures.append(f"the recipe does not pass model-checking with its skip reason named:\n{tail(out)}")

        write_stubs(scratch / "pystubs", OLD_PYTHON3, scratch / "python-record")
        old_env = {**env, "PATH": f"{scratch / 'pystubs'}:{env['PATH']}"}
        rc, out, called, passed, failed = run("old first python3", all_but(recipe, PICKED_CHECK), [PICKED_CHECK], old_env)
        if PICKED_CHECK not in passed:
            failures.append(f"old first python3 beside a python3.12: no PASS {PICKED_CHECK}, failed {failed}\n{tail(out)}")

        run_py = tree / RUN_PY
        run_text = run_py.read_text()
        assert run_text.count(ALWAYS_SKIP[0]) == 1, f"{RUN_PY}: no single `{ALWAYS_SKIP[0].strip()}`"
        run_py.write_text(run_text.replace(*ALWAYS_SKIP))
        rc, out, called, passed, failed = run("always-skip trigger", all_but(recipe, TRIGGER_TESTS), [TRIGGER_TESTS])
        if rc == 0 or forbidden_cargo(called) or failed != [TRIGGER_TESTS] or "model-checking" not in passed:
            failures.append(f"an always-skip trigger: exit {rc}, cargo calls {called}, failed {failed}\n{tail(out)}")

        inputs = (tree / RUN_PY.parent / "generator-inputs.txt").read_text().split()
        changed = rng.choice([p for p in inputs if not p.startswith("crates/petri-workflow/")])
        untouched.write_text(f"{changed}\n")
        assert run_text.count(RUN_MAIN) == 1, f"{RUN_PY}: no single `{RUN_MAIN.strip()}`"
        run_py.write_text(run_text.replace(RUN_MAIN, DRIFT_PASSES + RUN_MAIN))
        rc, out, called, passed, failed = run(f"drift check only, {changed} changed", all_but(recipe))
        if rc != 0 or "model-checking" not in passed or "(drift check only)" not in out:
            failures.append(f"a change of {changed} runs the drift check only: exit {rc}, failed {failed}\n{tail(out)}")
        run_py.write_text(run_text)
        untouched.write_text("README.md\n")

        registry = tree / REGISTRY
        original = registry.read_text()
        lines = original.splitlines()
        drawn = [draw(rng, lines) for _ in range(cases)]
        wrong, cargo = rng.choice(stood), rng.choice(stood)
        print(f"drawn with seed {seed}: {drawn}, wrong last line {wrong}, cargo build {cargo}")
        for case in EXAMPLES + drawn:
            skip = all_but(recipe, *(REGISTRY_READERS if case in EXAMPLES else ()))
            registry.write_text("\n".join(with_row(lines, *case)) + "\n")
            rc, out, called, passed, failed = run(f"{case}", skip, [DRIFT_SCRIPT])
            if (rc == 0 or forbidden_cargo(called) or DRIFT not in out or failed != [DRIFT_SCRIPT]
                    or sorted(passed + failed + skip) != sorted(names)):
                failures.append(f"EXAMPLES entry {case}: exit {rc}, cargo calls {called}, "
                                f"drift named: {DRIFT in out}, failed {failed}, passed {passed}\n{tail(out)}")
            registry.write_text(original)

        for label, red, stand_in in (("wrong last line", wrong, {"wrong": [wrong]}), ("cargo build", cargo, {"cargo": [cargo]})):
            rc, out, called, passed, failed = run(f"{label} of {red}", **stand_in)
            if rc == 0 or failed != [red] or sorted(passed + failed) != sorted(names):
                failures.append(f"EXAMPLES entry ({label!r}, {red!r}): exit {rc}, cargo calls {called}, failed {failed}, "
                                f"passed {passed}\n{tail(out)}")
    for failure in failures:
        print(f"FAIL: {failure}")
    print(f"test-cargo-free-checks: {len(failures)} failure(s)")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
