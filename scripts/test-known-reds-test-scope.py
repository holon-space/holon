#!/usr/bin/env python3
"""Property check of scripts/keystone-known-reds.sh: a known-red row that names tests covers its panic only in
those tests. A row names a test as a nextest unit `<binary id> <test name>`: in its `; tests` clause (Companions
cell), as a whole code span of its Signature or Evidence cell, or in the `Test | Registry key` table. A row that
names a module as such a unit covers the tests of it whose function names are code spans of the same two cells. A
panic of a row that names no test is known in every test. A row whose Signature pattern is a nextest status line of a
workspace test (`^FAIL: <unit>`) covers what that pattern matches, unless it has a `; tests` clause.

Each case draws rows and a failed run, and the classifier owes each panic, returned error or bare status line one of
three answers:
- `known-red:<key>`: in a nextest unit the row names, or in a libtest section on the thread of a test whose test
  name one of the row's units has;
- `known-text-other-test:<key>`: the row's wording and site, in any other test or where no test is proven (red);
- `novel`: no row's wording.
The fixed EXAMPLES run first, then CASES drawn cases.

Run: `python3 scripts/test-known-reds-test-scope.py` (CASES=<n>, SEED=<s>; CLASSIFIER=<script> names the classifier
under test).
"""
import os
import random
import re
import subprocess
import sys
import tempfile
from pathlib import Path

import known_reds_logs as logs

CLASSIFIER = Path(os.environ.get("CLASSIFIER", Path(__file__).resolve().parent / "keystone-known-reds.sh")).resolve()
REPO = CLASSIFIER.parent.parent
SITE = "crates/x.rs:1:1"
PLACES = ("tests", "signature", "evidence", "table")
# `s` is a module: a row that names it covers those of its tests whose function name it names too.
UNITS = [f"{b} {t}" for b in ("holon-a::main", "holon-b::main", "holon-a") for t in ("s::t1", "s::t2", "u::t3", "s::t1_more", "outer::s::t1", "s")]
FUNCTIONS = ("t1", "t2", "t3", "t1_more")
LABELS = ("FAIL", "SIGSEGV")
# Signature patterns that are the status line of a failed test: of one test, or of each test of a module.
STATUS = [f"{anchor}{label}: {test}" for anchor in ("^", "") for label in LABELS for test in ("holon-a::main s::t1$", "holon-a::main s::")]
TABLE_HEADER = "| Test | Registry key |\n| --- | --- |\n"


def status_of(named):
    return next((u for u, p in named.items() if p == "pattern"), None)


def row_line(r, named):
    """Registry row `r`; `named` maps each unit and each function it names to the place that names it, and the
    status line that is its pattern to `pattern`."""
    span = lambda place: " ".join(f"`{u}`" for u, p in named.items() if p == place)
    scope = [u for u, p in named.items() if p == "tests"]
    companions = f"—; tests `{', '.join(scope)}`" if scope else "—"
    pattern = status_of(named) or f"(^&#124;: Error: )scoped defect {r} [0-9]+$"
    return (f"| `scoped-row-{r}` | known-red | `{pattern}` | `^(crates/x\\.rs:[0-9]+:[0-9]+&#124;nextest)$` "
            f"| sig {span('signature')} | evidence {span('evidence')} | #0 | #0 | {companions} |\n")


def registry(rows):
    text = (REPO / "docs/Testing/KeystoneKnownReds.md").read_text()
    assert logs.REGISTRY_HEADER in text and TABLE_HEADER in text
    text = text.replace(logs.REGISTRY_HEADER, logs.REGISTRY_HEADER + "".join(row_line(r, n) for r, n in enumerate(rows)), 1)
    table = "".join(f"| `{u}` | `scoped-row-{r}` |\n" for r, n in enumerate(rows) for u, p in n.items() if p == "table")
    return text.replace(TABLE_HEADER, TABLE_HEADER + table, 1)


def message(panic, n):
    return f"scoped defect {panic} {n}" if panic is not None else f"unregistered defect {n}"


def render(tests):
    """A log of `tests`, each (unit, form, panics): `form` is `captured` (a nextest block), `libtest` (a libtest
    section, panics on the test's thread), `worker` (a libtest section, panics on a worker thread), `error` (a
    captured block, the test returns one error instead of a panic) or a status label (that status line alone); a
    panic is a row index or None for a novel one. Returns the text and each message in order."""
    msgs, nextest, libtest, n = [], [], [], 0
    for unit, form, panics in tests:
        path = unit.split()[-1]
        thread = "tokio-rt-worker" if form == "worker" else path
        body = []
        for p in panics:
            n += 1
            msgs.append(message(p, n) if form not in LABELS else f"{form}: {unit}")
            body.append(f"thread '{thread}' (1) panicked at {SITE}:\n{msgs[-1]}\n")
        if form == "error":
            body = [f"Error: {msgs[-1]}\n\n"]
        if form in LABELS:
            nextest.append(f"{form:>12} [   1.000s] ({len(nextest) + 1}/{{total}}) {unit}\n")
        elif form in ("captured", "error"):
            nextest.append(f"        FAIL [   1.000s] ({len(nextest) + 1}/{{total}}) {unit}\n  stderr ───\n\n"
                           + "".join("    " + b.replace("\n", "\n    ", 1) for b in body) + "\n")
        else:
            libtest.append(f"     Running tests/main.rs (target/debug/deps/x-0123)\n\nrunning 1 test\n{''.join(body)}"
                           f"test {path} ... FAILED\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s\n")
    text = "".join(libtest)
    if nextest:
        text += "".join(nextest).replace("{total}", str(len(nextest)))
        text += f"     Summary [   2.000s] {len(nextest)} tests run: 0 passed, {len(nextest)} failed, 0 skipped\n"
    return text, msgs


