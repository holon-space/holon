#!/usr/bin/env python3
"""Property check of the lane selection that scripts/select-tests.py prints for a diff of registry data, and of
the step lines its `PATH_RECIPES` rows add.

Run from the workspace root: `python3 scripts/test-select-tests-registry-data.py` (SEED=<n>, CASES=<n>, default 40;
SELECT_TESTS_BASE=<jj rev> also compares with the selector of that revision).
Registry data is the known-red registry, its evidence dir and the generated FeatureMap. Each change set is drawn
from the tracked files of this tree plus deleted evidence paths and near-miss paths, and its input class decides
the oracle:
- registry only, or registry plus other registry data: the printed lines are exactly the registry's own checks and
  stderr names the rule (P1; P1 also makes adding or removing data paths beside the registry change nothing, P3);
- every other class (data without the registry, any non-data path): the lines equal the selection with the rule
  switched off (P2) and, with SELECT_TESTS_BASE, the selection of that revision; for data without the registry,
  adding a data path keeps both equalities (P3);
- the result (lines or error, and stderr) is the same for the drawn order of the changed paths, its reverse and a third order,
  and of the command in two processes;
- the error names each changed file without a rule, sorted by path, one per line: it is the errors of the paths
  selected alone, joined;
- the integrate gate keeps the tour and the hand-authored cases for registry data;
- a `PATH_RECIPES` row's line is printed when a changed path starts with its prefix and, for a recipe no
  `OWNER_RECIPES` row names, only then (P4); a row for ARM_PREFIX names a justfile recipe. Mixed change sets also
  draw a path under ARM_PREFIX beside other paths, and a path that only shares its prefix text; each must be drawn.
Fixed cases run first. Each failing case is printed as its explicit path list.
"""
import contextlib
import functools
import importlib.util
import inspect
import io
import itertools
import os
import random
import subprocess
import sys
import tempfile
from collections import Counter
from pathlib import Path, PurePosixPath

from jj_read import jj, tree_files

REPO = Path(__file__).resolve().parent.parent


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


st = load("select_tests", REPO / "scripts/select-tests.py")

REGISTRY = "docs/Testing/KeystoneKnownReds.md"
FEATUREMAP = "docs/Architecture/FeatureMap.md"
EVIDENCE_DIR = "docs/Testing/known-red-evidence/"
GONE_EVIDENCE = "docs/Testing/known-red-evidence/a-retired-row/keystone-smoke-gate.log.zst"
# Paths beside registry data that are not registry data.
NEAR_MISS = ["docs/Testing/WindowedKnownReds.md", "docs/Architecture/featuremap.yaml",
             "docs/Testing/known-red-evidence-x/a.log", "docs/Testing/KeystoneKnownReds.md.orig",
             "docs/Testing/known-red-evidence.md"]
ROWS_ONLY_DIFF = [REGISTRY, FEATUREMAP,
                  "docs/Testing/known-red-evidence/typechars-no-focused-block/keystone-smoke-gate.log.zst",
                  "docs/Testing/known-red-evidence/splitblock-caret-past-dense-projection-content/keystone-smoke-gate.log.zst"]
CRATE_SOURCES = [f"crates/{crate}/src/lib.rs" for crate in ("holon-api", "holon-core", "holon-frontend", "holon-org-format")]
# The crate whose `target_arch = "arm"` SIMD paths only an armv7 run reaches.
ARM_PREFIX = "frontends/blit/linuxfb/"
INERT, FULL, UNDER_ARM, ARM_SIBLING = ("registry + one inert non-data path", "mixed",
                                       "a path under ARM_PREFIX beside others", "a path that only shares ARM_PREFIX's text")
MIXED_SHAPES = (INERT, FULL, UNDER_ARM, ARM_SIBLING)
NO_RULE = "two or three files without a rule"
REGISTRY_ONLY, REGISTRY_AND_DATA, DATA_NO_REGISTRY, MIXED = ("registry only", "registry + other data",
                                                            "data without registry", "mixed")
