#!/usr/bin/python3
"""Every test script and every `--self-check` below scripts/ is run by a recipe of the justfile, or ELSEWHERE says what runs it.

Run: `scripts/test-every-test-has-a-recipe.py`.
A test script is a `test-*` or `test_*` file with the suffix .py or .sh; a self-check is a script that reads the argument
`--self-check`. A recipe runs one when a line of the justfile that is no comment names it.
No drawn cases: the input is the list of files, and each file is one case. EXAMPLES holds the ways to miss one.
"""
import re
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
READS_SELF_CHECK = re.compile(r"""==\s*\[?["']--self-check["']""")
KNOWN_REDS = "scripts/known-reds-property-checks.py"
# test -> (the file that runs it, a text of that file that does it, when it runs). A key that ends in `/` stands for the
# test files of that folder.
ELSEWHERE = {
    **{f"scripts/test-known-reds-{driver}.py": (KNOWN_REDS, f'"{driver}"', "in each run of the cargo-free check known-reds-property-checks")
       for driver in ("classifier", "green-callers", "late-child-result", "name-boundary", "site-anchors", "spliced-verdict",
                      "test-scope", "trailing-verdict-word", "unreached-kind", "unseen-verdict", "verdict-word-prefix")},
    "scripts/android/": ("scripts/test-android.sh", "pytest", "in each run of the cargo-free check android"),
    "scripts/check-regression-descriptions.sh --self-check":
        ("scripts/check-regression-descriptions.sh", "\nself_check()\n", "at the start of each run of the script, in the cargo-free checks"),
    "scripts/test-input-key.py": ("scripts/test-test-input-key.py", '"test-input-key.py"', "a tool and no test: its own test starts it"),
}
RUNNER = "scripts/test-every-test-has-a-recipe.py"
# (justfile, tests, ELSEWHERE, the problems)
EXAMPLES = [
    ("r:\n    ./scripts/test-a.py\n", ["scripts/test-a.py"], {}, []),
    ("# scripts/test-a.py\nr:\n    # ./scripts/test-a.py\n", ["scripts/test-a.py"], {}, ["scripts/test-a.py: no recipe runs it"]),
    ("r:\n    ./scripts/test-ab.py\n", ["scripts/test-b.py"], {}, ["scripts/test-b.py: no recipe runs it"]),
    ("r:\n    ./scripts/c.py\n", ["scripts/c.py --self-check"], {}, ["scripts/c.py --self-check: no recipe runs it"]),
    ("r:\n    with_self_check ./scripts/c.py x\n", ["scripts/c.py --self-check"], {}, []),
    ("r:\n    ./scripts/c.py --self-check\n", ["scripts/c.py --self-check"], {}, []),
    ("", ["scripts/test-a.py"], {"scripts/test-a.py": (RUNNER, "EXAMPLES", "always")}, []),
    ("", ["scripts/x/test_a.py", "scripts/x/test_b.py"], {"scripts/x/": (RUNNER, "EXAMPLES", "always")}, []),
    ("", ["scripts/x/y/test_a.py", "scripts/x/test_b.py"], {"scripts/x/": (RUNNER, "EXAMPLES", "always")}, ["scripts/x/y/test_a.py: no recipe runs it"]),
    ("", ["scripts/test-a.py"], {"scripts/x/": (RUNNER, "EXAMPLES", "always")},
     ["scripts/x/: ELSEWHERE names it, but it does not exist", "scripts/test-a.py: no recipe runs it"]),
    ("r:\n    ./scripts/test-a.py\n", ["scripts/test-a.py"], {"scripts/test-a.py": (RUNNER, "EXAMPLES", "always")},
     ["scripts/test-a.py: a recipe runs it, so ELSEWHERE must not name it"]),
    ("", [], {"scripts/test-a.py": (RUNNER, "EXAMPLES", "always")}, ["scripts/test-a.py: ELSEWHERE names it, but it does not exist"]),
    ("", ["scripts/test-a.py"], {"scripts/test-a.py": (RUNNER, "no such " + "text", "always")},
     ["scripts/test-a.py: scripts/test-every-test-has-a-recipe.py does not run it"]),
]


def tests():
    found = []
    for path in sorted((REPO / "scripts").rglob("*")):
        rel = str(path.relative_to(REPO))
        if path.suffix not in (".py", ".sh"):
            continue
        if re.match(r"test[-_]", path.name):
            found.append(rel)
        elif READS_SELF_CHECK.search(path.read_text()):
            found.append(f"{rel} --self-check")
    assert found, f"{REPO}/scripts holds no test"
    return found


def in_recipe(justfile, test):
    lines = [line for line in justfile.splitlines() if not line.lstrip().startswith("#")]
    script, _, self_check = test.partition(" ")
    named = re.compile(rf"(?<![\w-]){re.escape(script)}(?![\w-])")
    if self_check:
        named = re.compile(rf"with_self_check \./{re.escape(script)}(?![\w-])|{named.pattern} --self-check")
    return any(named.search(line) for line in lines)


def entry(test, elsewhere):
    folder = test.rpartition("/")[0] + "/"
    return test if test in elsewhere else folder if folder in elsewhere else None


def problems(justfile, found, elsewhere):
    bad = [f"{test}: ELSEWHERE names it, but it does not exist" for test in elsewhere if test not in {entry(t, elsewhere) for t in found}]
    for test in found:
        if in_recipe(justfile, test):
            if entry(test, elsewhere):
                bad.append(f"{test}: a recipe runs it, so ELSEWHERE must not name it")
        elif not (key := entry(test, elsewhere)):
            bad.append(f"{test}: no recipe runs it")
        elif elsewhere[key][1] not in (REPO / elsewhere[key][0]).read_text():
            bad.append(f"{test}: {elsewhere[key][0]} does not run it")
    return bad


def main():
    for justfile, found, elsewhere, want in EXAMPLES:
        got = problems(justfile, found, elsewhere)
        assert got == want, f"problems({justfile!r}, {found}, {elsewhere}) is {got}, want {want}"
    found = tests()
    bad = problems((REPO / "justfile").read_text(), found, ELSEWHERE)
    for problem in bad:
        print(f"FAIL: {problem}")
    print(f"test-every-test-has-a-recipe: {len(bad)} failure(s) in {len(found)} tests")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
