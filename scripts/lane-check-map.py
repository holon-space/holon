#!/usr/bin/python3
"""Whether a lane diff reaches a path-scoped lane check.

    scripts/select-tests.py --changed-paths <base> | scripts/lane-check-map.py <check>

The changed paths are those of the lane's own diff from the fork point of `<base>`, renames' sources included.

Prints `run` when a changed path is in the check's scope, else
`<check> skipped: diff touches none of <globs>`. A scope holds every path whose
change can turn the check red. Only the lane maps checks; the gate runs them all.
"""
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from functools import lru_cache
from hashlib import sha256
from pathlib import Path
from typing import NamedTuple

SPECS = "docs/Testing/ModelChecking"


def spec_sources():
    """Every Rust path that a spec or a script of the spec folder names: the trigger opens the `Models:` anchors, and
    its tests ask whether the other names exist."""
    folder = Path(__file__).resolve().parent.parent / SPECS
    texts = [p.read_text() for p in folder.iterdir() if p.suffix in (".tla", ".py")]
    return tuple(sorted({path for text in texts for path in re.findall(r"(?:crates|frontends)/[\w./-]+\.rs", text)}))


SCRIPTS = ("scripts/**", "justfile")
KNOWN_REDS = ("docs/Testing/KeystoneKnownReds.md", "docs/Testing/known-red-evidence/**",
              "crates/holon-integration-tests/hand-authored-regressions/**",
              "crates/holon-integration-tests/src/pbt/composed/boot_fault.rs", *SCRIPTS)
SCOPES = {
    # What `archlint --all` reads (archlint.py collect_all_files), its rules and baseline, and its interpreter.
    "archlint": ("crates/**/*.rs", "frontends/**/*.rs", "crates/**/Cargo.toml", "frontends/**/Cargo.toml",
                 "Cargo.toml", "*.md", "archlint/**", "scripts/python311"),
    # cargo-deny judges the locked dependency set; the toolchain and `.cargo` files steer the `cargo metadata` it reads.
    "deny": ("**/Cargo.toml", "**/Cargo.lock", "deny.toml", ".cargo/**", "rust-toolchain*", "justfile"),
    # The steps of `just cargo-free-checks` of the kinds scoped and script. A script step gets all of scripts/, so no
    # list of its imports can go stale.
    "model-checking-trigger": (f"{SPECS}/**", *SCRIPTS, "crates/holon-net/nets/**", "crates/petri-workflow/**",
                               "crates/petri-net/**", "Cargo.toml", "Cargo.lock", "rust-toolchain*", ".cargo/**", *spec_sources()),
    "model-checking-cache": (f"{SPECS}/**", *SCRIPTS),
    "model-checking-keystroke-rows": (f"{SPECS}/**", *SCRIPTS),
    "known-reds-fixture": KNOWN_REDS,
    "known-reds-property-checks": KNOWN_REDS,
    "gate-keystone-tour": KNOWN_REDS,
    # It lists the names of the test files and opens none.
    "compile-shape": ("Cargo.toml", ".cargo/**", "crates/*/tests/*.rs", *SCRIPTS),
    **dict.fromkeys(("python311", "archlint-baseline", "archlint-test-modules"), ("archlint/**", *SCRIPTS)),
    "lane-check-map": (f"{SPECS}/**", "archlint/**", *SCRIPTS),
    **dict.fromkeys(("admission-sites-count", "check-target-leftovers", "timing-gate-verdict", "windowed-gate-proof",
                     "nextest-no-tests-cases", "count-hash-folders", "integrate-track-walls", "known-red-evidence-row-key",
                     "known-red-gate-load", "twin-own-red-names", "planted-fault-verdict", "bugfunnel-pbt",
                     "wait-profile-pbt", "just-calls-once", "side-by-side", "android", "arch-gaps-items",
                     "arch-gaps-errors", "check-gate-attestations", "copy-tree", "merged-test-list", "just-record-nested",
                     "known-reds-gating-seed", "gate-run",
                     "gate-run-trouble", "two-recipe-runs"), SCRIPTS),
    # It runs the armv7 test script on a copy of the crate.
    "target-gc": ("frontends/blit/linuxfb/**", *SCRIPTS),
}