CLASSES = (REGISTRY_ONLY, REGISTRY_AND_DATA, DATA_NO_REGISTRY, MIXED)
# (input class, change set), run before the drawn ones.
EXAMPLES = [
    (REGISTRY_AND_DATA, ROWS_ONLY_DIFF),
    (MIXED, ROWS_ONLY_DIFF + ["crates/holon-integration-tests/src/pbt/known_reds.rs"]),
    (MIXED, [REGISTRY, "scripts/keystone-known-reds.sh"]),
    (DATA_NO_REGISTRY, ROWS_ONLY_DIFF[1:]),
    (REGISTRY_ONLY, [REGISTRY]),
    (REGISTRY_AND_DATA, [REGISTRY, GONE_EVIDENCE]),
    (DATA_NO_REGISTRY, [GONE_EVIDENCE]),
    (DATA_NO_REGISTRY, []),
    *[(MIXED, [REGISTRY, p]) for p in NEAR_MISS],
    (MIXED, [f"{ARM_PREFIX}src/simd_arm.rs", "docs/Testing/Testing.md"]),
    (MIXED, [f"{ARM_PREFIX}kindle/cargo-armv7.sh"]),
    (MIXED, ["frontends/blit/linuxfb-sibling/src/lib.rs", "frontends/blit/src/lib.rs"]),
    (MIXED, ["scripts/fixtures/test-input-key/crates/e/Cargo.toml",
             "scripts/fixtures/test-input-key/crates/c/tests/runtime_env.rs"]),
]


def is_data(path):
    return path in (REGISTRY, FEATUREMAP) or path.startswith(EVIDENCE_DIR)


def classify(changed):
    if not all(is_data(p) for p in changed):
        return MIXED
    if REGISTRY not in changed:
        return DATA_NO_REGISTRY
    return REGISTRY_ONLY if changed == [REGISTRY] else REGISTRY_AND_DATA


def pools(meta):
    """{pool: sorted paths}: the files of this tree, plus paths a diff can hold that the tree does not (a deleted evidence file, near misses)."""
    dirs, _ = st.workspace_graph(meta)
    files = sorted(p for p in tree_files(REPO) if (REPO / p).is_file())
    assert REGISTRY in files, f"{REGISTRY} is not tracked in {REPO}"
    crate_src, crate_tests = [], []
    for p in files:
        o = st.owner(PurePosixPath(p), dirs)
        if o and p.endswith(".rs"):
            (crate_tests if dirs[o] / "tests" in PurePosixPath(p).parents else crate_src).append(p)
    found = {
        "data": [p for p in files if is_data(p) and p != REGISTRY] + [GONE_EVIDENCE],
        "docs": [p for p in files if p.startswith("docs/") and not is_data(p)],
        "near miss": NEAR_MISS,
        "scripts": [p for p in files if p.startswith("scripts/")],
        "crate src": crate_src,
        "crate tests": crate_tests,
        "root": [p for p in files if "/" not in p or p.startswith(".cargo/")],
        "path rows": [p for p in files if any(p.startswith(prefix) for prefix in PATH_ROWS)],
        "arm": [p for p in files if p.startswith(ARM_PREFIX)],
        # Directory prefixes with a sibling name: the same text before the slash.
        "prefix siblings": [f"{prefix[:-1]}-sibling/src/lib.rs" for prefix in PATH_ROWS if prefix.endswith("/")],
    }
    outside = {PurePosixPath(p).parent for p in files if p.endswith("/Cargo.toml")} - set(dirs.values())
    found["outside crates"] = [p for p in files if not outside.isdisjoint(PurePosixPath(p).parents)]
    empty = [k for k, v in found.items() if not v]
    assert not empty, f"pools {empty} are empty"
    return found


def draw(rng, pool):
    return rng.sample(pool, rng.randint(0, min(3, len(pool))))


def others(rng, pools_, keep):
    """One to three paths of the non-data pools for which `keep` holds."""
    pool = [p for k in ("docs", "scripts", "crate src", "crate tests", "path rows") for p in pools_[k] if keep(p)]
    return rng.sample(pool, rng.randint(1, 3))


