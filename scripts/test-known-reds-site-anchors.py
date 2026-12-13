#!/usr/bin/env python3
"""A dropped site anchor makes scripts/known-reds-site-anchors.py fail, for the undo row and for drawn rows.

Run: `python3 scripts/test-known-reds-site-anchors.py` (CASES=<n> draws n rows besides the undo row, default 3;
SEED=<s> replays a draw). Assures what the loop's own PASS cannot: that it is not vacuous. Each row is checked
with its anchor present (the loop passes) and with that anchor removed from a copy of the registry (the loop fails).
Every row that shares its wording with an earlier anchored row is checked too: the classifier names the earlier row.
A stub classifier output pins the verdict on a moved panic: another row's cross-family match with exit 1 or another
row's hit passes; exit 0, or a hit on the row itself, fails.
"""
import importlib.util
import os
import random
import re
import shlex
import subprocess
import sys
import tempfile
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent
REPO = SCRIPTS.parent
spec = importlib.util.spec_from_file_location("anchors", SCRIPTS / "known-reds-site-anchors.py")
anchors = importlib.util.module_from_spec(spec)
spec.loader.exec_module(anchors)


def anchored_rows():
    rows = subprocess.run(["python3", str(SCRIPTS / "check-known-red-evidence.py"), "--rows", str(REPO / "docs/Testing/KeystoneKnownReds.md")],
                          check=True, capture_output=True, text=True).stdout
    return [f for f in (line.split("\x1f") for line in rows.splitlines()) if f[0] and f[2]]


def covered_keys():
    return [f[0] for f in anchored_rows() if f[0] not in anchors.EXEMPT]


def shared_wording_keys():
    """Covered rows whose wording an earlier anchored row already has."""
    first = {}
    for key, wording, *_ in anchored_rows():
        first.setdefault(wording, key)
    return [key for key, wording, *_ in anchored_rows() if first[wording] != key and key not in anchors.EXEMPT]


def loop(repo, key):
    r = subprocess.run(["python3", str(SCRIPTS / "known-reds-site-anchors.py"), "--repo", str(repo), "--anchored-in", str(REPO / "docs/Testing/KeystoneKnownReds.md"), "--only", key], capture_output=True, text=True)
    assert r.returncode in (0, 1), f"exit {r.returncode}:\n{r.stdout}{r.stderr}"
    return r.returncode, r.stdout


def tree_without_anchor(work, key):
    tree = work / key
    (tree / "docs/Testing").mkdir(parents=True)
    (tree / "scripts").symlink_to(SCRIPTS)
    (tree / "docs/Testing/known-red-evidence").symlink_to(REPO / "docs/Testing/known-red-evidence")
    registry = (REPO / "docs/Testing/KeystoneKnownReds.md").read_text()
    dropped, n = re.subn(rf"^(\| `{re.escape(key)}` \| known-red \| `[^`]*` \| )`[^`]*`( \|)", "\\1\u2014\\2", registry, flags=re.M)
    assert n == 1, f"{key}: want one known-red row with an anchor, found {n}"
    (tree / "docs/Testing/KeystoneKnownReds.md").write_text(dropped)
    return tree


STUB_KEY = "undo-prod-session-did-not-revert"
OTHER = "zz-other-row"
# (classifier output on the moved log, its exit, whether check_row passes)
STUB_CASES = [
    (f"[known-reds] FAIL: cross-family match: {OTHER} at {anchors.MOVED}", 1, True),
    (f"[known-reds] FAIL: cross-family match: {STUB_KEY} at {anchors.MOVED}", 1, True),
    (f"[known-red:{OTHER}] wording @ {anchors.MOVED}: x", 0, True),
    (f"[known-reds] FAIL: cross-family match: {OTHER} at {anchors.MOVED}", 0, False),
    (f"[known-reds] FAIL: cross-family match: {STUB_KEY} at {anchors.MOVED}", 0, False),
    (f"[known-red:{STUB_KEY}] wording @ {anchors.MOVED}: x\n[known-reds] FAIL: cross-family match: {OTHER} at {anchors.MOVED}", 1, False),
    (f"[known-red:{STUB_KEY}] wording @ {anchors.MOVED}: x", 0, False),
]


def tree_with_stub_classifier(work, n, out, code):
    """A tree whose classifier prints `out` and exits `code` for a moved log, and runs the real one otherwise."""
    tree = work / f"stub-{n}"
    (tree / "scripts").mkdir(parents=True)
    (tree / "docs/Testing").mkdir(parents=True)
    (tree / "docs/Testing/known-red-evidence").symlink_to(REPO / "docs/Testing/known-red-evidence")
    (tree / "stub-out.txt").write_text(out + "\n")
    stub = tree / "scripts/keystone-known-reds.sh"
    stub.write_text(f'#!/bin/sh\ngrep -q zz-moved-site "$1" || exec {shlex.quote(str(SCRIPTS / "keystone-known-reds.sh"))} "$@"\n'
                    f'cat {shlex.quote(str(tree / "stub-out.txt"))}\nexit {code}\n')
    stub.chmod(0o755)
    return tree


def main():
    seed = int(os.environ.get("SEED", random.randrange(1 << 30)))
    rng = random.Random(seed)
    keys = covered_keys()
    fixed = list(dict.fromkeys(["undo-prod-session-did-not-revert"] + shared_wording_keys()))
    drawn = fixed + rng.sample([k for k in keys if k not in fixed], int(os.environ.get("CASES", 3)))
    failed = 0
    with tempfile.TemporaryDirectory() as tmp:
        for n, (out, code, passes) in enumerate(STUB_CASES):
            problem = anchors.check_row(tree_with_stub_classifier(Path(tmp), n, out, code), STUB_KEY, anchors.MOVED)
            if (problem is None) != passes:
                failed += 1
                print(f"stub exit {code} {out!r}: want {'pass' if passes else 'fail'}, got {problem or 'pass'}")
            else:
                print(f"stub exit {code} {out.splitlines()[-1]!r}: {'passes' if passes else 'fails'}")
        for key in drawn:
            with_anchor, out = loop(REPO, key)
            if with_anchor != 0:
                failed += 1
                print(f"{key}: the loop fails with the anchor present:\n{out}")
            without, out = loop(tree_without_anchor(Path(tmp), key), key)
            if without != 1:
                failed += 1
                print(f"{key}: the loop passes with the anchor removed:\n{out}")
            else:
                print(f"{key}: red without its anchor, green with it")
    print(f"[site-anchors-mutants] {'FAIL' if failed else 'PASS'}: {failed} failing case(s), seed {seed}")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