def glob_regex(glob):
    """`**/` matches zero or more directories, `**` anything, `*` anything but `/`."""
    out, i = "", 0
    while i < len(glob):
        if glob.startswith("**/", i):
            out, i = out + "(?:.*/)?", i + 3
        elif glob.startswith("**", i):
            out, i = out + ".*", i + 2
        elif glob[i] == "*":
            out, i = out + "[^/]*", i + 1
        else:
            out, i = out + re.escape(glob[i]), i + 1
    return re.compile(out + r"\Z")


REGEXES = {check: [glob_regex(g) for g in globs] for check, globs in SCOPES.items()}


def selects(check, path):
    return any(rx.match(path) for rx in REGEXES[check])


def verdict(check, paths):
    if any(selects(check, p) for p in paths):
        return "run"
    return f"{check} skipped: diff touches none of {' '.join(SCOPES[check])}"


RECIPES = ("cargo-free-checks", "gate-arch")
RUNNER = ("scripts/side-by-side.sh", "scripts/side-by-side.py")
MAX_AGE_S = 3 * 24 * 3600
CHECK_LINE = re.compile(r"\s*check (?:tree|scoped|script) (\S+) ")


class Entry(NamedTuple):
    """What a check can see. files: globs over the tree, with each path that it only asks for. names: globs of files of
    which only the names count, for a folder that it lists. recipes: the recipes that it runs or reads; what they reach counts too. outside: `skill:<path below
    ~/.claude/skills>`, `program:<name>`, `commit:<ref>`. always: why the
    gate runs the check each time all the same; the files then serve `just lane-checks` alone."""
    files: tuple = ()
    names: tuple = ()
    recipes: tuple = ()
    outside: tuple = ()
    always: str = ""


class Run(NamedTuple):
    """One run of a check: `verdict` is green, red, stopped or gone. `inputs` is None when its tip is gone, `ancestor`
    says whether its tip is the present tip or an ancestor of it, `log` whether its log is there."""
    verdict: str
    ended: float
    job: str
    tip: str
    inputs: dict
    ancestor: bool
    log: bool


