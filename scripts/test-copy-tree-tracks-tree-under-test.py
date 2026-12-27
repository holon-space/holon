#!/usr/bin/env python3
"""Property check: test-cargo-free-checks.py's `copy_tree` copies exactly the listed files of the tree under test.

Run: `python3 scripts/test-copy-tree-tracks-tree-under-test.py` (CASES=<n> draws n cases, default 10).
A tester copy holds the implementer's commit as recorded plus the tester's new files, while the working copy of
`LANE_REPO` moves on. Each case draws listed files the working copy gained after the copy, listed files only the
tester copy holds, and files of the tester copy outside the list; the copy must hold the listed files of the tester
copy and nothing else. The runs together must draw each kind at least once. EXAMPLES run first.
"""
import importlib.util
import os
import random
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("cargo_free_checks", HERE / "test-cargo-free-checks.py")
cfc = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cfc)

LISTED = cfc.listed()
REGEXES = [cfc.lane_check_map.glob_regex(g) for g in LISTED]


def inside(rel):
    return any(r.match(rel) for r in REGEXES)


INSIDE = [f"scripts/n{i}.py" for i in range(4)] + [f"docs/Testing/ModelChecking/n{i}.md" for i in range(2)]
OUTSIDE = [f"docs/outside/n{i}.md" for i in range(3)]
NAMES = ["scripts/a.py", "scripts/b.sh", "docs/x.md", "crates/c/src/lib.rs", "justfile"]
assert all(map(inside, INSIDE)) and not any(map(inside, OUTSIDE)), f"the drawn files do not fit the list {LISTED}"
# (listed files the LANE_REPO working copy gained after the copy, listed files only the tester copy holds,
#  files of the tester copy outside the list)
EXAMPLES = [(["scripts/n0.py"], [], []), ([], ["scripts/n1.py"], ["docs/outside/n0.md"])]


def draw(rng):
    pool = INSIDE[:]
    rng.shuffle(pool)
    k, m = rng.randrange(3), rng.randrange(3)
    return pool[:k], pool[k:k + m], rng.sample(OUTSIDE, rng.randrange(3))


def files(root):
    return {str(p.relative_to(root)) for p in root.rglob("*") if p.is_file() and ".git" not in p.parts and ".jj" not in p.parts}


def write(root, rels):
    for rel in rels:
        (root / rel).parent.mkdir(parents=True, exist_ok=True)
        (root / rel).write_text(rel)


def check(case):
    gained, tester_only, outside = case
    with tempfile.TemporaryDirectory() as d:
        d = Path(d)
        lane, copy, dest = d / "lane", d / "copy", d / "dest"
        write(lane, NAMES)
        subprocess.run(["jj", "git", "init", "--quiet"], cwd=lane, check=True)
        write(copy, NAMES + tester_only + outside)
        write(lane, gained)
        subprocess.run(["jj", "-R", str(lane), "status", "--quiet"], check=True, stdout=subprocess.DEVNULL)
        os.environ["LANE_REPO"] = str(lane)
        cfc.REPO = copy
        try:
            returned = cfc.copy_tree(dest, LISTED)
        except Exception as e:
            return f"copy_tree raised {type(e).__name__}: {e}"
        expected = {f for f in files(copy) if inside(f)}
        if files(dest) != expected or {str(p) for p in returned} != expected:
            return f"copied {sorted(files(dest))}, returned {sorted(map(str, returned))}, listed files of the tree under test {sorted(expected)}"
    return None


def main():
    seed = random.randrange(2**32)
    rng = random.Random(seed)
    cases = EXAMPLES + [draw(rng) for _ in range(int(os.environ.get("CASES", "10")))]
    failures = [(case, why) for case in cases if (why := check(case))]
    for case, why in failures:
        print(f"FAIL EXAMPLES entry {case}: {why}")
    drawn = [sum(len(case[i]) for case in cases) for i in range(3)]
    print(f"drawn files: {drawn[0]} gained by the working copy, {drawn[1]} listed only in the tester copy, {drawn[2]} outside the list")
    if 0 in drawn:
        failures.append((None, "a kind of drawn file never ran"))
        print("FAIL: a kind of drawn file never ran")
    print(f"seed {seed}: {len(cases)} cases, {len(failures)} failure(s)")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