def draw_case(rng, pools_, cls, shape):
    """(input class, sub-shape, change set) of input class `cls`; a mixed set holds a non-data path and has the
    sub-shape `shape`."""
    if cls == REGISTRY_ONLY:
        changed = [REGISTRY]
    elif cls == REGISTRY_AND_DATA:
        changed = [REGISTRY] + rng.sample(pools_["data"], rng.randint(1, 3))
    elif cls == DATA_NO_REGISTRY:
        changed = draw(rng, pools_["data"])
    elif shape == INERT:
        changed = [REGISTRY, rng.choice(pools_[rng.choice(["docs", "scripts", "near miss"])])]
    elif shape == UNDER_ARM:
        changed = [rng.choice(pools_["arm"])] + others(rng, pools_, lambda p: True)
    elif shape == NO_RULE:
        shuffled = rng.sample(pools_["outside crates"], len(pools_["outside crates"]))
        no_rule = itertools.islice((p for p in shuffled if isinstance(alone(p), str)), rng.randint(2, 3))
        changed = [*no_rule, *draw(rng, pools_["docs"]), *draw(rng, pools_["crate src"])]
    elif shape == ARM_SIBLING:
        sibling = [p for p in pools_["prefix siblings"] if p.startswith(ARM_PREFIX[:-1])]
        changed = sibling + others(rng, pools_, lambda p: not p.startswith(ARM_PREFIX))
    else:
        changed = ([REGISTRY] if rng.random() < 0.5 else []) + draw(rng, pools_["data"])
        for k in (k for k in pools_ if k not in ("data", "outside crates")):
            # A root build file selects every crate; drawn as often as the others it would mask the narrower lines.
            changed += draw(rng, pools_[k]) if k != "root" or rng.random() < 0.15 else []
        if all(is_data(p) for p in changed):
            changed.append(rng.choice(pools_[rng.choice(["docs", "near miss", "scripts", "crate src"])]))
    if cls != MIXED:
        shape = cls
    rng.shuffle(changed)
    return cls, shape, changed


def run(sut, changed, **rule):
    err = io.StringIO()
    with contextlib.redirect_stderr(err):
        try:
            lines = sut.selection(REPO, META, list(changed), **rule)
        except ValueError as e:
            lines = f"ValueError: {e}"
    return lines, err.getvalue()


@functools.cache
def alone(path):
    return run(st, [path])[0]


def order_problems(rng, changed, result):
    orders = (changed[::-1], rng.sample(changed, len(changed)))
    return [f"the result changes with the order of the changed paths: {result} / in the order {order}: {other}"
            for order in orders if (other := run(st, order)) != result]


def error_problems(changed, lines):
    if any(st.is_all_trigger(PurePosixPath(p)) for p in changed):
        want = []
    else:
        want = [e.removeprefix("ValueError: ") for e in map(alone, sorted(set(changed))) if isinstance(e, str)]
    got = lines.removeprefix("ValueError: ").split("\n") if isinstance(lines, str) else []
    return [] if got == want else [f"the error lines are {got}, expected {want}"]


def expected_registry_lines():
    canon = "--workspace --features " + ",".join(st.canon_features(REPO))
    return [f"clippy: {canon}",
            f"nextest: {canon} --no-tests=fail --profile load-tolerant"
            " -E 'package(holon-integration-tests) & kind(lib) & test(/^pbt::known_reds::/)'",
            "known-reds-fixture: just known-reds-fixture"]


def full_selection_problems(changed, lines):
    found = []
    if "registry_data" not in inspect.signature(st.selection).parameters:
        found.append("P2: selection() has no `registry_data` parameter to switch the rule off")
    elif lines != (off := run(st, changed, registry_data=frozenset())[0]):
        found.append(f"P2: prints {lines}, with the rule off {off}")
    if BASE:
        old = run(BASE, changed)[0]
        if lines != old:
            found.append(f"P2: prints {lines}, the base selector {old}")
    return found


def path_row_problems(changed, lines):
    """P4: a row's line is printed when a changed path starts with its prefix; a recipe no owner row names, only then."""
    owned = set(st.owner_recipes(REPO).values())
    found = []
    for recipe in sorted(set(PATH_ROWS.values())):
        line = st.recipe_line(f"just {recipe}")
        covered = any(p.startswith(prefix) for p in changed for prefix, r in PATH_ROWS.items() if r == recipe)
        if covered and line not in lines:
            found.append(f"P4: no `{line}` line, a changed path starts with a prefix of its row: {lines}")
        if not covered and f"just {recipe}" not in owned and line in lines:
            found.append(f"P4: `{line}` printed, no changed path starts with a prefix of its row")
    return found


def arm_row_problems():
    recipe = PATH_ROWS.get(ARM_PREFIX)
    if recipe is None:
        return [f"no PATH_RECIPES row for {ARM_PREFIX}: its arm-only SIMD paths run in no lane step"]
    recipes = st.justfile_recipes((REPO / "justfile").read_text())
    return [] if recipe in recipes else [f"the PATH_RECIPES row for {ARM_PREFIX} names `{recipe}`, no justfile recipe"]