# Why a check always runs.
UNPROVEN = "no record shows yet what it reads"
MAIN = "it judges the diff from main, which moves with each landing"
BUILD = "it builds and runs Rust code of the workspace"
# One row for each check of the two recipes: its Entry, or the reason why it always runs. Without a row it always runs.
ENTRIES = {
    # cargo-free-checks
    "model-checking": MAIN,
    "model-checking-trigger": UNPROVEN,
    "model-checking-cache": UNPROVEN,
    "model-checking-keystroke-rows": UNPROVEN,
    "admission-sites-count": UNPROVEN,
    "check-target-leftovers": UNPROVEN,
    "admission-sites": UNPROVEN,
    "regression-descriptions": UNPROVEN,
    "timing-assertions": UNPROVEN,
    "timing-split": UNPROVEN,
    "timing-gate-verdict": UNPROVEN,
    "timeout-margins": UNPROVEN,
    "timeout-margins-self-check": UNPROVEN,
    "windowed-gate-proof": UNPROVEN,
    "known-red-evidence": UNPROVEN,
    "known-red-evidence-self-check": UNPROVEN,
    "known-reds-fixture": UNPROVEN,
    "known-reds-property-checks": UNPROVEN,
    "known-reds-gating-seed": UNPROVEN,
    "adr-net-names": UNPROVEN,
    "adr-net-names-self-check": UNPROVEN,
    "share-sink-docs": MAIN,
    "red-logs": UNPROVEN,
    "red-logs-self-check": UNPROVEN,
    "compile-shape": UNPROVEN,
    "nextest-no-tests": UNPROVEN,
    "nextest-no-tests-reach": UNPROVEN,
    "nextest-no-tests-cases": UNPROVEN,
    "org-sync-series": UNPROVEN,
    "count-hash-folders": UNPROVEN,
    "integrate-track-walls": UNPROVEN,
    "known-red-evidence-row-key": UNPROVEN,
    "known-red-gate-load": UNPROVEN,
    "known-red-sites": UNPROVEN,
    "python311": UNPROVEN,
    "archlint-baseline": UNPROVEN,
    "archlint-test-modules": UNPROVEN,
    "twin-own-red-names": UNPROVEN,
    "planted-fault-verdict": UNPROVEN,
    "featuremap": UNPROVEN,
    "bugfunnel-pbt": UNPROVEN,
    "wait-profile-pbt": UNPROVEN,
    "just-calls-once": UNPROVEN,
    "keep-check-results": UNPROVEN,
    "lane-check-map": UNPROVEN,
    "select-tests-fork-point": UNPROVEN,
    "hickory-dnssec-off": UNPROVEN,
    "hickory-dnssec-off-self-check": UNPROVEN,
    "every-test-has-a-recipe": UNPROVEN,
    "gate-run": UNPROVEN,
    "gate-run-trouble": UNPROVEN,
    "side-by-side": UNPROVEN,
    "two-recipe-runs": UNPROVEN,
    "android": UNPROVEN,
    "arch-gaps-items": UNPROVEN,
    "arch-gaps-errors": UNPROVEN,
    "check-gate-attestations": UNPROVEN,
    "copy-tree": UNPROVEN,
    "merged-test-list": UNPROVEN,
    "gate-keystone-tour": UNPROVEN,
    "just-record-nested": UNPROVEN,
    "target-gc": UNPROVEN,
    "fmt-check": UNPROVEN,
    # gate-arch
    "gate-arch-verdicts": UNPROVEN,
    "run-step-header": UNPROVEN,
    "select-tests-registry-data": UNPROVEN,
    "select-tests-dev-edges": UNPROVEN,
    "light-paths-gate": UNPROVEN,
    "release-shape-shipped-shapes": UNPROVEN,
    "planted-faults-off": BUILD,
    "gate-integrate-tmpdir": UNPROVEN,
    "gate-integrate-reuse": UNPROVEN,
    "windowed-gate-logs": UNPROVEN,
    "windowed-gate-unit-logs": UNPROVEN,
    "lane-nextest": UNPROVEN,
    "select-tests-self-check": UNPROVEN,
    "own-locks": UNPROVEN,
    "owned-known-reds": UNPROVEN,
    "tests-cover-diff": UNPROVEN,
    "undeclared-test-files": UNPROVEN,
    "select-tests-nextest-line": UNPROVEN,
    "gate-extra-nextest": MAIN,
    "gate-integrate-attestations": UNPROVEN,
    "merged-binaries-one-process": BUILD,
    "cargo-free-checks-recipe": UNPROVEN,
    "known-reds-mutants": MAIN,
    "known-reds-draw-floor": MAIN,
    "test-input-key": MAIN,
    "architecture_rules": BUILD,
}


def body_lines(recipe):
    return ["".join(f if isinstance(f, str) else json.dumps(f) for f in line) for line in recipe["body"]]


def own_and_rest(recipe, check):
    """The line of `check` in a recipe of checks, and the lines that belong to no check."""
    own, rest, owner = [], [], None
    for number, line in enumerate(body_lines(recipe)):
        found = CHECK_LINE.match(line)
        owner = found.group(1) if found else owner
        if owner == check:
            own.append(line)
        elif owner is None and (number == 0 or not line.lstrip().startswith("#")):
            rest.append(line)
        if not line.endswith("\\"):
            owner = None
    return own, rest


def recipe_inputs(check, names, dump):
    """The text of the check's line, of its recipe without the other checks, and of all that these and `names` reach."""
    found, recipes = {"just settings": json.dumps(dump["settings"])}, dump["recipes"]
    todo = [("recipe", name) for name in names]
    todo += [("host", name) for name in RECIPES if name in recipes and own_and_rest(recipes[name], check)[0]]
    while todo:
        kind, name = todo.pop()
        key = f"just {kind} {name}"
        if key in found:
            continue
        value = (dump["assignments"] if kind == "variable" else recipes).get(name)
        if value is None:
            found[key] = None
            continue
        value = {k: v for k, v in value.items() if k != "doc"}
        if kind == "host":
            own, value["body"] = own_and_rest(value, check)
            value["body"] = [[line] for line in own + value["body"]]
        found[key] = json.dumps(value, sort_keys=True)
        text = "" if kind == "variable" else "\n".join(l for l in body_lines(value) if not l.lstrip().startswith("#"))
        todo += [("variable", v) for v in re.findall(r'\["variable", "([^"]+)"\]', found[key].replace('\\"', '"'))]
        todo += [("recipe", d["recipe"]) for d in value.get("dependencies", [])]
        if re.search(r"\bjust\b(?![-\w])", text):
            # `just $name` names no recipe here, so each word that is one counts.
            todo += [("recipe", word) for word in set(re.findall(r"[\w-]+", text)) & set(recipes)]
    return found


