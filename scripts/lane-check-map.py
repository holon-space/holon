#!/usr/bin/python3
"""Whether a lane diff reaches a path-scoped lane check.

    scripts/select-tests.py --changed-paths <base> | scripts/lane-check-map.py <check>

The changed paths are those of the lane's own diff from the fork point of `<base>`, renames' sources included.

Prints `run` when a changed path is in the check's scope, else
`<check> skipped: diff touches none of <globs>`. A scope holds every path whose
change can turn the check red. Only `just lane-checks` skips by these scopes; a landing gate keeps a green result while no
input of the check changed (`decide`, which scripts/side-by-side.py asks).

    scripts/lane-check-map.py accept-mentions

A person runs this after a red "names ..., which the row of ... does not": it writes each path that a script of a row
writes out, and the row does not name, into scripts/fixtures/lane-check-mentions.txt. Do it only when the check does not
read that path; else name the path in the row. A script that is new there needs its reason written by hand.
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
RECIPES = ("cargo-free-checks", "gate-arch")
RUNNER = ("scripts/side-by-side.sh", "scripts/side-by-side.py", "scripts/shims/fmt-only/cargo")
MAX_AGE_S = 24 * 3600
# The programs that a check starts and that do not come with the system: a new version of one makes each check run. So no
# row names a program. cargo and `rust-toolchain*` stand for the whole toolchain.
PROGRAMS = ("python3", "/usr/bin/python3", "./scripts/python311", "bash", "git", "jj", "just", "zstd", "ast-grep", "jq", "uv", "cargo", "cargo-nextest")
FOR_ALL = ("entry", "system", *(f"program:{name}" for name in PROGRAMS))
MENTIONS = Path(__file__).resolve().parent / "fixtures/lane-check-mentions.txt"
MENTIONS_HEAD = """\
# Paths that a script of a check writes out while the check does not read them, so its row in scripts/lane-check-map.py does
# not name them. The recorded run of each check opened none of them. Written by `scripts/lane-check-map.py accept-mentions`; only the reasons are written by hand.
# <script><tab><why its words are no input of these checks>, then below it: <tab><path><tab><the checks whose rows do not name it>
"""
CHECK_LINE = re.compile(r"\s*check (?:tree|scoped|script) (\S+) ")


class Entry(NamedTuple):
    """What a check can see. files: globs over the tree, with each path that it only asks for. names: globs of files of
    which only the names count, for a folder that it lists. recipes: the recipes and variables of the justfile that it
    runs or reads; what they reach counts too. outside: `skill:<path below ~/.claude/skills>`,
    `commit:<ref>`, `env:<variable>`; the runner gives the check no other variable (`environment`). always: why the gate
    runs the check each time all the same. lane: the globs of `just lane-checks`, empty for a check that it always runs."""
    files: tuple = ()
    names: tuple = ()
    recipes: tuple = ()
    outside: tuple = ()
    always: str = ""
    lane: tuple = ()


def python(*own, files=(), names=(), **more):
    """The entry of a Python check. Each import looks for a module in the folder of the script and in the root."""
    return Entry((*(f"scripts/{name}" for name in own), *files), ("*.py", "scripts/*.py", "scripts/flow-checks/*.py", *names), **more)


def python311(*own, files=(), **more):
    return python("python311", *own, files=files, **more)


def skippable(entry, *listed):
    """The entry of a check that `just lane-checks` may skip. The lane takes all of scripts/, so no list of imports can
    go stale there. listed: the names that decide."""
    return entry._replace(names=(*entry.names, *listed), lane=(*listed, *(g for g in entry.files if g != "justfile" and not g.startswith("scripts/")), *SCRIPTS))


# Each check gets these, and no value of them is an input: where programs, homes and folders are, the language, and the
# files into which scripts/shims write each call.
BASE_ENV = ("PATH", "HOME", "USER", "LOGNAME", "TMPDIR", "LANG", "CARGO_HOME", "RUSTUP_HOME",
            "HOLON_CARGO_RECORD", "HOLON_JUST_RECORD", "HOLON_JUST_RECORD_ARMED")
# scripts/cargo-shape-env.sh makes it the thread count of the tests, and with one thread libtest prints another text.
CORES = ("env:FLOW_JOB_CORES",)

# Why a check always runs.
MAIN = "it judges the diff from main, which moves with each landing"
BUILD = "it builds and runs Rust code of the workspace"
WHOLE = "it reads the list of all tracked files from the history"
LANE = "only `just lane-checks` asks for it"

KNOWN_REDS = ("docs/Testing/KeystoneKnownReds.md", "docs/Testing/known-red-evidence/**",
              "crates/holon-integration-tests/hand-authored-regressions/**",
              "crates/holon-integration-tests/src/pbt/composed/boot_fault.rs")
KNOWN_RED_SCRIPTS = ("check-known-red-evidence.py", "flow-checks/known_reds_table.py", "known_reds_logs.py",
                     "keystone-known-reds.sh", "known-reds-site-anchors.py", "known-reds-replay.bash")
RUST = ("crates/**/*.rs", "frontends/**/*.rs", "tools/**/*.rs", "workspace-hack/**/*.rs")
# What `cargo metadata` reads, and the names by which cargo finds the targets of a package.
MANIFESTS = ("**/Cargo.toml", "**/Cargo.lock", ".cargo/**", "rust-toolchain*")
TARGETS = ("**/README*", "**/src/lib.rs", "**/src/main.rs", "**/build.rs",
           *(f"**/{folder}/{name}" for folder in ("src/bin", "tests", "examples", "benches") for name in ("*.rs", "*/main.rs")))
TIMING = ("timing-split.py", "select-tests.py")
# uv and pytest look for their settings in the root and beside the tests.
UV_FILES = ("uv.toml", "pyproject.toml")
PYTEST_FILES = tuple(f"{folder}{name}" for folder in ("", "scripts/") for name in ("pytest.ini", ".pytest.ini", "pyproject.toml", "tox.ini", "setup.cfg", "conftest.py"))
# What the tests of the landing gate start, with `just` and `cargo` stubbed.
GATE_SCRIPTS = ("gate-*", "cargo-shape-env.sh", "check-compile-shape.py", "check-gate-attestations.py", "check-just-calls-once.py",
                "quiet-wait.sh", "target-gc.py", "timing-breaches.py", "shims/*")
# The real build slot and the lane check, which both import the `flow` package.
SLOT = ("skill:orchestrator/scripts/*", "skill:gh-kanban/flow.py", "skill:gh-kanban/flow/**")
LANE_CHECK = (*SLOT, "skill:orchestrator/agent-patterns/bin/*")

# One row for each check of the two recipes and for the two that only `just lane-checks` skips. A check without a row
# always runs.
ENTRIES = {
    # What `archlint --all` reads (archlint.py collect_all_files), its rules and baseline, and its interpreter.
    "archlint": Entry(always=LANE, lane=("crates/**/*.rs", "frontends/**/*.rs", "crates/**/Cargo.toml", "frontends/**/Cargo.toml",
                                         "Cargo.toml", "*.md", "archlint/**", "scripts/python311")),
    # cargo-deny judges the locked dependency set; the toolchain and `.cargo` files steer the `cargo metadata` it reads.
    "deny": Entry(always=LANE, lane=("**/Cargo.toml", "**/Cargo.lock", "deny.toml", ".cargo/**", "rust-toolchain*", "justfile")),
    # cargo-free-checks
    "model-checking": Entry(always=MAIN),
    "model-checking-trigger": skippable(python(
        "side-by-side.sh", "select-tests.py", files=(
            f"{SPECS}/**", "crates/holon-net/nets/**", "crates/petri-workflow/**", "crates/petri-net/**", "Cargo.toml", "Cargo.lock",
            "rust-toolchain*", ".cargo/**", *spec_sources()), recipes=("CANON",))),
    "model-checking-cache": skippable(python(files=(f"{SPECS}/**",))),
    "model-checking-keystroke-rows": skippable(python(files=(f"{SPECS}/**",))),
    "admission-sites-count": skippable(Entry(("scripts/check-admission-sites.sh", "scripts/test-admission-sites-count.sh"), ("sgconfig.y*ml",))),
    "check-target-leftovers": skippable(Entry(("scripts/check-target-leftovers.sh", "scripts/test-check-target-leftovers.sh"))),
    "admission-sites": Entry(always=WHOLE),
    "regression-descriptions": python("check-regression-descriptions.sh", files=(
        "crates/holon-integration-tests/hand-authored-regressions/*.jsonl",)),
    "timing-assertions": python("check-timing-assertions.sh", "timing-assertions-baseline.txt", *TIMING,
                                files=(*RUST, "**/Cargo.toml", ".config/nextest.toml", "docs/Testing/TimingCritical.md")),
    "timing-split": python("test-timing-split.py", "windowed-gate.py", *TIMING,
                           files=(*RUST, "**/Cargo.toml", ".config/nextest.toml", "docs/Testing/TimingCritical.md")),
    "timing-gate-verdict": skippable(Entry(("scripts/check-timing-gate-verdict.sh", "scripts/timing-gate-steps.sh"))),
    "timeout-margins": python("check-timeout-margins.py", files=(".config/nextest.toml",)),
    "timeout-margins-self-check": python("check-timeout-margins.py"),
    "windowed-gate-proof": skippable(python311("test-windowed-gate-proof.py", "windowed-gate.py")),
    "known-red-evidence": Entry(always=WHOLE),
    "known-red-evidence-self-check": Entry(always=WHOLE),
    "known-reds-fixture": skippable(python("keystone-known-reds-fixture.sh", "fixtures/*", *KNOWN_RED_SCRIPTS, files=KNOWN_REDS)),
    "known-reds-property-checks": skippable(python(
        "known-reds-property-checks.py", "test-known-reds-*.py", "cargo-shape-env.sh", "check-target-leftovers.sh", "fixtures/*",
        "gate-integrate-steps.sh", "lane-nextest.py", "windowed-gate.py", "shims/*", *KNOWN_RED_SCRIPTS, files=KNOWN_REDS)),
    "known-reds-gating-seed": skippable(python("known-reds-property-checks.py", "test-known-reds-property-checks.py")),
    "adr-net-names": python("check-adr-net-names.py", files=("docs/adr/*.md", "crates/**/*.rs")),
    "adr-net-names-self-check": python("check-adr-net-names.py"),
    "share-sink-docs": Entry(always=MAIN),
    "red-logs": python("check-red-logs.py", files=("docs/Testing/red-logs/**",)),
    "red-logs-self-check": python("check-red-logs.py"),
    # It lists the names of the test files and opens none.
    "compile-shape": skippable(python("check-compile-shape.py", "test-check-compile-shape.py", "shims/cargo", files=("Cargo.toml", ".cargo/**"),
                                      recipes=("CANON", "CLIPPY_LINTS")), "crates/*/tests/*.rs"),
    "nextest-no-tests": Entry(always=WHOLE),
    "nextest-no-tests-reach": Entry(always=WHOLE),
    "nextest-no-tests-cases": skippable(python("check-nextest-no-tests.py", "test-check-nextest-no-tests.py")),
    "org-sync-series": python("org-sync-series.py"),
    "count-hash-folders": skippable(python("check-compile-shape.py", "compile-shape-baseline.txt", "count-hash-folders.py", "target-gc.py",
                                           "test-count-hash-folders.py", recipes=("CANON", "CLIPPY_LINTS"))),
    "integrate-track-walls": skippable(python("gate-integrate.sh", "integrate-track-walls.py", "test-integrate-track-walls.py")),
    "known-red-evidence-row-key": skippable(python("check-known-red-evidence.py", "test-known-red-evidence-row-key.py",
                                                   "flow-checks/known_reds_table.py")),
    "known-red-gate-load": skippable(python("known-red-gate-load.py", "test-known-red-gate-load.py")),
    "known-red-sites": Entry(always=WHOLE),
    "python311": skippable(python311("python_stubs.py", "test-python311.py", files=("archlint/**",))),
    "archlint-baseline": skippable(python311(
        "test-archlint-baseline.py", files=("archlint/**",), names=("HANDOFF.md", "crates/a/**", "crates/b/**", "crates/c/**"))),
    "archlint-test-modules": skippable(python311("test-archlint-test-modules.py", files=("archlint/**",))),
    "twin-own-red-names": skippable(python311("test-twin-own-red.py", "twin-own-red.sh")),
    "planted-fault-verdict": skippable(python311("planted-fault.sh", "test-planted-fault.py")),
    "featuremap": python("featuremap.py", files=("docs/**", "assets/**", "crates/**/*.rs", "frontends/**/*.rs"),
                         names=("frontends/gpui/android/**", "frontends/gpui/ios/**")),
    "bugfunnel-pbt": python("bugfunnel.py", "test_bugfunnel.py", files=UV_FILES, lane=SCRIPTS),
    "wait-profile-pbt": python("wait-profile.py", "test_wait_profile.py", files=UV_FILES, lane=SCRIPTS),
    "just-calls-once": skippable(python("check-just-calls-once.py", "test-just-calls-once.py", "shims/*")),
    "keep-check-results": Entry(always=WHOLE),
    "lane-check-map": python311("**", files=("justfile", f"{SPECS}/**", "archlint/**"), names=(
        "*.md", "crates/**", "frontends/**", "Cargo.toml", "docs/Testing/known-red-evidence/**"))._replace(lane=(f"{SPECS}/**", "archlint/**", *SCRIPTS)),
    "select-tests-fork-point": python("select-tests.py", "test-select-tests-fork-point.py"),
    "hickory-dnssec-off": python("check-hickory-dnssec-off.py", files=("**/Cargo.lock",)),
    "hickory-dnssec-off-self-check": python("check-hickory-dnssec-off.py"),
    "every-test-has-a-recipe": python("**", files=("justfile",)),
    "gate-run": skippable(python("gate-run.py", "test-gate-run.py")),
    "gate-run-trouble": skippable(python("gate-run.py", "test-gate-run.py", "test-gate-run-trouble.py")),
    "side-by-side": python("lane-check-map.py", "side-by-side.py", "side-by-side.sh", "test-side-by-side.py",
                           files=(f"{SPECS}/**",), recipes=RECIPES, lane=SCRIPTS),
    "two-recipe-runs": python("lane-check-map.py", "side-by-side.py", "side-by-side.sh", "test-two-recipe-runs.py",
                              files=(f"{SPECS}/**",), lane=SCRIPTS),
    "android": python("android/**", "test-android.sh", files=(*UV_FILES, *PYTEST_FILES), lane=SCRIPTS),
    "arch-gaps-items": python("flow-checks/arch-gaps.py", "flow-checks/arch_gaps_harness.py", "flow-checks/arch_gaps_model.py",
                               "flow-checks/test-arch-gaps-items.py", files=UV_FILES, lane=SCRIPTS),
    "arch-gaps-errors": python("flow-checks/arch-gaps.py", "flow-checks/arch_gaps_harness.py", "flow-checks/arch_gaps_model.py",
                               "flow-checks/test-arch-gaps-errors.py", files=UV_FILES, lane=SCRIPTS),
    "check-gate-attestations": skippable(python("check-gate-attestations.py", "test-check-gate-attestations.py")),
    # It asks which paths the recipe and its real checks name, so the paths themselves count only as names.
    "copy-tree": skippable(python(
        "featuremap.py", "lane-check-map.py", "python_stubs.py", "side-by-side.sh", "test-cargo-free-checks.py",
        "test-copy-tree-tracks-tree-under-test.py", files=("justfile", f"{SPECS}/**"), names=(
            "scripts/**", "docs/Architecture/FeatureMap.md", "docs/Architecture/featuremap.yaml", "docs/Testing/KeystoneKnownReds.md",
            "crates/holon-integration-tests/src/pbt/transitions/mod.rs"))),
    "merged-test-list": skippable(python("check-merged-test-list.py")),
    "gate-keystone-tour": skippable(python("check-target-leftovers.sh", "gate-failed-ids.py", "test-gate-keystone-tour.py",
                                           "gate-integrate-steps.sh", *KNOWN_RED_SCRIPTS, files=KNOWN_REDS)),
    "just-record-nested": skippable(python311(
        "check-just-calls-once.py", "lane-check-map.py", "side-by-side.py", "side-by-side.sh", "test-gate-arch-verdicts.py", "test-just-record-nested.py",
        "test-known-reds-mutants.py", "shims/*", recipes=(*RECIPES, "arch-validate"))),
    # It runs the armv7 test script on a copy of the crate.
    "target-gc": skippable(python(*GATE_SCRIPTS, "compile-shape-baseline.txt", "count-hash-folders.py", "test-target-gc.py",
                                  files=("frontends/blit/linuxfb/**",), recipes=("CANON", "CLIPPY_LINTS"))),
    "fmt-check": Entry((*RUST, "guests/**/*.rs", *MANIFESTS, "**/rustfmt.toml", "**/.rustfmt.toml"), TARGETS),
    # gate-arch
    "gate-arch-verdicts": python311("lane-check-map.py", "side-by-side.py", "side-by-side.sh", "test-gate-arch-verdicts.py", "test-known-reds-mutants.py",
                                    recipes=("gate-arch",)),
    "run-step-header": python("cargo-shape-env.sh", "check-compile-shape.py", "check-just-calls-once.py", "lane-nextest.py", "shims/*",
                              "flow-checks/fixtures/run-step-header.txt", "flow-checks/run-step.sh", "flow-checks/test-run-step-header.py",
                              files=("justfile", "rust-toolchain*"), outside=LANE_CHECK),
    "select-tests-registry-data": Entry(always=WHOLE),
    "select-tests-dev-edges": python("select-tests.py", "test-select-tests-dev-edges.py", files=MANIFESTS, names=TARGETS),
    "light-paths-gate": Entry(always="it reads a file of gh-kanban that may not leave this machine, so it has no record"),
    "release-shape-shipped-shapes": Entry(always="it copies the whole tree, so no record can confirm a list"),
    "planted-faults-off": Entry(always=BUILD),
    "gate-integrate-tmpdir": python(*GATE_SCRIPTS, "test-gate-integrate-tmpdir.py", files=("justfile", "rust-toolchain*"),
                                  outside=SLOT),
    "gate-integrate-reuse": Entry(always="it reads every Rust file, and each landing changes one"),
    "windowed-gate-logs": python("flow-checks/test-windowed-gate-logs.py", "windowed-gate.py", *KNOWN_RED_SCRIPTS,
                                 files=(*KNOWN_REDS, ".config/nextest.toml"), names=("frontends/gpui/Cargo.toml",), outside=LANE_CHECK),
    "windowed-gate-unit-logs": python("test-windowed-gate-unit-logs.py", "windowed-gate.py"),
    "lane-nextest": python("cargo-shape-env.sh", "lane-nextest.py", "nextest_fixture.py", "test-lane-nextest.py", "flow-checks/run-step.sh",
                           "shims/*", *KNOWN_RED_SCRIPTS, files=(
                               "justfile", "docs/Testing/KeystoneKnownReds.md", "rust-toolchain*",
                               "crates/holon-integration-tests/hand-authored-regressions/*.jsonl"), outside=CORES),
    "select-tests-self-check": Entry(always=WHOLE),
    "own-locks": python("test_own_locks_resolve.py", files=("justfile", *MANIFESTS), names=TARGETS),
    "owned-known-reds": Entry(always="it reads old commits of the history"),
    "tests-cover-diff": python("flow-checks/fixtures/*", "flow-checks/test-tests-cover-diff.py", "flow-checks/tests-cover-diff.py",
                               "gate-integrate.sh", "gate-timing.sh", *TIMING, files=(*RUST, *MANIFESTS, "justfile", ".config/nextest.toml"),
                               names=TARGETS),
    "undeclared-test-files": python("flow-checks/fixtures/undeclared-test-files/*", "flow-checks/test-undeclared-test-files.py",
                                    "flow-checks/undeclared-test-files.py", files=("crates/holon-transition-contract/**", "rust-toolchain*")),
    "select-tests-nextest-line": python(
        "cargo-shape-env.sh", "lane-nextest.py", "select-tests.py", "test-select-tests-nextest-line.py", "flow-checks/run-step.sh",
        "flow-checks/tests-cover-diff.py", "shims/*", *KNOWN_RED_SCRIPTS, files=(
            "justfile", "docs/Testing/KeystoneKnownReds.md", "rust-toolchain*",
            "crates/holon-integration-tests/hand-authored-regressions/*.jsonl"), outside=CORES),
    "gate-extra-nextest": Entry(always=MAIN),
    "gate-integrate-attestations": python(*GATE_SCRIPTS, "test-gate-integrate-attestations.py", files=("justfile", "rust-toolchain*"),
                                  outside=SLOT),
    "merged-binaries-one-process": Entry(always=BUILD),
    "cargo-free-checks-recipe": Entry(always="it takes all of scripts/ as input and ends in about a minute, so a list would keep little"),
    "known-reds-mutants": Entry(always=MAIN),
    "known-reds-draw-floor": Entry(always=MAIN),
    "test-input-key": Entry(always=MAIN),
    "architecture_rules": Entry(always=BUILD),
}
SCOPES = {check: entry.lane for check, entry in ENTRIES.items() if entry.lane}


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


class Run(NamedTuple):
    """One run of a check: `verdict` is green, red, started (it has no end, or none yet) or gone. `inputs` is
    None when its tip is gone, `ancestor` says whether its tip is the present tip or an ancestor of it, `log` whether its log is there."""
    verdict: str
    ended: float
    job: str
    tip: str
    inputs: dict
    ancestor: bool
    log: bool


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
    todo = [("variable" if name in dump["assignments"] else "recipe", name) for name in names]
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
    seen = matcher((*entry.files, *RUNNER))
    listed = {f"names {g}": sorted(filter(matcher([g]), tree)) for g in entry.names}
    return {**{path: value for path, value in tree.items() if seen(path)}, **listed,
            **recipe_inputs(check, entry.recipes, dump), **{key: outside.get(key) for key in (*FOR_ALL, *entry.outside)}}


def matcher(globs):
    return re.compile("|".join(glob_regex(g).pattern for g in globs) or r"(?!)").match


def unnamed(entry, tree, text):
    """(script, path) for each path of the tree that a script of the entry writes out and the entry does not name. A file
    needs its content in the entry, a folder its names. `text` gives the text of a path. A path that a script puts together from parts is not found; the record of the opened files shows those."""
    own, read, named = matcher(entry.files), matcher((*entry.files, *RUNNER)), matcher((*entry.files, *entry.names, *RUNNER))
    scripts = [path for path in tree if path.endswith((".py", ".sh")) and own(path)]
    words = {(path, word) for path in scripts for word in re.findall(r"[\w.-]+(?:/[\w.-]+)+", text(path))}
    missing = {path for path in tree if not read(path)} | {str(folder) for path in tree if not named(path) for folder in Path(path).parents}
    return sorted(pair for pair in words if pair[1] in missing)


def mentions(root):
    """{script: {path: the checks}} for what `unnamed` finds in the rows of the table."""
    listed = subprocess.run(["git", "-C", str(root), "ls-files", "-z"], check=True, stdout=subprocess.PIPE).stdout
    tree, text, found = listed.decode().split("\0")[:-1], lru_cache(maxsize=None)(lambda path: Path(root, path).read_text()), {}
    for check, entry in ENTRIES.items():
        for script, path in unnamed(entry, tree, text) if not entry.always else ():
            found.setdefault(script, {}).setdefault(path, set()).add(check)
    return found


def read_mentions(text):
    """({script: {path: the checks}}, {script: reason}) of the fixture."""
    accepted, reasons = {}, {}
    for line in text.splitlines():
        if line.startswith("#"):
            continue
        first, second, *checks = line.split("\t")
        if first:
            script, reasons[first], accepted[first] = first, second, {}
        else:
            accepted[script][second] = set(checks[0].split())
    return accepted, reasons


def write_mentions(found, reasons):
    return MENTIONS_HEAD + "".join(f"{script}\t{reasons.get(script, '')}\n" + "".join(
        f"\t{path}\t{' '.join(sorted(checks))}\n" for path, checks in sorted(paths.items())) for script, paths in sorted(found.items()))


def decide(entry, now, runs, clock):
    """(the run whose result is kept, "") or (None, the reason to run). `entry` is None or a text when the check always
    runs; `now` holds its present inputs."""
    always = entry.always if isinstance(entry, Entry) else entry or "it has no entry"
    if always:
        return None, f"it always runs: {always}"
    for run in sorted(runs, key=lambda run: (-run.ended, run.verdict == "green")):
        if run.verdict != "green":
            return None, f"a newer result is {run.verdict}: {run.job}"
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


@lru_cache(maxsize=None)
def versions(programs):
    """{`program:<name>`: what it says of its version, None when it is not there}, asked past the stand-ins of scripts/shims."""
    env = {**os.environ, "PATH": os.pathsep.join(d for d in os.environ["PATH"].split(os.pathsep) if "/scripts/shims" not in d)}
    ask = lambda name: subprocess.run([name, "--version"], check=True, stdout=subprocess.PIPE, env=env).stdout.decode()
    return {f"program:{name}": ask(name) if shutil.which(name, path=env["PATH"]) else None for name in programs}


def outside_values(entry, git_dir, skills=Path.home() / ".claude/skills"):
    """The present value of each input that no tip holds: those outside the tree, and the entry itself."""
    if not isinstance(entry, Entry):
        return {"entry": repr(entry)}
    values = {"entry": repr(tuple(entry)), "system": " ".join(os.uname()[2:]), **versions(PROGRAMS)}
    for key in entry.outside:
        kind, name = key.split(":", 1)
        if kind == "skill":
            files = sorted(p for p in skills.glob(name) if p.is_file() and "__pycache__" not in p.parts)
            values[key] = sha256(repr([(str(p.relative_to(skills)), p.stat().st_mode, p.read_bytes()) for p in files]).encode()).hexdigest()
        elif kind == "commit":
            values[key] = git(git_dir, "rev-parse", "--verify", f"{name}^{{commit}}").stdout.decode().strip()
        elif kind == "env":
            values[key] = os.environ.get(name)
        else:
            raise ValueError(f"unknown input {key}")
    return values


def environment(entry, env):
    """The variables for a run of the check. A function that the recipe exports is text of the recipe, so an input."""
    if not isinstance(entry, Entry) or entry.always:
        return dict(env)
    named = {*BASE_ENV, *(key[len("env:"):] for key in entry.outside if key.startswith("env:"))}
    return {name: value for name, value in env.items() if name in named or name.startswith("BASH_FUNC_")}


def write_result(store, check, tip, job, verdict, ended, outside, log):
    """Stores the start or the result of a run in one step, and deletes the results of this check that are too old to keep."""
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
    if argv[1:] == ["accept-mentions"]:
        found, reasons = mentions(MENTIONS.parents[2]), read_mentions(MENTIONS.read_text())[1]
        MENTIONS.write_text(write_mentions(found, reasons))
        sys.exit("\n".join(f"write the reason of {script} into {MENTIONS}" for script in sorted(found) if not reasons.get(script)) or 0)
    if len(argv) != 2 or argv[1] not in SCOPES:
        sys.exit(f"usage: {argv[0]} <{'|'.join(SCOPES)}> < changed paths")
    print(verdict(argv[1], [line.strip() for line in sys.stdin if line.strip()]))


if __name__ == "__main__":
    main(sys.argv)