def problems(rng, cls, changed, pools_):
    assert classify(changed) == cls, (cls, changed)
    found = []
    lines, err = run(st, changed)
    found += order_problems(rng, changed, (lines, err)) + error_problems(changed, lines)
    if isinstance(lines, list):
        found += path_row_problems(changed, lines)
    if cls in (REGISTRY_ONLY, REGISTRY_AND_DATA):
        want = expected_registry_lines()
        if lines != want:
            extra = [m for m in ("package(holon-gpui)", "package(holon-tui)", "hand-authored:", "windowed:", "timing:")
                     if any(m in line for line in lines)]
            found.append(f"P1: prints {lines} (holds {extra}), expected {want}")
        rule_line = f"registry data only: {len(changed)} paths; the registry's own checks"
        if rule_line not in err:
            found.append(f"P1: stderr does not name the rule ({rule_line!r}): {err.strip()!r}")
        return found
    found += full_selection_problems(changed, lines)
    if cls == DATA_NO_REGISTRY:
        grown = changed + [p for p in [rng.choice(pools_["data"])] if p not in changed]
        found += [f"P3, grown to {grown}: {f}" for f in full_selection_problems(grown, run(st, grown)[0])]
    return found


def integrate_problems():
    """The integrate gate keeps its full run for registry data: the tour and the hand-authored cases."""
    found = []
    for changed in ([REGISTRY], ROWS_ONLY_DIFF):
        with contextlib.redirect_stderr(io.StringIO()):
            got = {step for step, _, _ in st.quiet_gate_selection(REPO, META, "integrate", changed)}
        for step in ("keystone-tour", "hand-authored"):
            if step not in got:
                found.append(f"integrate gate, {changed}: no {step} step in {sorted(got)}")
    return found


def command_problems():
    """The command prints the same for one change in two processes, whose string sets iterate in different orders."""
    results = []
    for hash_seed, changed in (("4", CRATE_SOURCES), ("6", CRATE_SOURCES[::-1])):
        with tempfile.NamedTemporaryFile("w", suffix=".txt") as paths:
            paths.write("\n".join(changed))
            paths.flush()
            done = subprocess.run([sys.executable, st.__file__, "--gate", "integrate", "--paths-from", paths.name],
                                  cwd=REPO, capture_output=True, text=True, env={**os.environ, "PYTHONHASHSEED": hash_seed})
        results.append((done.returncode, done.stdout, done.stderr))
    if results[0] == results[1] and results[0][0] == 0:
        return []
    return [f"the command, {CRATE_SOURCES} in two orders: {results[0]} / {results[1]}"]


def base_selector(rev):
    if not rev:
        return None
    text = jj("file", "show", "-r", rev, "scripts/select-tests.py")
    path = Path(tempfile.mkdtemp()) / "select_tests_base.py"
    path.write_text(text)
    return load("select_tests_base", path)


META = st.load_metadata()
PATH_ROWS = st.path_recipes(REPO)
BASE = base_selector(os.environ.get("SELECT_TESTS_BASE"))


def main():
    seed = int(os.environ.get("SEED", random.randrange(2**32)))
    rng = random.Random(seed)
    pools_ = pools(META)
    # Classes cycle so each holds a quarter of these draws; only the paths are random.
    # Mixed sets cycle through their sub-shapes the same way.
    cases = int(os.environ.get("CASES", "40"))
    drawn = [draw_case(rng, pools_, CLASSES[i % len(CLASSES)], MIXED_SHAPES[i // len(CLASSES) % len(MIXED_SHAPES)])
             for i in range(cases)]
    drawn += [draw_case(rng, pools_, MIXED, NO_RULE) for _ in range(max(1, cases // 10))]
    print(f"drawn with seed {seed}; pool sizes {({k: len(v) for k, v in pools_.items()})}")
    print(f"base selector: {os.environ.get('SELECT_TESTS_BASE') or 'none (SELECT_TESTS_BASE unset)'}")
    failures = integrate_problems() + arm_row_problems() + command_problems()
    for cls, changed in EXAMPLES + [(cls, changed) for cls, _, changed in drawn]:
        for f in problems(rng, cls, changed, pools_):
            failures.append(f"({cls!r}, {changed}): {f}")
    classes = Counter(cls for cls, _, _ in drawn)
    shapes = Counter(s for _, s, _ in drawn)
    failures += [f"no drawn change set of sub-shape {s!r}: P4 never ran on it" for s in (UNDER_ARM, ARM_SIBLING)
                 if not shapes[s]]
    print(f"drawn cases per input class: {dict(classes)}; sub-shapes: {dict(Counter(s for _, s, _ in drawn))}")
    for f in failures:
        print(f"FAIL: {f}")
    print(f"test-select-tests-registry-data: {len(failures)} failure(s)")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