def inputs(check, entry, tree, dump, outside):
    """Each input of the check with its value. `tree` maps a path to its mode and content id."""
    globs = re.compile("|".join(glob_regex(g).pattern for g in (*entry.files, *RUNNER)))
    listed = {f"names {g}": sorted(filter(glob_regex(g).match, tree)) for g in entry.names}
    return {**{path: value for path, value in tree.items() if globs.match(path)}, **listed,
            **recipe_inputs(check, entry.recipes, dump), **{key: outside.get(key) for key in ("entry", *entry.outside)}}


def unnamed(entry, tree, text):
    """The paths of the tree that the scripts of the entry write out and the entry does not name. `text` gives the text of a
    path. A path that a script puts together from parts is not found; the record of the opened files shows those."""
    named = re.compile("|".join(glob_regex(g).pattern for g in (*entry.files, *entry.names)) or r"(?!)")
    scripts = [path for path in tree if path.endswith((".py", ".sh")) and named.match(path)]
    words = {word for path in scripts for word in re.findall(r"[\w.-]+(?:/[\w.-]+)+", text(path))}
    return sorted(w for w in words if any((p == w or p.startswith(f"{w}/")) and not named.match(p) for p in tree))


def decide(entry, now, runs, clock):
    """(the run whose result is kept, "") or (None, the reason to run). `entry` is None or a text when the check always
    runs; `now` holds its present inputs."""
    if not isinstance(entry, Entry):
        return None, f"it always runs: {entry or 'it has no entry'}"
    if entry.always:
        return None, f"it always runs: {entry.always}"
    for run in sorted(runs, key=lambda run: (-run.ended, run.verdict == "green")):
        if run.verdict != "green":
            # A run of a time when the check had no entry stored no value of its outside inputs: unknown is no difference.
            unknown = {"entry", *(key for key in entry.outside if run.inputs and run.inputs[key] is None)}
            if run.ancestor or run.inputs is None or all(now.get(k) == run.inputs.get(k) for k in {**now, **run.inputs} if k not in unknown):
                return None, f"its newest result is {run.verdict}: {run.job}"
            continue
        if not run.ancestor:
            continue
        if not run.log:
            return None, f"the log of the result is gone: {run.job}"
        if not 0 <= clock - run.ended <= MAX_AGE_S:
            return None, f"the result is too old: {run.job}"
        differ = [key for key in sorted({**now, **run.inputs}) if now.get(key) != run.inputs.get(key)]
        if differ:
            return None, f"an input changed since {run.job}: {', '.join(differ[:3])}{' ...' * (len(differ) > 3)}"
        return run, ""
    return None, "no green result on an ancestor"