def names(named, path):
    """The units of `named` that name the test `path`: as a whole, or its module beside its function."""
    module, _, function = path.rpartition("::")
    units = [u.split() for u, p in named.items() if " " in u and p != "pattern"]
    return {b for b, p in units if p == path or (p == module and function in named)}


def covers(named, unit, form):
    """Whether the row `named` covers the test `unit` in a run of `form`."""
    if (status_of(named) or "").startswith("^") and "tests" not in named.values():
        return True
    binary, path = unit.split()
    return bool(not any(" " in u and p != "pattern" for u, p in named.items())
                or (form not in ("libtest", "worker") and binary in names(named, path))
                or (form == "libtest" and names(named, path)))


def owed(rows, tests):
    """The answer owed to each panic, in order."""
    out = []
    for unit, form, panics in tests:
        line = f"{form if form in LABELS else 'FAIL'}: {unit}" + (": Error: " if form == "error" else "")
        for p in panics:
            worded = [r for r, n in enumerate(rows)
                      if (re.search(status_of(n), line) and form in (*LABELS, "error") if status_of(n) else r == p and form not in LABELS)]
            known = [r for r in worded if covers(rows[r], unit, form)]
            out.append(f"known-red:scoped-row-{known[0]}" if known else f"known-text-other-test:scoped-row-{worded[0]}" if worded else "novel")
    return out


def classify(work, rows, text):
    tree = Path(tempfile.mkdtemp(dir=work))
    (tree / "docs/Testing").mkdir(parents=True)
    (tree / "scripts").symlink_to(CLASSIFIER.parent)
    (tree / "docs/Testing/known-red-evidence").symlink_to(REPO / "docs/Testing/known-red-evidence")
    (tree / "docs/Testing/KeystoneKnownReds.md").write_text(registry(rows))
    log = tree / "case.log"
    log.write_text(text)
    r = subprocess.run([str(tree / "scripts" / CLASSIFIER.name), str(log)], capture_output=True, text=True)
    return r.returncode, r.stdout + r.stderr


ENTRY = re.compile(r"^(?:PRIMARY: |  )\[([^\]]+)\] case\.log @ \S+: (.*)$", re.M)


def check(work, rows, tests):
    """The failures of one case: each panic's answer, the exit code and the closing line."""
    text, msgs = render(tests)
    want = owed(rows, tests)
    code, out = classify(work, rows, text)
    got = {re.sub(r"^FAIL: \S+ \S+: Error: ", "", msg): cls for cls, msg in ENTRY.findall(out)}
    failures = [f"panic {m!r}: answer {got.get(m)}, owed {w}" for m, w in zip(msgs, want) if got.get(m) != w]
    other = sum(w.startswith("known-text-other-test:") for w in want)
    red = other or "novel" in want
    if code != (1 if red else 0):
        failures.append(f"exit {code}, owed {1 if red else 0}")
    if other and not re.search(rf"^\[known-reds\] FAIL: {other} known-red text\(s\) in a test the row does not name", out, re.M):
        failures.append(f"no line `FAIL: {other} known-red text(s) in a test the row does not name`")
    if not red and not re.search(rf"^\[known-reds\] PASS-WITH-NOTE: {len(want)} known-red panic\(s\)", out, re.M):
        failures.append(f"no line `PASS-WITH-NOTE: {len(want)} known-red panic(s)`")
    return failures, out


def draw(rng):
    table_free = list(UNITS)
    rng.shuffle(table_free)
    rows = []
    for _ in range(rng.randint(1, 3)):
        named = {}
        for u in rng.sample(UNITS, rng.choice([0, 0, 1, 1, 2, 3])):
            place = rng.choice(PLACES)
            if place == "table":
                if u not in table_free:
                    continue
                table_free.remove(u)
            named[u] = place
        if rng.random() < 0.3:
            named[rng.choice(STATUS)] = "pattern"
        for f in rng.sample(FUNCTIONS, rng.choice([0, 1, 2])):
            named[f] = rng.choice(["signature", "evidence"])
        rows.append(named)
    tests = []
    for unit in rng.sample(UNITS, rng.randint(1, 4)):
        form = rng.choice(["captured", "captured", "libtest", "worker", "error", *LABELS])
        panics = [rng.choice([*range(len(rows)), None]) for _ in range(rng.randint(1, 3) if form in ("captured", "libtest", "worker") else 1)]
        tests.append((unit, form, panics))
    return rows, tests