def git(git_dir, *args, ok=(0,)):
    done = subprocess.run(["git", "--git-dir", str(git_dir), *args], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    if done.returncode not in ok:
        raise RuntimeError(f"git {' '.join(args)}: exit {done.returncode}: {done.stderr.decode(errors='replace')}")
    return done


@lru_cache(maxsize=None)
def place_of(git_dir, old, tip):
    """Whether the commit `old` is there, and whether it is `tip` or an ancestor of it."""
    if git(git_dir, "cat-file", "-e", f"{old}^{{commit}}", ok=(0, 1, 128)).returncode:
        return False, False
    return True, git(git_dir, "merge-base", "--is-ancestor", old, tip, ok=(0, 1)).returncode == 0


@lru_cache(maxsize=None)
def tree_at(git_dir, tip):
    rows = (row.split("\t", 1) for row in git(git_dir, "ls-tree", "-r", "-z", tip).stdout.decode().split("\0") if row)
    return {path: what for what, path in rows}


@lru_cache(maxsize=None)
def dump_of(git_dir, blob):
    with tempfile.TemporaryDirectory() as folder:
        file = Path(folder, "justfile")
        file.write_bytes(git(git_dir, "cat-file", "blob", blob).stdout)
        return json.loads(subprocess.run(["just", "--justfile", str(file), "--dump", "--dump-format", "json"], check=True,
                                         stdout=subprocess.PIPE).stdout)


def inputs_at(git_dir, tip, check, entry, outside):
    tree = tree_at(git_dir, tip)
    return inputs(check, entry, tree, dump_of(git_dir, tree["justfile"].split()[2]), outside)


def outside_values(entry, git_dir, skills=Path.home() / ".claude/skills"):
    """The present value of each input that no tip holds: those outside the tree, and the entry itself."""
    if not isinstance(entry, Entry):
        return {"entry": repr(entry)}
    values = {"entry": repr(tuple(entry))}
    for key in entry.outside:
        kind, name = key.split(":", 1)
        if kind == "skill":
            files = sorted(p for p in skills.glob(name) if p.is_file() and "__pycache__" not in p.parts)
            values[key] = sha256(repr([(str(p.relative_to(skills)), p.stat().st_mode, p.read_bytes()) for p in files]).encode()).hexdigest()
        elif kind == "program":
            values[key] = subprocess.run([name, "--version"], check=True, stdout=subprocess.PIPE).stdout.decode()
        elif kind == "commit":
            values[key] = git(git_dir, "rev-parse", "--verify", f"{name}^{{commit}}").stdout.decode().strip()
        else:
            raise ValueError(f"unknown input {key}")
    return values


def write_result(store, check, tip, job, verdict, ended, outside, log):
    """Stores the result of an ended run in one step, and deletes the results of this check that are too old to keep."""
    folder = Path(store, check)
    folder.mkdir(parents=True, exist_ok=True)
    for old in folder.iterdir():
        try:
            if time.time() - old.stat().st_mtime > MAX_AGE_S:
                shutil.rmtree(old)
        except FileNotFoundError:  # the other gate deletes the same folder
            pass
    new = tempfile.mkdtemp(prefix=".new-", dir=folder)
    shutil.copyfile(log, f"{new}/log")
    Path(new, "result.json").write_text(json.dumps({"tip": tip, "job": job, "verdict": verdict, "ended": ended, "outside": outside}))
    os.rename(new, folder / f"{ended:.6f}-{job}")


def log_of(store, check, run):
    return Path(store, check, f"{run.ended:.6f}-{run.job}", "log")


def judge(store, git_dir, tip, check, entry, outside, clock):
    """`decide` for the tree of `tip` and the stored runs."""
    listed = isinstance(entry, Entry) and not entry.always
    now = inputs_at(git_dir, tip, check, entry, outside) if listed else {}
    return decide(entry, now, read_runs(store, git_dir, tip, check, entry) if listed else [], clock)


def read_runs(store, git_dir, tip, check, entry):
    """The stored runs of the check from the newest to the first green one on an ancestor, which `decide` never passes,
    judged for `tip` by its present entry."""
    runs, folder = [], Path(store, check)
    places = [place for place in folder.iterdir() if not place.name.startswith(".new-")] if folder.is_dir() else []
    for place in sorted(places, key=lambda place: -float(place.name.split("-", 1)[0])):
        ended, job = place.name.split("-", 1)
        try:
            result = json.loads((place / "result.json").read_text())
        except FileNotFoundError:
            runs.append(Run("gone", float(ended), job, "", None, True, False))
            continue
        old = result["tip"]
        there, ancestor = place_of(git_dir, old, tip)
        seen = inputs_at(git_dir, old, check, entry, result["outside"]) if there else None
        runs.append(Run(result["verdict"], float(ended), job, old, seen, ancestor, (place / "log").exists()))
        if ancestor and result["verdict"] == "green":
            break
    return runs


def main(argv):
    if len(argv) != 2 or argv[1] not in SCOPES:
        sys.exit(f"usage: {argv[0]} <{'|'.join(SCOPES)}> < changed paths")
    print(verdict(argv[1], [line.strip() for line in sys.stdin if line.strip()]))


if __name__ == "__main__":
    main(sys.argv)