NAMED, OTHER = "holon-a::main s::t1", "holon-a::main s::t2"
TUI = "holon-tui::tui_ui_pbt tui_ui_pbt"
TOUR = "holon-integration-tests::integration keystone_tour::keystone_tour"
MESH = "holon-integration-tests pbt::frontend_slice::structural_pbt::teeth::shadow_mesh_predicts_concurrent_primary_peer_merge"
EXAMPLES = [
    ("named test, panic in it", [{NAMED: "tests"}], [(NAMED, "captured", [0])]),
    ("named test, panic in another", [{NAMED: "tests"}], [(OTHER, "captured", [0])]),
    ("named and another test, same panic", [{NAMED: "tests"}], [(NAMED, "captured", [0]), (OTHER, "captured", [0])]),
    ("name that only starts with the named test", [{NAMED: "tests"}], [(NAMED + "_more", "captured", [0])]),
    ("name that only ends with the named test", [{NAMED: "tests"}], [("holon-a::main outer::s::t1", "captured", [0])]),
    ("named binary differs", [{NAMED: "tests"}], [("holon-b::main s::t1", "captured", [0])]),
    ("libtest section, the named test's thread", [{NAMED: "tests"}], [(NAMED, "libtest", [0])]),
    ("named module and function, panic in it", [{"holon-a::main s": "signature", "t1": "evidence"}], [(NAMED, "captured", [0]), (NAMED, "libtest", [0])]),
    ("named module and function, panic in another test of the module", [{"holon-a::main s": "signature", "t1": "signature"}], [(OTHER, "captured", [0])]),
    ("named module and function, panic in that function of another module", [{"holon-a::main s": "signature", "t3": "signature"}], [("holon-a::main u::t3", "captured", [0])]),
    ("named module without a function", [{"holon-a::main s": "signature"}], [(NAMED, "captured", [0])]),
    ("named function without a unit", [{"t1": "signature"}], [(OTHER, "captured", [0])]),
    ("libtest section, another test's thread", [{NAMED: "tests"}], [(OTHER, "libtest", [0])]),
    ("libtest section, a worker thread", [{NAMED: "tests"}], [(NAMED, "worker", [0])]),
    ("named test returns the error", [{NAMED: "signature"}], [(NAMED, "error", [0])]),
    ("named test, another returns the error", [{NAMED: "signature"}], [(OTHER, "error", [0])]),
    ("status line of the test that pattern and signature name", [{NAMED: "signature", "^FAIL: holon-a::main s::t1$": "pattern"}], [(NAMED, "FAIL", [0])]),
    ("status line of a module, a test that no cell names", [{NAMED: "signature", "^FAIL: holon-a::main s::": "pattern"}], [(OTHER, "FAIL", [0])]),
    ("status line of a module beside a tests clause", [{NAMED: "tests", "^FAIL: holon-a::main s::": "pattern"}], [(OTHER, "FAIL", [0])]),
    ("row without tests, panic in any test", [{}], [(OTHER, "captured", [0])]),
    ("row without tests, libtest worker thread", [{}], [(OTHER, "worker", [0])]),
    ("signature names the test, panic in another", [{NAMED: "signature"}], [(OTHER, "captured", [0])]),
    # #1834: the row's signature names `holon-tui::tui_ui_pbt tui_ui_pbt`; its text in keystone_tour is new.
    ("signature names tui_ui_pbt, panic in keystone_tour", [{TUI: "signature"}], [(TOUR, "captured", [0])]),
    ("signature names tui_ui_pbt, panic in shadow_mesh_predicts", [{TUI: "signature"}], [(MESH, "captured", [0])]),
    ("signature names tui_ui_pbt, panic in it", [{TUI: "signature"}], [(TUI, "captured", [0])]),
    ("evidence names the test, panic in it", [{NAMED: "evidence"}], [(NAMED, "captured", [0, 0])]),
    ("table names the test, panic in another", [{NAMED: "table"}], [(OTHER, "libtest", [0])]),
    ("known in one test, other test and novel beside it", [{NAMED: "signature"}, {}], [(NAMED, "captured", [0, None]), (OTHER, "captured", [0, 1])]),
]


def main():
    seed = int(os.environ.get("SEED", random.randrange(2**32)))
    cases = int(os.environ.get("CASES", "20"))
    rng = random.Random(seed)
    print(f"[test-scope] seed {seed}, {len(EXAMPLES)} examples and {cases} drawn cases")
    failed = 0
    with tempfile.TemporaryDirectory() as tmp:
        for name, rows, tests in EXAMPLES + [(f"drawn {i}", *draw(rng)) for i in range(cases)]:
            failures, out = check(Path(tmp), rows, tests)
            print(f"[test-scope] {'FAIL' if failures else 'ok  '} {name}")
            if failures:
                failed += 1
                print(f"  rows {rows}\n  tests {tests}\n  " + "\n  ".join(failures) + "\n" + out)
    print(f"[test-scope] {'FAIL' if failed else 'PASS'}: {failed} of {len(EXAMPLES) + cases} case(s), seed {seed}")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
