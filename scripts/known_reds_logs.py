#!/usr/bin/env python3
"""Test-run logs drawn from a model, and the verdict scripts/keystone-known-reds.sh owes each.

A model run is a list of tests, each with a final status and the panics its
threads print. `render` prints a run in one of four shapes:
- `libtest`: a cargo `Running` section, `thread 'n' (id) panicked at` heads,
  `test n ... ok` and `test n - should panic ... ok` verdicts;
- `captured`: nextest status lines, each test's output indented under its own;
- `serial`: nextest `--no-capture` behind its marker line, each test's output
  between its `START` and its status line;
- `parallel`: `--no-capture` without the marker, all `START`s first.
With `interleave` it adds what concurrent threads do to the text: foreign lines
between lines (some start or end with a verdict word, some are another run's
`test result:` line), a libtest panic head split before or after the thread
name or after its `' (`, text glued before or behind the name, the name on a
line of its own between `thread '` and `panicked at`, a panic location cut
before its `<line>:<col>:`, a libtest verdict pushed onto a later line or glued
to another thread's word, another thread's text in front of a verdict word
on its line, two heads opened on one line, another thread's line or panic head
between a head and its message, and a verdict line glued behind an open head's
name. libtest's main thread writes the `failures:` list and the
`test result:` line after every test has ended, so nothing interleaves there.
While it prints, it records for each panic the owner, thread name, location
and message the text still states, and whether the panic's own test passed;
`verdict` reads only that record.

`python3 scripts/known_reds_logs.py write-examples <dir>` writes each of
EXAMPLES to <dir>/<name>.log and prints `<name>\t<exit>\t<line regex>`.
"""
import random
import re
import subprocess
import sys
from collections import Counter
from dataclasses import dataclass, field
from pathlib import Path

INJECTED_SITE = "crates/holon-integration-tests/src/pbt/composed/boot_fault.rs:22:5"
INJECTED_MSG = "keystone boot fault: injected task panic"
# The panic of the `ref-diverge-content` row, at the site the row names.
KNOWN_SITE = "crates/holon-integration-tests/src/pbt/composed/harness.rs:1574:13"
KNOWN_MSG = r'reconciled composed sequence diverged from the oracle: [("inv-blocks-match-ref/org", "[inv-blocks-match-ref/org] fields diverge from reference\n  field deltas (1):\n    block:a: content: sut=\"x\" ref=\"y\"\n")]'
# The panic of COLLATERAL_ROW, and the panics its collateral pairs name.
ROW_SITE = "crates/holon-loro/tests/compacted_peer_receives_concurrent_edits.rs:789:5"
ROW_MSG = 'generated (shrunk): Test failed: after Restart { peer: 0 }: ["peer 0 trimmed below VersionVector({1000: 2}), which peer 1 at VersionVector({1000: 1}) lacks"]'
LORO = "/Users/u/.cargo/git/checkouts/loro-e88d0f38e94f7134/d302b15/crates/loro-internal/src"
COLLATERAL = [(f"{LORO}/oplog/pending_changes.rs:338:62", "called `Result::unwrap()` on an `Err` value: ()"),
              (f"{LORO}/sync.rs:34:31", "poisoned LoroMutex")]

PASS_LABELS = ["PASS", "LEAK", "TMPASS", "TIMEOUT-PASS", "SLOW + LEAK", "SLOW+TMPASS"]
# Each failing nextest label, short or long, with the long label the classifier prints.
FAIL_LABELS = {
    "FAIL": "FAIL", "FAIL + LEAK": "FAIL + LEAK", "FL+LK": "FAIL + LEAK",
    "LKFAIL": "LEAK-FAIL", "LEAK-FAIL": "LEAK-FAIL", "TMT": "TIMEOUT", "TIMEOUT": "TIMEOUT",
    "XFAIL": "XFAIL", "ABORT": "ABORT", "SIG 9": "ABORT SIG 9", "ABORT SIG 6": "ABORT SIG 6",
    "SEGV": "SIGSEGV", "SIGSEGV": "SIGSEGV", "SIGABRT": "SIGABRT",
}
# Labels whose test ran its body to a libtest verdict: `ok`, or `FAILED` for these.
BODY_FAILED = {"FAIL", "FAIL + LEAK", "FL+LK"}
BODY_OK = set(PASS_LABELS) | {"LKFAIL", "LEAK-FAIL"}
SERIAL_MARKER = "warning: ignoring --test-threads because --no-capture is specified"
# The labels of a signal-6 abort; with the aborted test's own watchdog line the classifier labels it WATCHDOG.
SIGNAL_6 = {"SIGABRT", "ABORT SIG 6"}
NOT_ARMED = "not armed"
FOREIGN = [
    "Applying transition 4/4: ()",
    "",
    "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace",
    "[wide-e2e wiring] drawn: storage={Loro, Org}",
    "  left: Object {}",
    "Applying transition 1486:5:",
    "[sync] retry 3",
]
# Foreign lines that never end the way a cut location ends.
BETWEEN = [line for line in FOREIGN if not re.search(r"[0-9]:$", line)]
# Text another thread prints right after `thread '` or right before the name.
SPLIT_AFTER_QUOTE = ["", "()"]
# The classifier strips `"`, `(`, `[` and `=` glued before a closed name, and keeps `x`.
SPLIT_BEFORE_NAME = ["", "Applying transition 1/4: ", ": ", '"', 'case "', "(", "[", "=", "x"]
# Text glued before an open head's name; a trailing name character hides the name.
OPEN_LEAD = ["", "()", ": ()", "Applying transition 1"]
# A verdict word another thread glues behind an open head's name.
GLUED_WORD = ["", "ok", "FAILED"]
# Text before a name that stands on a line of its own, `<text><name>' (<id>`.
NAME_LINE_LEAD = ["", "Applying transition 1/", ": ", "step"]
# Text another thread prints right before the rest of a cut location.
LOC_LEAD = ["", "()", "Applying transition 1"]
NAME_CHAR = re.compile(r"[A-Za-z0-9_:-]")
# Text another thread prints between `... ` and the verdict word.
SPLIT_BEFORE_VERDICT = ["6: ", "Applying transition 5/6: ", "[inv-sql-budget] not judged "]
# Another thread's text that ends or starts with a verdict word.
VERDICT_ENDED = ["[sync] peer handshake: ok", "status=ok", "[inv-sql-budget] check FAILED", "health FAILED", "health: ignored"]
VERDICT_LED = ["okay, retrying the handshake", "ok: ()", "ok", "FAILED to bind 127.0.0.1:0, retrying", "FAILED", "ignored"]
# A child run's result line that a test prints.
CHILD_RESULT = "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s"
FOREIGN_RESULT = [CHILD_RESULT, "[child] " + CHILD_RESULT]
WORKER = "tokio-runtime-worker"
# The message the classifier states for a panic whose head no message line follows.
NO_MESSAGE = "(no message line: another panic head follows)"
# Another thread's line that lands between a head and its message.
LINE_AFTER_HEAD = [line for line in FOREIGN if line]


@dataclass
class Panic:
    kind: str  # novel | known | injected | row (a row with collateral pairs) | collateral (a pair of that row)
    thread: str
    site: str
    msg: str


@dataclass
class Test:
    name: str
    status: str  # a nextest label, or libtest `ok` / `FAILED`
    should_panic: bool
    panics: list
    # The test a `HANG WATCHDOG: <test> exceeded <N> s` line of its output names, NOT_ARMED for the line of an
    # unarmed process, or "" for no watchdog line.
    watchdog: str = ""
    # Other output of the test between its panics and its watchdog line.
    before_watchdog: list = field(default_factory=list)


@dataclass
class Run:
    shape: str  # libtest | captured | serial | parallel
    binary: str
    tests: list
    # A serial run killed in its last test, after that test's panics.
    cut: bool = False


@dataclass
class Rendered:
    lines: list = field(default_factory=list)
    # (scope, thread name as the text states it, Panic); scope is ("section", run) or ("inst", run, unit).
    panics: list = field(default_factory=list)
    # Indexes into `panics` whose stated thread name is their own test's, in a
    # libtest run that completed with that test passing.
    by_name: set = field(default_factory=set)
    # (("inst", run, unit), label) of each nextest status line.
    statuses: list = field(default_factory=list)
    # Indexes into `panics` whose owner the text proves (a captured block, a
    # serial run's START to status) and whose status in that run passes.
    in_passing: set = field(default_factory=set)
    # Indexes into `panics` whose owner the text proves, whatever its status.
    proven: set = field(default_factory=set)
    failed: bool = False
    # Panics whose stated message is not their own, as drawn.
    restated: list = field(default_factory=list)
    # How often each split of DRAWN was drawn.
    drawn: Counter = field(default_factory=Counter)
    # (scope, the test it names, or NOT_ARMED) of each watchdog line.
    watchdogs: list = field(default_factory=list)

    @property
    def text(self):
        return "\n".join(self.lines) + "\n"


@dataclass
class Verdict:
    exit: int
    novel: int
    matched: int
    listed: Counter  # the NOVEL signature lines with their counts
    note: int  # panics inside passing tests
    dropped: set = field(default_factory=set)  # the tests the NOTE line names
    sites: Counter = field(default_factory=Counter)  # the location of each printed signature


def word(rng, used):
    while True:
        w = "".join(rng.choice("abcdefghijklmnopqrstuvwxyz") for _ in range(rng.randint(4, 8)))
        if w not in used:
            used.add(w)
            return w


def draw_panic(rng, used, thread):
    kind = rng.choices(["novel", "known", "injected", "row", "collateral"], [5, 3, 2, 2, 3])[0]
    if kind == "known":
        return Panic(kind, thread, KNOWN_SITE, KNOWN_MSG)
    if kind == "row":
        return Panic(kind, thread, ROW_SITE, ROW_MSG)
    if kind == "collateral":
        return Panic(kind, thread, *rng.choice(COLLATERAL))
    if kind == "injected":
        return Panic(kind, thread, INJECTED_SITE, INJECTED_MSG)
    site = f"crates/{word(rng, used)}/tests/{word(rng, used)}.rs:{rng.randint(1, 900)}:{rng.randint(1, 40)}"
    return Panic(kind, thread, site, "novel defect " + " ".join(word(rng, used) for _ in range(3)))


def foreign_thread(rng, name):
    """A thread that is not test `name`: the runtime's worker, or a thread whose name holds `name` before or behind a
    name character that no verdict word starts with."""
    sep = rng.choice("_-0123456789")
    return rng.choice([WORKER, f"{name}{sep}w", f"w{sep}{name}"])


def draw_shrink(rng, used, name):
    """The panics of a test that timed out while proptest shrank one failure: the same panic again and again, and
    sometimes a second row's, a novel one or the row's collateral beside them."""
    first = draw_panic(rng, used, name)
    while first.kind not in ("known", "row"):
        first = draw_panic(rng, used, name)
    panics = [Panic(first.kind, name, first.site, first.msg) for _ in range(rng.randint(1, 4))]
    if rng.random() < 0.3:
        other = Panic("row" if first.kind == "known" else "known", name, *((ROW_SITE, ROW_MSG) if first.kind == "known" else (KNOWN_SITE, KNOWN_MSG)))
        panics.insert(rng.randrange(len(panics) + 1), other)
    if rng.random() < 0.2:
        panics.insert(rng.randrange(len(panics) + 1), draw_panic(rng, used, name) if rng.random() < 0.5 else Panic("novel", name, f"crates/{word(rng, used)}/tests/{word(rng, used)}.rs:1:1", "novel defect " + word(rng, used)))
    if first.kind == "row" and rng.random() < 0.5:
        panics.insert(rng.randrange(len(panics) + 1), Panic("collateral", rng.choice([name, WORKER]), *rng.choice(COLLATERAL)))
    return panics


def draw_test(rng, used, shape, name=None):
    name = name or f"{word(rng, used)}::case_{word(rng, used)}"
    should_panic = rng.random() < 0.5
    if shape == "libtest":
        status = rng.choice(["ok", "ok", "FAILED"])
        passing = status == "ok"
    else:
        status = rng.choice(PASS_LABELS * 2 + list(FAIL_LABELS))
        passing = status in BODY_OK
    panics = []
    if should_panic and passing:
        panics.append(draw_panic(rng, used, name))
    for _ in range(rng.choice([0, 0, 1, 2]) if not panics else rng.choice([0, 0, 0, 1])):
        panics.append(draw_panic(rng, used, name if rng.random() < 0.85 else foreign_thread(rng, name)))
    # A row's root cause sets off the panics its collateral pairs name, on its own thread or a worker.
    if any(p.kind == "row" for p in panics) and rng.random() < 0.6:
        for _ in range(rng.choice([1, 2])):
            panics.insert(rng.randrange(len(panics) + 1), Panic("collateral", rng.choice([name, WORKER]), *rng.choice(COLLATERAL)))
    if status in ("TMT", "TIMEOUT") and rng.random() < 0.7:
        panics = draw_shrink(rng, used, name)
    watchdog, before = "", []
    if shape != "libtest" and rng.random() < 0.35:
        watchdog = rng.choice([name, name, name, f"{name}_2", name.split("::")[0], NOT_ARMED])
        before = rng.choice([[], [], ["[sync] retry 3"], ["Applying transition 4/4: ()", ""]])
        if watchdog != NOT_ARMED and rng.random() < 0.6:
            status = rng.choice(["SIGABRT", "ABORT SIG 6"])
    # shortcut: a libtest test fails here only by a novel panic of its own; a failure
    # without one reads as "no signature", which a printed known red masks. Draw it once the classifier attributes libtest failures.
    if status == "FAILED" and not any(p.kind == "novel" and p.thread == name for p in panics):
        panics.append(Panic("novel", name, f"crates/{word(rng, used)}/tests/{word(rng, used)}.rs:1:1", "novel defect " + word(rng, used)))
    return Test(name, status, should_panic, panics, watchdog, before)


def draw(rng):
    """One log's runs: one or two runs of one to five tests.

    A run after a run of the same runner may rerun tests of it, as a rerun, a
    second recipe or a second shard in the same log does.
    """
    used = set()
    runs = []
    for _ in range(rng.choice([1, 2])):
        shape = rng.choice(["libtest", "captured", "serial", "parallel"])
        binary = f"holon-{word(rng, used)}::{word(rng, used)}"
        earlier = []
        again = runs and rng.random() < 0.5
        if again and runs[-1].shape == "libtest":
            shape = "libtest"
        # Same-runner runs of one binary: a rerun, or a shard of a sharded recipe.
        if again and (runs[-1].shape == "libtest") == (shape == "libtest"):
            binary = runs[-1].binary
            earlier = [t.name for t in runs[-1].tests]
        tests = []
        for _ in range(rng.randint(1, 5)):
            again = [n for n in earlier if n not in {t.name for t in tests}]
            tests.append(draw_test(rng, used, shape, rng.choice(again) if again and rng.random() < 0.6 else None))
        # A name that is another's with a verdict word glued behind it; libtest names are unique within a run.
        glued = tests[0].name + rng.choice(GLUED_WORD[1:])
        if shape == "libtest" and len(tests) > 1 and rng.random() < 0.7 and glued not in {t.name for t in tests}:
            tests[1] = draw_test(rng, used, shape, glued)
            for t in tests[:2]:
                t.panics.append(draw_panic(rng, used, t.name))
        for t in tests:
            others = [o.name for o in tests if o is not t]
            if t.watchdog not in ("", NOT_ARMED, t.name) and others and rng.random() < 0.5:
                t.watchdog = rng.choice(others)
        runs.append(Run(shape, binary, tests))
    # Only a run with a later one may be cut: a log that ends cut off states no
    # outcome, which the classifier reports as no verdict (exit 3).
    if len(runs) == 2 and runs[0].shape == "serial" and runs[0].tests[-1].panics:
        runs[0].cut = rng.random() < 0.7
    if rng.random() < CUT_OFF_SHARE:
        runs = draw_cut_off(rng, used)
    return runs


CUT_OFF_SHARE = 0.15


def draw_cut_off(rng, used):
    """A serial run cut off inside its last test, which printed collateral with or without its row's panic, then a later run with panics."""
    tests = [draw_test(rng, used, "serial") for _ in range(rng.randint(0, 2))]
    last = draw_test(rng, used, "serial")
    last.panics = [Panic("collateral", rng.choice([last.name, WORKER]), *rng.choice(COLLATERAL)) for _ in range(rng.choice([1, 2]))]
    if rng.random() < 0.5:
        last.panics.insert(0, Panic("row", last.name, ROW_SITE, ROW_MSG))
    first = Run("serial", f"holon-{word(rng, used)}::{word(rng, used)}", tests + [last], cut=True)
    shape = rng.choice(["libtest", "captured", "parallel", "serial"])
    later = [draw_test(rng, used, shape) for _ in range(rng.randint(1, 3))]
    if not any(t.panics for t in later):
        later[0].panics.append(Panic("novel", later[0].name, f"crates/{word(rng, used)}/tests/{word(rng, used)}.rs:1:1", "novel defect " + word(rng, used)))
    return [first, Run(shape, f"holon-{word(rng, used)}::{word(rng, used)}", later)]


def verdict_line(t, verdict):
    return f"test {t.name}{' - should panic' if t.should_panic else ''} ... {verdict}"


def spliced_verdict(rng, status, interleave, tails=("",)):
    """A verdict word as libtest writes it, with another thread's text either
    after it, or (with `interleave`) in front of it on the same line."""
    tail = rng.choice(tails)
    if interleave and not tail and rng.random() < 0.3:
        return rng.choice(SPLIT_BEFORE_VERDICT) + status
    return status + tail


def foreign(rng, out, indent=""):
    """Appends another thread's lines."""
    for _ in range(rng.choice([1, 1, 2])):
        line = rng.choice(FOREIGN + VERDICT_ENDED + VERDICT_LED + FOREIGN_RESULT)
        out.lines.append(indent + line if line else "")


def add_panic(out, scope, stated, p, owner, passed, as_stated=None):
    """Records panic `p` of test `owner` under the thread name, and as the panic `as_stated`, the text states."""
    as_stated = as_stated or p
    if as_stated.msg != p.msg:
        out.restated.append(p)
    if stated and stated == owner and passed:
        out.by_name.add(len(out.panics))
    out.panics.append((scope, stated, as_stated))


DRAWN = [
    "a location cut after its file and colon", "a location cut inside its line number", "a location cut after its line number",
    "a location cut before its closing colon", "a location cut right after its file", "a location cut with a verdict line before its rest",
    "a location with text glued behind it",
    "a verdict word glued behind an open head's name", "a name on a line of its own", "two test names that end an open head",
    "punctuation glued before a closed name", "two heads opened on one line", "a chunk between a head and its message",
    "a panic head right after a head", "a verdict line glued behind an open head", "a head opened after two heads were open",
    "a split head of a thread whose name starts with a test's name", "a split head of a thread whose name ends with a test's name",
    "a signal-6 abort with its own watchdog line", "a signal-6 abort whose watchdog line names another test",
    "a signal-6 abort without a watchdog line", "a signal-6 abort with a not-armed watchdog line", "a watchdog line in a test that passed",
    "other output between a test's panics and its watchdog line",
]


def closed_name(text):
    """The name the classifier reads from `<text>' (<id>) panicked at`."""
    return text.split(" ")[-1].lstrip('"([=')


def head_starts(line):
    return "thread '" in line or "panicked at " in line


def recovered(text, names, out):
    """The one name of `names` that ends `text` behind a character no name holds, or that starts `text` followed by
    a character no name holds or by another test's `test ` line, either way optionally followed by a glued verdict
    word; "" when none or several."""
    found = {n for n in names for w in GLUED_WORD
             if text.endswith(n + w) and (len(text) == len(n + w) or not NAME_CHAR.match(text[-len(n + w) - 1]))}
    found |= {n for n in names for w in GLUED_WORD if text.startswith(n + w) and (
        len(text) == len(n + w) or not NAME_CHAR.match(text[len(n + w)]) or text[len(n + w):].startswith("test "))}
    out.drawn["two test names that end an open head"] += len(found) > 1
    return found.pop() if len(found) == 1 else ""


def restated(p, site, msg):
    """Panic `p` as a text that states `site` and `msg` reads."""
    kind = "novel" if msg != p.msg or (p.kind == "injected" and site != p.site) else p.kind
    return Panic(kind, p.thread, site, msg)


def located(rng, out, cut, before, p):
    """The lines of panic `p` from its head text `before` through its message, the panic they state, and the index
    of the line the classifier reads as its message.

    With `cut` another thread's text may cut the location before its last colon;
    the classifier completes it from the first later line that ends in the rest.
    A location with text glued behind it, or whose rest follows a verdict line,
    it keeps as written, with the next line as message.
    """
    # shortcut: a row's or a collateral pair's site ERE is anchored, so a cut would restate these as cross-family
    # or novel; the other kinds cover cut locations.
    if not cut or p.kind in ("row", "collateral") or rng.random() < 0.6:
        return [f"{before}panicked at {p.site}:", p.msg], p, 1
    where = rng.choice(DRAWN[:7])
    out.drawn[where] += 1
    path, line, col = p.site.rsplit(":", 2)
    if where == DRAWN[6]:
        glued = f"{p.site}:" + rng.choice(["()", "ok"])
        # A later line that ends like a location tail does not complete a location that is not cut.
        return [f"{before}panicked at {glued}", p.msg, *rng.choice([[], ["   at src/peer.rs:12:3:"]])], restated(p, glued, p.msg), 1
    head = [f"{path}:", f"{path}:{line[:-1]}" if len(line) > 1 else f"{path}:", f"{path}:{line}:", p.site, path, f"{path}:"][DRAWN.index(where)]
    tail = rng.choice(LOC_LEAD) + f"{p.site}:"[len(head):]
    first = f"{before}panicked at {head}"
    if where == DRAWN[5]:
        bound = rng.choice(FOREIGN_RESULT)
        return [first, bound, tail, p.msg], restated(p, path, bound), 1
    between = [rng.choice(BETWEEN) for _ in range(rng.choice([0, 0, 1, 2]))]
    return [first, *between, tail, p.msg], restated(p, (head + re.search(r"[0-9:]*$", tail).group())[:-1], p.msg), 2 + len(between)


def result_lines(passed, failing, indent=""):
    """libtest's closing lines: the `failures:` list and the `test result:` line."""
    lines = ["failures:", *(f"    {n}" for n in failing), ""] if failing else []
    lines.append(f"test result: {'FAILED' if failing else 'ok'}. {passed} passed; {len(failing)} failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s")
    return [indent + line if line else "" for line in lines]


def render_libtest(run, index, rng, interleave, out):
    scope = ("section", index)
    names = [t.name for t in run.tests]
    out.lines += [f"     Running tests/main.rs (target/debug/deps/{run.binary.replace('::', '-')})", "", f"running {len(run.tests)} tests"]
    queues = []
    for t in run.tests:
        chunks = []
        # The verdict word that, glued behind this name, spells another test's.
        twin = next((w for w in GLUED_WORD[1:] if t.name + w in names), "")
        for p in t.panics:
            split = rng.choice(["whole", "after", "before", "paren", "chain"] + ["twin"] * 2 * bool(twin)) if interleave else "whole"
            if split == "twin":
                chunks += [("head-after", p, rng.choice(OPEN_LEAD), twin), ("cont-after", p, t)]
            elif split == "whole":
                chunks.append(("whole", p, t))
            elif split == "after":
                chunks += [("head-after", p, rng.choice(OPEN_LEAD), rng.choice(GLUED_WORD)), ("cont-after", p, t)]
            elif split == "before":
                chunks += [("head-before", rng.choice(SPLIT_AFTER_QUOTE)), ("cont-before", p, t, rng.choice(SPLIT_BEFORE_NAME))]
            elif split == "paren":
                chunks += [("head-paren", p, rng.choice(FOREIGN)), ("cont-paren", p, t, rng.choice(SPLIT_BEFORE_NAME))]
            else:
                chunks += [("head-chain", rng.choice(SPLIT_AFTER_QUOTE)), ("cont-chain", p, t, rng.choice(NAME_LINE_LEAD))]
        if interleave and rng.random() < 0.3:
            chunks += [("verdict-head", t), ("verdict-tail", t)]
        else:
            chunks.append(("verdict", t))
        queues.append(chunks)
    open_heads = 0
    # The text of the one open head, when it opened while none was open; "" once another head was open beside it.
    head_text = ""
    two_open = False
    tid = 100

    def held(p):
        """Counts a split head of a thread that only holds a test's name: no prefix or suffix rule may name it."""
        if open_heads == 1 and p.thread not in names:
            out.drawn["a split head of a thread whose name starts with a test's name"] += any(p.thread.startswith(n) for n in names)
            out.drawn["a split head of a thread whose name ends with a test's name"] += any(p.thread.endswith(n) for n in names)

    def step(chunk, own):
        """Prints `chunk` of queue `own`; `own` is None for a chunk printed between a head and its message."""
        nonlocal open_heads, head_text, two_open, tid
        tid += 1
        if chunk[0] in ("head-after", "head-paren", "head-before", "head-chain"):
            if chunk[0] == "head-after":
                text = chunk[2] + chunk[1].thread + chunk[3]
                out.drawn["a verdict word glued behind an open head's name"] += bool(chunk[3])
            else:
                text = chunk[1].thread if chunk[0] == "head-paren" else chunk[1]
            line = f"thread '{text}" + (f"' ({chunk[2]}" if chunk[0] == "head-paren" else "")
            # Another thread's head can open on the line of a head still open.
            if open_heads and out.lines[-1].startswith("thread '") and "panicked at" not in out.lines[-1] and rng.random() < 0.5:
                out.drawn["two heads opened on one line"] += 1
                out.lines[-1] += line
            else:
                out.lines.append(line)
            if not open_heads:
                out.drawn["a head opened after two heads were open"] += two_open
                head_text = text
            open_heads += 1
            two_open |= open_heads > 1
            verdicts = [q for q in queues if q and q is not own and q[0][0] == "verdict"]
            if interleave and own is not None and verdicts and rng.random() < 0.8:
                q = rng.choice(verdicts)
                step(q.pop(0), q)
            return
        if chunk[0] == "verdict-head":
            out.lines.append(rng.choice(["", "Applying transition 4/4: "]) + verdict_line(chunk[1], rng.choice(["", "()", *VERDICT_ENDED, *VERDICT_LED])))
        elif chunk[0] == "verdict-tail":
            # The real word on a later line: alone, before other text, glued
            # behind another thread's word, or behind a child run's result line.
            word = chunk[1].status
            out.lines += rng.choice([[word], [word + ": ()"], [f"step{rng.randint(1, 9)}{word}"], [rng.choice(FOREIGN_RESULT), word]])
        elif chunk[0] == "verdict":
            line = verdict_line(chunk[1], spliced_verdict(rng, chunk[1].status, interleave))
            if interleave and open_heads == 1 and out.lines[-1] == f"thread '{head_text}" and rng.random() < 0.7:
                out.drawn["a verdict line glued behind an open head"] += 1
                out.lines[-1] += line
                head_text += line
            else:
                out.lines.append(line)
        else:
            p, t = chunk[1], chunk[2]
            if chunk[0] == "whole":
                before, stated = f"thread '{p.thread}' ({tid}) ", p.thread
            elif chunk[0] in ("cont-after", "cont-paren"):
                held(p)
                before = (chunk[3] if chunk[0] == "cont-paren" else "' (") + f"{tid}) "
                stated = recovered(head_text, names, out) if open_heads == 1 else ""
            elif chunk[0] == "cont-before":
                before, stated = chunk[3] + f"{p.thread}' ({tid}) ", closed_name(chunk[3] + p.thread)
                out.drawn["punctuation glued before a closed name"] += chunk[3] in ('"', 'case "', "(", "[", "=")
            else:
                out.drawn["a name on a line of its own"] += 1
                held(p)
                out.lines.append(f"{chunk[3]}{p.thread}' ({tid}" + rng.choice(["", ": ()"]))
                if interleave and rng.random() < 0.5:
                    foreign(rng, out)
                before = rng.choice(["", "Applying transition 1/4: ()"]) + ") "
                stated = recovered((chunk[3] + p.thread).split(" ")[-1], names, out) if open_heads == 1 else ""
            # A continued head closes one open head; the name of a head left open beside it is lost.
            if chunk[0] != "whole" and open_heads:
                open_heads -= 1
                if open_heads:
                    head_text = ""
            lines, as_stated, m = located(rng, out, interleave, before, p)
            if interleave and own is not None and lines[m] == p.msg and rng.random() < 0.4:
                out.lines += lines[:m]
                at = len(out.lines)
                others = [q for q in queues if q and q is not own]
                if others and rng.random() < 0.75:
                    step(rng.choice(others).pop(0), None)
                else:
                    out.lines.append(rng.choice(LINE_AFTER_HEAD))
                follows = out.lines[at]
                out.drawn["a panic head right after a head" if head_starts(follows) else "a chunk between a head and its message"] += 1
                as_stated = restated(p, as_stated.site, NO_MESSAGE if head_starts(follows) else follows.lstrip(" "))
                out.lines += lines[m:]
            else:
                out.lines += lines
            add_panic(out, scope, stated, p, t.name, t.status == "ok", as_stated)

    while any(queues):
        own = rng.choice([q for q in queues if q])
        step(own.pop(0), own)
        if interleave and rng.random() < 0.3:
            foreign(rng, out)
    failing = [t.name for t in run.tests if t.status == "FAILED"]
    out.failed |= bool(failing)
    out.lines += ["", *result_lines(len(run.tests) - len(failing), failing)]


def body(t, cut=False):
    """The libtest lines a nextest test prints: (line, or None for the lines of panic, panic or None, whether another thread may follow it)."""
    lines = [("", None, True), ("running 1 test", None, True)]
    lines += [(None, p, True) for p in t.panics]
    if t.watchdog:
        lines += [(line, None, True) for line in t.before_watchdog]
        lines.append((watchdog_line(t.watchdog), None, True))
        lines.append(("HANG WATCHDOG: no thread backtraces taken (std reads no other thread's stack)", None, True))
    if cut:
        pass
    elif t.status in BODY_OK:
        lines.append((verdict_line(t, "ok"), None, False))
        lines += [(line, None, False) for line in ["", *result_lines(1, [])]]
    elif t.status in BODY_FAILED:
        lines.append((verdict_line(t, "FAILED"), None, False))
        lines += [(line, None, False) for line in ["", *result_lines(0, [t.name])]]
    return lines


def watchdog_line(named):
    if named == NOT_ARMED:
        return "HANG WATCHDOG: not armed (not under nextest process-per-test)"
    return f"HANG WATCHDOG: {named} exceeded 105 s (elapsed 105 s); last harness step: none recorded"


def status_line(label, i, n, unit):
    return f"{label:>12} [   0.010s] ({i}/{n}) {unit}"


def render_body(t, scope, rng, interleave, out, indent="", cut=False, proven=False):
    """`proven`: the text proves `t` owns its panics, so each counts by `t`'s own status."""
    first = len(out.panics)
    for line, p, open_ in body(t, cut):
        # nextest captures a test's output whole: only --no-capture output interleaves.
        if p is not None:
            lines, as_stated, _ = located(rng, out, interleave and not indent, f"thread '{p.thread}' (7) ", p)
            out.lines += [indent + line if line else "" for line in lines]
            add_panic(out, scope, p.thread, p, t.name, not cut and t.status in BODY_OK, as_stated)
        else:
            out.lines.append(indent + line if line else "")
            if line == watchdog_line(t.watchdog):
                out.watchdogs.append((scope, t.watchdog))
        if interleave and not indent and open_ and rng.random() < 0.3:
            foreign(rng, out)
    if proven:
        out.proven.update(range(first, len(out.panics)))
    if proven and not cut and t.status in PASS_LABELS:
        out.in_passing.update(range(first, len(out.panics)))


def render_nextest(run, index, rng, interleave, out):
    n = len(run.tests)
    units = [f"{run.binary} {t.name}" for t in run.tests]
    if run.shape == "serial":
        out.lines.append(SERIAL_MARKER)
    out.lines.append(f"    Starting {n} tests across 1 binary")
    if run.shape == "parallel":
        for i, unit in enumerate(units, 1):
            out.lines.append(status_line("START", i, n, unit))
        # With every test started, the text names only the last START as owner.
        for t in run.tests:
            render_body(t, ("inst", index, units[-1]), rng, interleave, out)
    for i, (t, unit) in enumerate(zip(run.tests, units), 1):
        if run.shape == "serial":
            out.lines.append(status_line("START", i, n, unit))
            cut = run.cut and i == n
            render_body(t, ("inst", index, unit), rng, interleave, out, cut=cut, proven=True)
            if cut:
                return
        out.lines.append(status_line(t.status, i, n, unit))
        out.statuses.append((("inst", index, unit), t.status))
        if run.shape == "captured" and (t.panics or t.should_panic or t.watchdog):
            out.lines.append("  stderr ───")
            render_body(t, ("inst", index, unit), rng, interleave, out, indent="    ", proven=True)
    failing = [(i, t, unit) for i, (t, unit) in enumerate(zip(run.tests, units), 1) if t.status in FAIL_LABELS]
    out.lines.append(f"     Summary [   1.000s] {n} tests run: {n - len(failing)} passed, {len(failing)} failed, 0 skipped")
    for i, t, unit in failing:
        out.lines.append(status_line(t.status, i, n, unit))
    if failing:
        out.lines.append("error: test run failed")
        out.failed = True


def render(runs, rng, interleave):
    out = Rendered()
    for index, run in enumerate(runs):
        if run.shape == "libtest":
            render_libtest(run, index, rng, interleave, out)
        else:
            render_nextest(run, index, rng, interleave, out)
            for t in run.tests:
                out.drawn["a watchdog line in a test that passed"] += bool(t.watchdog) and t.status in PASS_LABELS
                out.drawn["other output between a test's panics and its watchdog line"] += bool(t.watchdog and t.before_watchdog)
    for inst, label in out.statuses:
        if FAIL_LABELS.get(label) not in SIGNAL_6:
            continue
        named = [n for scope, n in out.watchdogs if scope == inst]
        if own_watchdog(inst, out.watchdogs):
            out.drawn["a signal-6 abort with its own watchdog line"] += 1
        elif NOT_ARMED in named:
            out.drawn["a signal-6 abort with a not-armed watchdog line"] += 1
        elif named:
            out.drawn["a signal-6 abort whose watchdog line names another test"] += 1
        else:
            out.drawn["a signal-6 abort without a watchdog line"] += 1
    return out


def own_watchdog(inst, watchdogs):
    """Whether the output of `inst` has a watchdog line that names its own test."""
    return (inst, inst[2].split(" ", 1)[1]) in watchdogs


def timeout_row(inst, proven):
    """The row a timed-out test's panics are attributed to, or None.

    `proven` is (scope, panic, demoted) of every printed panic whose owner the text proves. The timeout is
    attributed when the panics of `inst` name exactly one row and no novel panic or undemoted collateral panic
    stands beside them; with no panic of its own the timeout stays novel.
    """
    own = [(p, d) for scope, p, d in proven if scope == inst and p.kind != "injected"]
    rows = {p.kind for p, _ in own if p.kind in ("known", "row")}
    clean = all(p.kind in ("known", "row") or p.kind == "collateral" and d for p, d in own)
    return rows.pop() if len(rows) == 1 and clean else None


def verdict(r):
    """The classifier's verdict on `r`, from the owners and names its text states.

    A panic is inside a passing test, and dropped into the note, when the text
    proves its owner and the owner passed in that run, or when the text states
    its thread name, that name is its own test's, and that test passed in a
    libtest run that completed. Every other panic is printed, except an
    injected one. A failing status is a signature
    unless its label is FAIL / FAIL + LEAK and its owner printed a panic or an
    injected one, or TIMEOUT and `timeout_row` attributes it. A signal-6 abort
    whose own output names its test in a watchdog line is labelled WATCHDOG.

    A collateral panic is collateral, not novel, only when the text proves its
    owner and that test instance printed a row panic and no novel one.
    """
    kept, dropped = [], set()
    for i, (scope, name, p) in enumerate(r.panics):
        if i in r.in_passing:
            dropped.add(scope[2])
        elif i in r.by_name:
            dropped.add(name)
        else:
            kept.append((scope, p, i in r.proven))
    clean = {scope for scope, p, proven in kept if proven and p.kind == "row"} - {
        scope for scope, p, _ in kept if p.kind == "novel"}
    demoted = [proven and scope in clean for scope, p, proven in kept]
    note = len(r.panics) - len(kept)
    listed = Counter(p.msg for (_, p, _), d in zip(kept, demoted) if p.kind == "novel" or p.kind == "collateral" and not d)
    matched = sum(p.kind in ("known", "row") for _, p, _ in kept)
    kept_flags = kept
    kept = [(scope, p) for scope, p, _ in kept]
    sites = Counter(p.site for _, p in kept if p.kind != "injected")
    owners = {scope for scope, _ in kept}
    for inst, label in r.statuses:
        long = FAIL_LABELS.get(label)
        if long == "TIMEOUT" and timeout_row(inst, [(scope, p, d) for (scope, p, proven), d in zip(kept_flags, demoted) if proven]):
            sites["nextest"] += 1
            continue
        if long in SIGNAL_6 and own_watchdog(inst, r.watchdogs):
            long = "WATCHDOG"
        if long and not (long in ("FAIL", "FAIL + LEAK") and inst in owners) and f"{long}: {inst[2]}" not in listed:
            listed[f"{long}: {inst[2]}"] = 1
            sites["nextest"] += 1
    novel = sum(listed.values())
    if novel + matched == 0 and r.failed:
        novel = 1  # "run failed but no panic signature was extracted"
    return Verdict(1 if novel else 0, novel, matched, listed, note, dropped, sites)


PLACEMENTS = [
    "a collateral panic beside its row's panic in a proven instance",
    "a collateral panic in a proven instance without its row's panic",
    "a collateral panic beside its row's panic and a novel panic",
    "a collateral panic beside its row's panic in an unproven scope",
]


def collateral_placements(r):
    """How many printed collateral panics of `r` stand in each of PLACEMENTS, which the scoping rule tells apart."""
    printed = [(scope, p, i in r.proven) for i, (scope, _, p) in enumerate(r.panics) if i not in r.in_passing and i not in r.by_name]
    rows = {scope for scope, p, _ in printed if p.kind == "row"}
    novel = {scope for scope, p, _ in printed if p.kind == "novel"}
    k = Counter(dict.fromkeys(PLACEMENTS, 0))
    for scope, p, proven in printed:
        if p.kind != "collateral":
            continue
        if not proven:
            k[PLACEMENTS[3]] += scope in rows
        elif scope not in rows:
            k[PLACEMENTS[1]] += 1
        else:
            k[PLACEMENTS[2] if scope in novel else PLACEMENTS[0]] += 1
    return k


TIMEOUT_CASES = [
    "a timed-out test whose proven panics name one row",
    "a timed-out test whose proven panics name two rows",
    "a timed-out test with a novel panic beside a row's",
    "a timed-out test without a proven panic",
]


def timeout_placements(r):
    """How often each of TIMEOUT_CASES stands in `r`, which the attribution rule tells apart."""
    k = Counter(dict.fromkeys(TIMEOUT_CASES, 0))
    for inst, label in r.statuses:
        if FAIL_LABELS.get(label) != "TIMEOUT":
            continue
        own = [p for i, (scope, _, p) in enumerate(r.panics) if scope == inst and i in r.proven and p.kind != "injected"]
        rows = {p.kind for p in own if p.kind in ("known", "row")}
        if not own:
            k[TIMEOUT_CASES[3]] += 1
        elif any(p.kind == "novel" for p in own) and rows:
            k[TIMEOUT_CASES[2]] += 1
        elif len(rows) == 2:
            k[TIMEOUT_CASES[1]] += 1
        elif len(rows) == 1:
            k[TIMEOUT_CASES[0]] += 1
    return k


NOTE = re.compile(r"^\[known-reds\] NOTE: (\d+) panic\(s\) inside passing tests \(ignored\): (.+)$", re.M)
ENTRY = re.compile(r"^(?:PRIMARY: |  )\[[^]]+\] \S+ @ (\S+?): ", re.M)
FINAL = re.compile(r"^\[known-reds\] (?:FAIL: (\d+) novel panic\(s\), (\d+) known-red|PASS-WITH-NOTE: (\d+) known-red|PASS: \d+ green run)", re.M)


def parse(stdout):
    """The Verdict that classifier output `stdout` states, with exit code left 0."""
    found = FINAL.findall(stdout)
    assert len(found) == 1, f"want one final verdict line, got {found}:\n{stdout}"
    novel, matched, note = found[0]
    listed = Counter()
    if "\nNOVEL signatures (distinct, with occurrence counts):\n" in stdout:
        section = stdout.split("\nNOVEL signatures (distinct, with occurrence counts):\n", 1)[1].split("\n\n", 1)[0]
        for line in section.splitlines():
            m = re.match(r"^ +(\d+) (.*)$", line)
            assert m, f"unreadable NOVEL line {line!r}"
            listed[m.group(2)] = int(m.group(1))
    notes = NOTE.findall(stdout)
    assert len(notes) <= 1, f"want at most one NOTE line, got {notes}"
    return Verdict(0, int(novel or 0), int(matched or note or 0), listed,
                   int(notes[0][0]) if notes else 0, set(notes[0][1].split(", ")) if notes else set(), Counter(ENTRY.findall(stdout)))


W123 = r'''     Running tests/main.rs (target/debug/build/holon-integration-tests/c316d237e1494d27/out/integration-c316d237e1494d27)

running 19 tests

thread 'hand_authored_regressions::empty_locks_are_refused' (1382932353) panicked at crates/holon-integration-tests/src/pbt/hand_authored.rs:176:9:
hand-authored regression "<inline>":1 case "n": `locks` is empty; a case locks one invariant at least
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

thread 'hand_authored_regressions::mistyped_initial_state_key_is_loud' (1382932358) panicked at crates/holon-integration-tests/src/pbt/hand_authored.rs:417:9:
hand-authored regression "<inline>":1: unknown top-level key "initail_state" — a mistyped key is SILENTLY DROPPED by serde, so this case would replay something other than what it names. Known keys: ["name", "description", "environment", "initial_state", "transitions", "locks", "also_check_after", "known_red"]
  line: {"name": "n", "transitions": [], "initail_state": {"wiring": {"storage_adapters": ["Turso"], "sync_adapters": [], "actors": []}}, "locks": ["inv-x"]}
thread 'hand_authored_regressions::nested_unknown_wiring_field_is_loud
Applying transition 4/4: ()
test hand_authored_regressions::replay_sweeps_around_the_last_transition_only ... ok
test hand_authored_regressions::recorded_env_flag_mismatch_is_reported ... ok
test hand_authored_regressions::replay_of_a_case_without_transitions_sweeps_once_after_boot ... ok
test hand_authored_regressions::replay_also_sweeps_around_each_named_transition ... ok
' (1382932359) panicked at crates/holon-integration-tests/src/pbt/hand_authored.rs:427:5:
assertion `left == right` failed: hand-authored regression "<inline>":1: `initial_state` does not round-trip — the authored JSON and the parsed value differ, so replaying this case would start from a DIFFERENT state than the run it pins
  left: Object {"wiring": Object {"storage_adapters": Array [String("Turso")], "sync_adapters": Array [], "actors": Array [], "peers": Array [String("x")]}}
 right: Object {"wiring": Object {"storage_adapters": Array [String("Turso")], "sync_adapters": Array [], "actors": Array []}}

thread 'hand_authored_regressions::also_check_after_the_last_transition_is_refused' (1382932350) panicked at crates/holon-integration-tests/src/pbt/hand_authored.rs:226:13:
hand-authored regression "<inline>":1 case "n": `also_check_after` names transition 4, out of range 1..3 (1-based; the last transition 4 is always checked)

test hand_authored_regressions::invalid_pinned_wiring_is_loud - should panic ... ok
test hand_authored_regressions::a_lock_skipped_at_every_checkpoint_is_refused - should panic ... ok
test hand_authored_regressions::also_check_after_the_last_transition_is_refused - should panic ... ok
test hand_authored_regressions::nested_unknown_wiring_field_is_loud - should panic ... ok
test hand_authored_regressions::unknown_initial_state_field_is_loud - should panic ... ok
test hand_authored_regressions::empty_locks_are_refused - should panic ... ok
test hand_authored_regressions::a_case_without_locks_is_refused_by_name - should panic ... ok
test hand_authored_regressions::mistyped_initial_state_key_is_loud - should panic ... ok
test hand_authored_regressions::malformed_also_check_after_is_refused - should panic ... ok
test result: ok. 19 passed; 0 failed; 0 ignored; 0 measured; 619 filtered out; finished in 630.01s
'''

GATE = r'''     Running tests/main.rs (target/debug/build/holon-integration-tests/ea3330c8b0dd9d83/out/integration-ea3330c8b0dd9d83)

running 19 tests

thread 'hand_authored_regressions::invalid_pinned_wiring_is_loud' (1713310698) panicked at crates/holon-integration-tests/src/pbt/hand_authored.rs:61:13:
<inline>: initial_state carries an INVALID wiring manifest Wiring { storage_adapters: {}, sync_adapters: {}, actors: {}, editor_leg: Dispatch }: wiring has no storage adapter (nothing to display/persist) — `init_state` only ever draws valid manifests, so this case could not have come from a real run
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

thread 'hand_authored_regressions::a_case_without_locks_is_refused_by_name' (1713310690) panicked at crates/holon-integration-tests/src/pbt/hand_authored.rs:168:13:
hand-authored regression "<inline>":1 case "no-locks" has no `locks` field: name the catalog invariant id(s) its bug breaks (docs/Testing/HandAuthoredRegressions.md)

thread 'hand_authored_regressions::also_check_after_the_last_transition_is_refused' (1713310693) panicked at crates/holon-integration-tests/src/pbt/hand_authored.rs:226:13:
hand-authored regression "<inline>":1 case "n": `also_check_after` names transition 4, out of range 1..3 (1-based; the last transition 4 is always checked)

thread 'hand_authored_regressions::malformed_also_check_after_is_refused' (1713310700) panicked at crates/holon-integration-tests/src/pbt/hand_authored.rs:222:17:
hand-authored regression "<inline>":1 case "n": `also_check_after` holds "2", not a transition number

thread 'test hand_authored_regressions::absent_initial_state_parses_as_none ... ok
test hand_authored_regressions::recorded_env_flag_mismatch_is_reported ... ok

Applying transition 1/4: hand_authored_regressions::mistyped_initial_state_key_is_loud' (1713310701) panicked at crates/holon-integration-tests/src/pbt/hand_authored.rs:417:9:
hand-authored regression "<inline>":1: unknown top-level key "initail_state" — a mistyped key is SILENTLY DROPPED by serde, so this case would replay something other than what it names. Known keys: ["name", "description", "environment", "initial_state", "transitions", "also_check_after", "locks", "known_red"]
  line: {"name": "n", "transitions": [], "initail_state": {"wiring": {"storage_adapters": ["Turso"], "sync_adapters": [], "actors": []}}}

thread 'hand_authored_regressions::a_lock_skipped_at_every_checkpoint_is_refused' (1713310691) panicked at crates/holon-integration-tests/src/pbt/hand_authored.rs:315:5:
locked invariant(s) ["inv-x"] were `Skipped` at every checkpoint: the case never reaches the state they judge, so it locks nothing (engaged: {"inv-no-errors"})
()

: 
thread '()
hand_authored_regressions::nested_unknown_wiring_field_is_loud' (1713310702) panicked at crates/holon-integration-tests/src/pbt/hand_authored.rs:427:5:
assertion `left == right` failed: hand-authored regression "<inline>":1: `initial_state` does not round-trip — the authored JSON and the parsed value differ, so replaying this case would start from a DIFFERENT state than the run it pins
  left: Object {"wiring": Object {"storage_adapters": Array [String("Turso")], "sync_adapters": Array [], "actors": Array [], "peers": Array [String("x")]}}
 right: Object {"wiring": Object {"storage_adapters": Array [String("Turso")], "sync_adapters": Array [], "actors": Array []}}
[hand-authored regression] running case "create-block-smoke" (1 transitions, Checkpoints({1}), Locks({"inv-blocks-match-ref/block_raw", "inv-live-children-match-ref"})test hand_authored_regressions::mistyped_initial_state_key_is_loud - should panic ... ok
)
test hand_authored_regressions::a_case_without_locks_is_refused_by_name - should panic ... ok
test hand_authored_regressions::unknown_initial_state_field_is_loud - should panic ... ok
test hand_authored_regressions::invalid_pinned_wiring_is_loud - should panic ... ok
test hand_authored_regressions::malformed_also_check_after_is_refused - should panic ... ok
test hand_authored_regressions::empty_locks_are_refused - should panic ... ok
test hand_authored_regressions::also_check_after_the_last_transition_is_refused - should panic ... ok
test hand_authored_regressions::nested_unknown_wiring_field_is_loud - should panic ... ok
test hand_authored_regressions::a_lock_skipped_at_every_checkpoint_is_refused - should panic ... ok
test result: ok. 19 passed; 0 failed; 0 ignored; 0 measured; 623 filtered out; finished in 484.18s
'''

SPLIT_HEAD = "thread 'hand_authored_regressions::nested_unknown_wiring_field_is_loud\n"
ALSO_CHECK = "thread 'hand_authored_regressions::also_check_after_the_last_transition_is_refused' (1382932350) panicked at"
ALSO_CHECK_OK = "test hand_authored_regressions::also_check_after_the_last_transition_is_refused - should panic ... ok\n"
KNOWN_FAILED = f"thread 'hand_authored_keystone_regressions' (3) panicked at {KNOWN_SITE}:\n{KNOWN_MSG}\ntest hand_authored_keystone_regressions ... FAILED\n"


def failures_list(names):
    return "\n".join(["", *result_lines(0, names)[:-1]]) + "\n"


def also_check_split(verdict):
    """A passing (or failing) should_panic test whose head splits after the name, beside a listed red."""
    text = W123.replace(ALSO_CHECK, "thread 'hand_authored_regressions::also_check_after_the_last_transition_is_refused\nApplying transition 4/4: ()\n' (1382932350) panicked at")
    text = text.replace(ALSO_CHECK_OK, ALSO_CHECK_OK.replace("... ok", f"... {verdict}"))
    failing = ["hand_authored_keystone_regressions"] + (["hand_authored_regressions::also_check_after_the_last_transition_is_refused"] if verdict == "FAILED" else [])
    return text.replace("test result: ok. 19 passed; 0 failed", KNOWN_FAILED + failures_list(failing) + f"test result: FAILED. {19 - len(failing)} passed; {len(failing)} failed")


HA = "crates/holon-integration-tests/src/pbt/hand_authored.rs"
SHARD_RUNNING = "     Running tests/main.rs (target/debug/build/holon-integration-tests/bf76ca5e48b900b1/out/integration-bf76ca5e48b900b1)"
# The `just hand-authored` step: libtest shards of one binary in one log. Shard 0
# runs the passing should_panic tests, one head spliced after its `' (`, beside
# a listed red; shard 1 passes the test that shard 0 fails.
HAND_AUTHORED_SHARDS = f"""== hand-authored shard 0 (exit 101): target/gate-logs/pbt-hand-authored-shard-0.log ==
{SHARD_RUNNING}

running 19 tests

thread 'hand_authored_regressions::invalid_pinned_wiring_is_loud' (1934971516) panicked at {HA}:61:13:
<inline>: initial_state carries an INVALID wiring manifest Wiring {{ storage_adapters: {{}}, sync_adapters: {{}}, actors: {{}}, editor_leg: Dispatch }}: wiring has no storage adapter
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

thread 'hand_authored_regressions::empty_locks_are_refused' (1934971514) panicked at {HA}:176:9:
hand-authored regression "<inline>":1 case "n": `locks` is empty; a case locks one invariant at least

thread 'hand_authored_regressions::mistyped_initial_state_key_is_loud' (test hand_authored_regressions::drawn_run_sweeps_after_boot_and_every_transition ... ok
1934971519
Applying transition 1test hand_authored_regressions::absent_initial_state_parses_as_none ... /4) panicked at {HA}:419:9:
hand-authored regression "<inline>":1: unknown top-level key "initail_state" — a mistyped key is SILENTLY DROPPED by serde
  line: {{"name": "n", "transitions": [], "initail_state": {{"wiring": {{"storage_adapters": ["Turso"], "sync_adapters": [], "actors": []}}}}}}
ok: ()

thread 'hand_authored_regressions::malformed_also_check_after_is_refused' (1934971518) panicked at {HA}:222:17:
hand-authored regression "<inline>":1 case "n": `also_check_after` holds "2", not a transition number


Applying transition 2/4: ()

Applying transition 3/4: ()
Applying transition 4/4: test hand_authored_regressions::recorded_env_flag_mismatch_is_reported ... ()
thread 'hand_authored_regressions::also_check_after_the_last_transition_is_refused' (1934971511) panicked at {HA}:226:13:
hand-authored regression "<inline>":1 case "n": `also_check_after` names transition 4, out of range 1..3 (1-based; the last transition 4 is always checked)
test hand_authored_regressions::replay_of_a_case_without_transitions_sweeps_once_after_boot ... 
thread 'hand_authored_regressions::nested_unknown_wiring_field_is_loud' (1934971520) panicked at {HA}:429:5:
assertion `left == right` failed: hand-authored regression "<inline>":1: `initial_state` does not round-trip
ok
test hand_authored_regressions::replay_also_sweeps_around_each_named_transition ... ok
test hand_authored_regressions::replay_sweeps_around_the_last_transition_only ... ok

thread 'hand_authored_regressions::a_case_without_locks_is_refused_by_name' (1934971508) panicked at {HA}:168:13:
hand-authored regression "<inline>":1 case "no-locks" has no `locks` field

thread 'hand_authored_regressions::a_lock_skipped_at_every_checkpoint_is_refused' (1934971509) panicked at {HA}:315:5:
locked invariant(s) ["inv-x"] were `Skipped` at every checkpoint: the case never reaches the state they judge, so it locks nothing

thread 'hand_authored_regressions::unknown_initial_state_field_is_loud' (1934971528) panicked at {HA}:411:9:
hand-authored regression "<inline>":1 failed to parse: unknown field `seed`, expected `wiring` at line 1 column 135
test hand_authored_regressions::empty_locks_are_refused - should panic ... ok
test hand_authored_regressions::a_case_without_locks_is_refused_by_name - should panic ... ok
test hand_authored_regressions::invalid_pinned_wiring_is_loud - should panic ... ok
test hand_authored_regressions::unknown_initial_state_field_is_loud - should panic ... ok
test hand_authored_regressions::judged_windows_start_swept_and_only_pre_sweeps_do_not ... ok
test hand_authored_regressions::nested_unknown_wiring_field_is_loud - should panic ... ok
test hand_authored_regressions::also_check_after_the_last_transition_is_refused - should panic ... ok
test hand_authored_regressions::mistyped_initial_state_key_is_loud - should panic ... ok
test hand_authored_regressions::malformed_also_check_after_is_refused - should panic ... ok
test hand_authored_regressions::a_lock_skipped_at_every_checkpoint_is_refused - should panic ... ok
test hand_authored_regressions::pinned_initial_state_round_trips_and_rebuilds_the_draw ... ok
thread 'hand_authored_regressions::hand_authored_keystone_regressions' (1934971515) panicked at {KNOWN_SITE}:
{KNOWN_MSG}
test hand_authored_regressions::hand_authored_keystone_regressions ... FAILED

failures:
    hand_authored_regressions::hand_authored_keystone_regressions

test result: FAILED. 18 passed; 1 failed; 0 ignored; 0 measured; 628 filtered out; finished in 218.20s

== hand-authored shard 1 (exit 0): target/gate-logs/pbt-hand-authored-shard-1.log ==
{SHARD_RUNNING}

running 1 test
test hand_authored_regressions::hand_authored_keystone_regressions ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 646 filtered out; finished in 214.25s
"""
# The card's evidence shard: one verdict behind another thread's text on its
# line (`... 6: ok`), then one pushed onto a later line.
SPLICED_VERDICTS = f"""{SHARD_RUNNING}

running 2 tests

thread 'hand_authored_regressions::also_check_after_the_last_transition_is_refused' (1934308419) panicked at {HA}:226:13:
hand-authored regression "<inline>":1 case "n": `also_check_after` names transition 4, out of range 1..3 (1-based; the last transition 4 is always checked)

thread 'hand_authored_regressions::a_lock_skipped_at_every_checkpoint_is_refused' (1934308417) panicked at {HA}:315:5:
locked invariant(s) ["inv-x"] were `Skipped` at every checkpoint: the case never reaches the state they judge, so it locks nothing

Applying transition 5/test hand_authored_regressions::also_check_after_the_last_transition_is_refused - should panic ... 6: ok
()
test hand_authored_regressions::a_lock_skipped_at_every_checkpoint_is_refused - should panic ... 2026-11-09T15:44:30.451795Z  WARN holon_profiles::type_registry: computed fields are outside the SQL-compilable subset
ok

test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 628 filtered out; finished in 206.82s
"""
# A passing test that catches the refusal it provokes, beside a listed red.
CAUGHT_IN_LIBTEST = f"""     Running tests/main.rs (target/debug/deps/integration-0000000000000001)

running 3 tests

thread 'refusals::empty_locks_are_refused' (2) panicked at {HA}:176:9:
hand-authored regression "<inline>":1 case "n": `locks` is empty; a case locks one invariant at least
test refusals::empty_locks_are_refused ... ok
thread 'refusals::empty_locks_are_refused_twice' (3) panicked at crates/y/tests/b.rs:12:5:
REAL PRODUCT BUG: the second refusal was never raised
test refusals::empty_locks_are_refused_twice ... FAILED
{KNOWN_FAILED}{failures_list(["refusals::empty_locks_are_refused_twice", "hand_authored_keystone_regressions"])}test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
"""

# A failing and a passing test whose verdict words other threads' text hides
# or imitates: a line that starts with a verdict word, a verdict glued behind
# another word, a child run's `test result:` line before the real verdict.
HIDDEN_VERDICTS = f"""     Running tests/main.rs (target/debug/deps/x-0123)

running 3 tests

thread 'refusals::real_bug' (99) panicked at crates/x/src/bug.rs:1:5:
REAL PRODUCT BUG
thread 'refusals::refuses_twice' (98) panicked at crates/x/src/refusal.rs:2:5:
refusal raised
test refusals::real_bug ... 6: FAILED
okay, retrying the handshake
test refusals::refuses_twice - should panic ... 
FAILED to bind 127.0.0.1:0, retrying
[sync] peer handshake: ok
{CHILD_RESULT}
step6ok
test refusals::plain_pass ... ok: ()

{failures_list(["refusals::real_bug"])}test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s
"""

# The `just hand-authored` gate log of a passing should_panic test whose head
# spans four lines: foreign text before the name and an `ok` glued behind it,
# the id, and a location cut after the file and continued behind another
# thread's `Applying transition 1`.
W183 = (SHARD_RUNNING + "\n\nrunning 19 tests\n" + '''Applying transition 2/4: ()

Applying transition 3/4: ()
test hand_authored_regressions::absent_initial_state_parses_as_none ... ok

Applying transition 4/
thread 'hand_authored_regressions::a_case_without_locks_is_refused_by_name' (61104203) panicked at crates/holon-integration-tests/src/pbt/hand_authored.rs:195:13:
hand-authored regression "<inline>":1 case "no-locks" has no `locks` field: name the catalog invariant id(s) its bug breaks (docs/Testing/HandAuthoredRegressions.md)
4
thread 'test hand_authored_regressions::replay_of_a_case_without_transitions_sweeps_once_after_boot ... : ()hand_authored_regressions::nested_unknown_wiring_field_is_loudok
' (61104215
) panicked at crates/holon-integration-tests/src/pbt/hand_authored.rs:
Applying transition 1486:5:
assertion `left == right` failed: hand-authored regression "<inline>":1: `initial_state` does not round-trip — the authored JSON and the parsed value differ, so replaying this case would start from a DIFFERENT state than the run it pins
  left: Object {"wiring": Object {"storage_adapters": Array [String("Turso")], "sync_adapters": Array [], "actors": Array [], "peers": Array [String("x")]}}
 right: Object {"wiring": Object {"storage_adapters": Array [String("Turso")], "sync_adapters": Array [], "actors": Array []}}
test hand_authored_regressions::replay_also_sweeps_around_each_named_transition ... ok
/4: ()

Applying transition 2/4: ()

Applying transition 3/4: ()

Applying transition 4/4: ()

thread 'hand_authored_regressions::a_lock_skipped_at_every_checkpoint_is_refused' (61104204) panicked at crates/holon-integration-tests/src/pbt/hand_authored.rs:370:5:
locked invariant(s) ["inv-x"] were `Skipped` at every checkpoint: the case never reaches the state they judge, so it locks nothing (engaged: {"inv-no-errors"})

Applying transition 1/6: ()
test hand_authored_regressions::replay_sweeps_around_the_last_transition_only ... ok

thread 'hand_authored_regressions::unknown_initial_state_field_is_loud' (61104221) panicked at crates/holon-integration-tests/src/pbt/hand_authored.rs:468:9:
hand-authored regression "<inline>":1 failed to parse: unknown field `seed`, expected `wiring` at line 1 column 135
  line: {"name": "n", "transitions": [], "initial_state": {"wiring": {"storage_adapters": ["Turso"], "sync_adapters": [], "actors": []}, "seed": 7}}
\x1b[2m2026-11-12T00:56:18.134235Z\x1b[0m \x1b[33m WARN\x1b[0m \x1b[2mholon_profiles::type_registry\x1b[0m\x1b[2m:\x1b[0m computed fields are outside the SQL-compilable subset and are served by Rhai alone; they cannot be planted as matview columns \x1b[3mentity\x1b[0m\x1b[2m=\x1b[0m"block" \x1b[3mfields\x1b[0m\x1b[2m=\x1b[0mhas_query_source, is_holon_source, is_page_row, is_program, is_rule_head, is_widget_only
[inv-sql-budget] UndoLastMutation: not judged — started from an unswept state

Applying transition 2/6: ()
[hand-authored regression] SKIPPED case "a-failed-create-cancels-its-keystrokes-with-one-disclosure" via HOLON_HAND_AUTHORED_SKIP (known issue — see docs/Testing/BugFunnel.md)
[hand-authored regression] 1 case(s) SKIPPED via HOLON_HAND_AUTHORED_SKIP — coverage is NOT full (see docs/Testing/BugFunnel.md)
[hand-authored regression] running case "create-block-smoke" (1 transitions, Checkpoints({1}), Locks({"inv-blocks-match-ref/block_raw", "inv-live-children-match-ref"}))

Applying transition 3/6: ()

Applying transition 4/6: ()

Applying transition 5/6: ()
test hand_authored_regressions::unknown_initial_state_field_is_loud - should panic ... ok
test hand_authored_regressions::malformed_also_check_after_is_refused - should panic ... ok
test hand_authored_regressions::mistyped_initial_state_key_is_loud - should panic ... ok
test hand_authored_regressions::a_lock_skipped_at_every_checkpoint_is_refused - should panic ... ok
[inv-sql-budget] UndoLastMutation: not judged — started from an unswept state

Applying transition 6/6: ()
test hand_authored_regressions::judged_windows_start_swept_and_only_pre_sweeps_do_not ... ok
test hand_authored_regressions::nested_unknown_wiring_field_is_loud - should panic ... ok
\x1b[2m2026-11-12T00:56:18.146239Z\x1b[0m \x1b[33m WARN\x1b[0m \x1b[2mholon_profiles::type_registry\x1b[0m\x1b[2m:\x1b[0m computed fields are outside the SQL-compilable subset and are served by Rhai alone; they cannot be planted as matview columns \x1b[3mentity\x1b[0m\x1b[2m=\x1b[0m"block" \x1b[3mfields\x1b[0m\x1b[2m=\x1b[0mhas_query_source, is_holon_source, is_page_row, is_program, is_rule_head, is_widget_only
test hand_authored_regressions::invalid_pinned_wiring_is_loud - should panic ... ok
test hand_authored_regressions::empty_locks_are_refused - should panic ... ok
test hand_authored_regressions::a_case_without_locks_is_refused_by_name - should panic ... ok
\x1b[2m2026-11-12T00:56:18.147601Z\x1b[0m \x1b[33m WARN\x1b[0m \x1b[2mholon_profiles::type_registry\x1b[0m\x1b[2m:\x1b[0m computed fields are outside the SQL-compilable subset and are served by Rhai alone; they cannot be planted as matview columns \x1b[3mentity\x1b[0m\x1b[2m=\x1b[0m"block" \x1b[3mfields\x1b[0m\x1b[2m=\x1b[0mhas_query_source, is_holon_source, is_page_row, is_program, is_rule_head, is_widget_only
'''
        + "\ntest result: ok. 19 passed; 0 failed; 0 ignored; 0 measured; 644 filtered out; finished in 142.89s\n")
W183_OK = "test hand_authored_regressions::nested_unknown_wiring_field_is_loud - should panic ... ok\n"
W183_MSG = r"^ *1 assertion .left == right. failed: hand-authored regression .*does not round-trip"
# A head whose name stands on a later line behind foreign text, with the id cut
# and `panicked at` on a third line.
W973 = (SHARD_RUNNING + "\n\nrunning 19 tests\n" + '''thread 'test hand_authored_regressions::recorded_env_flag_mismatch_is_reported ... ok

Applying transition 1/hand_authored_regressions::mistyped_initial_state_key_is_loud' (18737672264: ()
test hand_authored_regressions::replay_of_a_case_without_transitions_sweeps_once_after_boot ... 
Applying transition 1/4: ()) panicked at crates/holon-integration-tests/src/pbt/hand_authored.rs:417:9:
hand-authored regression "<inline>":1: unknown top-level key "initail_state" — a mistyped key is SILENTLY DROPPED by serde, so this case would replay something other than what it names. Known keys: ["name", "description", "environment", "initial_state", "transitions", "also_check_after", "locks", "known_red"]
  line: {"name": "n", "transitions": [], "initail_state": {"wiring": {"storage_adapters": ["Turso"], "sync_adapters": [], "actors": []}}}
ok
test hand_authored_regressions::mistyped_initial_state_key_is_loud - should panic ... ok
'''
        + "\ntest result: ok. 19 passed; 0 failed; 0 ignored; 0 measured; 628 filtered out; finished in 218.20s\n")
W973_OK = "test hand_authored_regressions::mistyped_initial_state_key_is_loud - should panic ... ok\n"
W973_MSG = r"^ *1 hand-authored regression .*unknown top-level key .initail_state."
# A closed head behind a replay line's `case "`.
W169 = SHARD_RUNNING + """

running 2 tests
thread ' case(s) SKIPPED via HOLON_HAND_AUTHORED_SKIP — coverage is NOT full (see docs/Testing/BugFunnel.md)
case "hand_authored_regressions::mistyped_initial_state_key_is_loud' (1969029362) panicked at crates/holon-integration-tests/src/pbt/hand_authored.rs:476:9:
hand-authored regression "<inline>":1: unknown top-level key "initail_state" — a mistyped key is SILENTLY DROPPED by serde
test hand_authored_regressions::recorded_env_flag_mismatch_is_reported ... ok
test hand_authored_regressions::mistyped_initial_state_key_is_loud - should panic ... ok

test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 628 filtered out; finished in 218.20s
"""
# The ok line of a should_panic test glued behind another thread's `thread '`.
SPLIT_OK_LINE = """     Running tests/main.rs (target/debug/deps/x-0123)

running 2 tests

thread 'refusals::refuses' (98) panicked at crates/x.rs:1:1:
expected refusal
thread 'test refusals::refuses - should panic ... ok
test refusals::plain_pass ... ok

test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s
"""

# A passing should_panic test's head with another test's verdict line glued
# behind its name, a second verdict line, then the rest of the head.
W188 = (SHARD_RUNNING + "\n\nrunning 19 tests\n" + r'''
thread 'hand_authored_regressions::malformed_also_check_after_is_refused' (125338497) panicked at crates/holon-integration-tests/src/pbt/hand_authored.rs:249:17:
hand-authored regression "<inline>":1 case "n": `also_check_after` holds "2", not a transition number

thread 'hand_authored_regressions::mistyped_initial_state_key_is_loudtest hand_authored_regressions::recorded_env_flag_mismatch_is_reported ... ok
test hand_authored_regressions::absent_initial_state_parses_as_none ... ok
' (125338498) panicked at crates/holon-integration-tests/src/pbt/hand_authored.rs:476:9:
hand-authored regression "<inline>":1: unknown top-level key "initail_state" — a mistyped key is SILENTLY DROPPED by serde, so this case would replay something other than what it names. Known keys: ["name", "description", "environment", "initial_state", "transitions", "also_check_after", "locks", "known_red", "boot"]
  line: {"name": "n", "transitions": [], "initail_state": {"wiring": {"storage_adapters": ["Turso"], "sync_adapters": [], "actors": []}}}
test hand_authored_regressions::malformed_also_check_after_is_refused - should panic ... ok
test hand_authored_regressions::invalid_pinned_wiring_is_loud - should panic ... ok
test hand_authored_regressions::a_lock_skipped_at_every_checkpoint_is_refused - should panic ... ok
test hand_authored_regressions::mistyped_initial_state_key_is_loud - should panic ... ok
test hand_authored_regressions::pinned_initial_state_round_trips_and_rebuilds_the_draw ... ok
'''
        + "\ntest result: ok. 19 passed; 0 failed; 0 ignored; 0 measured; 644 filtered out; finished in 360.12s\n")
# A passing should_panic test's head right before a failing test's head and
# message, beside a listed red.
HEAD_AFTER_HEAD = f"""     Running tests/main.rs (target/debug/deps/x-0123)

running 3 tests
thread 'refusals::refuses' (77) panicked at crates/x.rs:2:1:
thread 'refusals::real_bug' (98) panicked at crates/x.rs:1:1:
real failure
expected refusal
thread 'known_bug' (3) panicked at {KNOWN_SITE}:
{KNOWN_MSG}
test refusals::refuses - should panic ... ok
test refusals::real_bug ... FAILED
test known_bug ... FAILED
{failures_list(["refusals::real_bug", "known_bug"])}test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s
"""
# A failing test's head opened on the line of a passing should_panic test's open head.
TWO_HEADS_ONE_LINE = f"""     Running tests/main.rs (target/debug/deps/x-0123)

running 2 tests
thread 'refusals::real_bugthread 'refusals::refuses
' (98) panicked at crates/x.rs:1:1:
real failure
' (77) panicked at crates/x.rs:2:1:
expected refusal
test refusals::refuses - should panic ... ok
test refusals::real_bug ... FAILED
{failures_list(["refusals::real_bug"])}test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s
"""
# Split heads of threads whose names start and end with a passing test's name behind a name character: neither is its.
THREAD_HOLDS_A_TEST_NAME = """     Running tests/main.rs (target/debug/deps/x-0123)

running 1 test
thread 'refusals::refuses_w
' (1) panicked at crates/x.rs:1:1:
worker died
thread 'w-refusals::refuses
' (2) panicked at crates/x.rs:2:1:
pool died
test refusals::refuses ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s
"""
# Two heads open at once, both continued, then a passing should_panic test's split head.
HEAD_AFTER_TWO_OPEN = f"""     Running tests/main.rs (target/debug/deps/x-0123)

running 3 tests
thread 'refusals::a_fails
thread 'refusals::b_fails
' (1) panicked at crates/x.rs:1:1:
first failure
' (2) panicked at crates/x.rs:2:1:
second failure
thread 'refusals::refuses
' (3) panicked at crates/x.rs:3:1:
expected refusal
test refusals::refuses - should panic ... ok
test refusals::a_fails ... FAILED
test refusals::b_fails ... FAILED
{failures_list(["refusals::a_fails", "refusals::b_fails"])}test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s
"""
# Two heads open at once: the second continued head is not the first's.
TWO_OPEN_HEADS_NAME_NEITHER = f"""     Running tests/main.rs (target/debug/deps/x-0123)

running 2 tests
thread 'refusals::refuses
thread 'refusals::real_bug
' (77) panicked at crates/x.rs:2:1:
expected refusal
' (98) panicked at crates/x.rs:1:1:
real failure
test refusals::refuses - should panic ... ok
test refusals::real_bug ... FAILED
{failures_list(["refusals::real_bug"])}test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s
"""
# A failing test's head that reads as its passing twin's name too: the twin's
# verdict word and verdict line are glued behind it.
TWIN_GLUED_BEFORE_A_VERDICT_LINE = f"""     Running tests/main.rs (target/debug/deps/x-0123)

running 2 tests
thread 'refusals::caseFAILEDtest refusals::caseFAILED ... ok
' (5) panicked at crates/x.rs:1:1:
real failure
test refusals::case ... FAILED
{failures_list(["refusals::case"])}test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s
"""
# A passing should_panic test's head with two verdict lines glued behind its
# name, the second its own.
TWO_VERDICT_LINES_BEHIND_A_HEAD = """     Running tests/main.rs (target/debug/deps/x-0123)

running 2 tests
thread 'refusals::refusestest other::a ... oktest refusals::refuses - should panic ... ok
' (3) panicked at crates/x.rs:3:1:
expected refusal

test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s
"""
# A listed red, then a log that ends on a panic head.
ENDS_ON_A_HEAD = f"""     Running tests/main.rs (target/debug/deps/x-0123)

running 1 test
{KNOWN_FAILED}{failures_list(["hand_authored_keystone_regressions"])}test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s
     Running tests/other.rs (target/debug/deps/other-0123)

running 1 test
thread 'other::case' (9) panicked at crates/x/tests/z.rs:3:3:
"""


def failed_instead(text, ok_line, name, n):
    """`text` with the should_panic test `name` failing instead of passing, in a run of `n` tests."""
    return text.replace(ok_line, ok_line.replace("... ok", "... FAILED")).replace(
        f"test result: ok. {n} passed; 0 failed", failures_list([name]) + f"test result: FAILED. {n - 1} passed; 1 failed")


CRASH_HEAD = "thread 'tokio-runtime-worker' (11) panicked at crates/holon-filesystem/src/crash_injection.rs:43:9:"
CRASH_MSG = "[crash-injection] the file-sync controller dies at after_write_back"


def no_capture_run(a_head, a_msg, a_status, marker=True):
    """A `--no-capture` run: test `a` prints the given panic and ends in `a_status`, test `b` fails by the known red."""
    a, b = "holon-filesystem::crash a_controller_dies", "holon-filesystem::crash b_diverges"
    verdict = "ok" if a_status == "PASS" else "FAILED"
    failing = [status_line("FAIL", 2, 2, b)] + ([status_line(a_status, 1, 2, a)] if a_status != "PASS" else [])
    return "\n".join(([SERIAL_MARKER] if marker else []) + [
        "    Starting 2 tests across 1 binary",
        status_line("START", 1, 2, a), "", "running 1 test", a_head, a_msg,
        "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace",
        f"test a_controller_dies ... {verdict}", status_line(a_status, 1, 2, a),
        status_line("START", 2, 2, b), "", "running 1 test", f"thread 'b_diverges' (12) panicked at {KNOWN_SITE}:", KNOWN_MSG,
        "test b_diverges ... FAILED", status_line("FAIL", 2, 2, b),
        f"     Summary [   1.000s] 2 tests run: {2 - len(failing)} passed, {len(failing)} failed, 0 skipped",
    ] + failing + ["error: test run failed"]) + "\n"


GREEN_SERIAL_RUN = "\n".join([
    SERIAL_MARKER, "    Starting 1 test across 1 binary",
    status_line("START", 1, 1, "holon-filesystem::scan scans"), status_line("PASS", 1, 1, "holon-filesystem::scan scans"),
    "     Summary [   1.000s] 1 test run: 1 passed, 0 skipped",
]) + "\n"
CAUGHT_HEAD = "thread 'a_controller_dies' (13) panicked at crates/holon-integration-tests/src/pbt/composed/slo_probe.rs:106:9:"
CAUGHT_MSG = 'slo probe: armed while clocks were pending on ["block:slo-probe-leftover"]. They belong to an earlier stretch of this process'

# Parentheses as bracket expressions: grep reads `\(` as a group.
NOTE_ONE = r"^\[known-reds\] NOTE: 1 panic[(]s[)] inside passing tests [(]ignored[)]: "

JOB_LOG_EXCERPT = Path(__file__).resolve().parent / "fixtures/job-log-crash-restore.txt"

COMPACTION_EXCERPT = Path(__file__).resolve().parent / "fixtures/collateral-panics-excerpt.log.zst"
COMPACTION_UNIT = "holon-loro::main compacted_peer_receives_concurrent_edits::every_edit_reaches_every_peer_with_history_compaction"
COMPACTION_PRIMARY = "    generated (shrunk): Test failed: after Restart { peer: 0 }:"


def compaction_instance():
    """The failing compaction test's nextest instance from a real run: 30 collateral panics around the row's primary."""
    return subprocess.run(["zstd", "-dcq", str(COMPACTION_EXCERPT)], check=True, capture_output=True, text=True).stdout


def compaction_without_primary(text):
    lines = text.split("\n")
    at = next(i for i, line in enumerate(lines) if line.startswith(COMPACTION_PRIMARY))
    return "\n".join(lines[:at - 1] + lines[at + 1:])


def compaction_beside_another_rows_primary(text):
    lines = text.split("\n")
    at = next(i for i, line in enumerate(lines) if line.startswith(COMPACTION_PRIMARY))
    head = lines[at - 1].split(" panicked at ")[0]
    return "\n".join(lines[:at - 1] + [f"{head} panicked at {KNOWN_SITE}:", "    " + KNOWN_MSG] + lines[at + 1:])


def pinned_test():
    """(test, row key) of the first line of the registry's `Test | Registry key` table."""
    scripts = Path(__file__).resolve().parent
    out = subprocess.run(["python3", str(scripts / "check-known-red-evidence.py"), "--tests",
                          str(scripts.parent / "docs/Testing/KeystoneKnownReds.md")], check=True, capture_output=True, text=True).stdout
    test, key = out.splitlines()[0].split("\x1f")
    return test, key


def green_run(*units):
    """A green nextest run of `units`, at least two."""
    return "\n".join([f"    Starting {len(units)} tests across 1 binary"]
                     + [status_line("PASS", i, len(units), u) for i, u in enumerate(units, 1)]
                     + [f"     Summary [   1.000s] {len(units)} tests run: {len(units)} passed, 0 skipped"]) + "\n"


def job_capture(text, rng):
    """`text` as a flow job log prints it: every line behind its own `YYYY-MM-DDTHH:MM:SSZ `."""
    def stamp():
        return f"2026-{rng.randrange(1, 13):02}-{rng.randrange(1, 29):02}T{rng.randrange(24):02}:{rng.randrange(60):02}:{rng.randrange(60):02}Z "
    return "".join(stamp() + line for line in text.splitlines(keepends=True))


CYCLE_SITE = "crates/holon-loro/tests/stable_id_index_pbt.rs:370:22"
CYCLE_MSG = 'called `Result::unwrap()` on an `Err` value: CyclicMove { id: "block:s4", target_parent: "block:s3" }'
SHRINK_SITE = "crates/holon-integration-tests/src/pbt/composed/harness.rs:2233:5"
SHRINK_MSG = (r'reconciled composed sequence diverged from the oracle: [("inv-conditions-match-ref", "1 expected disclosure(s) are NOT in effect: '
              r'[\"block-edited-in-two-files on a subject whose final path component is `block:archive-80`, naming the files [\\\"Archive.org\\\"]\"]. x")]')
SHRINK_UNIT = ("holon-integration-tests::integration", "general_e2e_composed_pbt::general_e2e_composed_pbt")
SAMPLE_OK = "[keystone-sample] cases=16 attempted=16 completed=15 floor=8 known-red-hits=1 verdict=OK\n"
OWN_ROW_TIMEOUT_UNIT = ("holon-integration-tests::snapshot_boot", "a_template_of_another_key_is_refused")
STABLE_ID_UNIT = ("holon-loro::stable_id_index_pbt", "stable_id_index_matches_the_full_scan")


def timeout_log(unit, panics, *others):
    """A captured nextest run whose test `unit` (binary, name) timed out after printing `panics` (site, message), beside `others`: (unit, status, panics)."""
    return render_captured((unit, "TIMEOUT", panics), *others)


def render_captured(*tests):
    """A captured nextest run of `tests`: (unit, status, panics)."""
    run = Run("captured", tests[0][0][0], [Test(n, status, False, [Panic("novel", n, *pm) for pm in ps]) for (_, n), status, ps in ((u, st, ps) for u, st, ps in tests)])
    return render([run], random.Random(0), interleave=False).text


WATCHDOG_ROW = "windowed-setfield-popup-pre-warm-timeout"
WATCHDOG_ROW_TEST = ("holon-gpui::main", "settings_integrations_setfield_popup_windowed::escape_closes_the_param_popup_without_dispatching")


def watchdog_log(status, watchdog):
    """A captured run of a test of the row WATCHDOG_ROW ending `status` with watchdog line `watchdog`."""
    binary, name = WATCHDOG_ROW_TEST
    run = Run("captured", binary, [Test(name, status, False, [], watchdog, ["[sync] retry 3"])])
    return render([run], random.Random(0), interleave=False).text


def watchdog_examples():
    """The row WATCHDOG_ROW on each shape of a watchdog abort that a windowed gate run wrote."""
    unit = " ".join(WATCHDOG_ROW_TEST)
    known = rf"^PRIMARY: \[known-red:{WATCHDOG_ROW}\] .* @ nextest: WATCHDOG: " + re.escape(unit) + "$"
    return [
        ("watchdog-abort-of-a-row-test", watchdog_log("SIGABRT", WATCHDOG_ROW_TEST[1]), 0, known),
        ("watchdog-abort-sig-6-of-a-row-test", watchdog_log("ABORT SIG 6", WATCHDOG_ROW_TEST[1]), 0, known),
        ("watchdog-line-of-another-test", watchdog_log("SIGABRT", WATCHDOG_ROW_TEST[1] + "_2"), 1,
         r"^PRIMARY: \[novel\] .* @ nextest: SIGABRT: " + re.escape(unit) + "$"),
        ("watchdog-not-armed", watchdog_log("SIGABRT", NOT_ARMED), 1, r"^PRIMARY: \[novel\] .* @ nextest: SIGABRT: " + re.escape(unit) + "$"),
        ("abort-without-watchdog-line", watchdog_log("SIGABRT", ""), 1, r"^PRIMARY: \[novel\] .* @ nextest: SIGABRT: " + re.escape(unit) + "$"),
        # A watchdog line quoted inside another line is that line's text, not the watchdog's.
        ("watchdog-line-quoted-mid-line", watchdog_log("SIGABRT", WATCHDOG_ROW_TEST[1]).replace(
            watchdog_line(WATCHDOG_ROW_TEST[1]), f'expected the child to print "{watchdog_line(WATCHDOG_ROW_TEST[1])}" but it did not'), 1,
         r"^PRIMARY: \[novel\] .* @ nextest: SIGABRT: " + re.escape(unit) + "$"),
        ("watchdog-line-under-a-segv", watchdog_log("SIGSEGV", WATCHDOG_ROW_TEST[1]), 1, r"^PRIMARY: \[novel\] .* @ nextest: SIGSEGV: " + re.escape(unit) + "$"),
        # A TIMEOUT of a holon-gpui test means the watchdog did not end it: the row no longer accepts it.
        ("timeout-of-a-watchdog-row-test", watchdog_log("TIMEOUT", ""), 1, r"^PRIMARY: \[novel\] .* @ nextest: TIMEOUT: " + re.escape(unit) + "$"),
    ]


def retried_log(tries, short, body_of):
    """A captured run of the test WATCHDOG_ROW_TEST that fails every one of `tries` tries as `TRY t <short>`, try t printing `body_of(t)`."""
    unit = " ".join(WATCHDOG_ROW_TEST)
    lines = ["    Starting 1 tests across 1 binary"]
    for t in range(1, tries + 1):
        if t > 1:
            lines.append(f"{'TRY ' + str(t) + ' START':>12} [         ] (1/1) {unit}")
        lines += [f"{'TRY ' + str(t) + ' ' + short:>12} [   3.010s] (1/1) {unit}", "  stderr ───", "", "    running 1 test"]
        lines += ["    " + line for line in body_of(t)] + [""]
    lines += ["     Summary [   9.000s] 1 tests run: 0 passed, 1 failed, 0 skipped",
              f"{'TRY ' + str(tries) + ' ' + short:>12} [   3.010s] (1/1) {unit}", "error: test run failed", ""]
    return "\n".join(lines)


def retry_examples():
    """Every retry shape where a fact of an earlier try (watchdog line, panic, `Error: ` line) would explain the last try: it does not."""
    binary, name = WATCHDOG_ROW_TEST
    unit = " ".join(WATCHDOG_ROW_TEST)

    def novel(sig):
        return r"\[novel\] .* @ nextest: " + re.escape(sig) + "$"

    panic = [f"thread '{name}' (7) panicked at crates/x/tests/y.rs:1:1:", "novel defect zzz"]
    cases = []
    for tries in (2, 3):
        for at in range(1, tries):
            def on(fact, others=(), last=()):
                return lambda t: fact if t == at else (list(last) if t == tries else list(others))
            for short, long in (("SIGABRT", "SIGABRT"), ("SIG 6", "ABORT SIG 6")):
                other = ["fatal runtime error: another abort"]
                cases.append((f"watchdog-line-of-try-{at}-of-{tries}-{short.replace(' ', '-')}",
                              retried_log(tries, short, on([watchdog_line(name)], other, other)), 1, novel(f"{long}: {unit}")))
            cases += [
                (f"panic-of-try-{at}-of-{tries}", retried_log(tries, "FAIL", on(panic)), 1, novel(f"FAIL: {unit}")),
                (f"error-line-of-try-{at}-of-{tries}", retried_log(tries, "FAIL", on(["Error: first cause"])), 1, novel(f"FAIL: {unit}")),
                (f"error-line-of-try-{at}-of-{tries}-beside-the-last-tries-own",
                 retried_log(tries, "FAIL", on(["Error: first cause"], last=["Error: second cause"])), 1,
                 novel(f"FAIL: {unit}: Error: second cause")),
            ]
    return cases


def timeout_examples():
    cycle, shrink = (CYCLE_SITE, CYCLE_MSG), (SHRINK_SITE, SHRINK_MSG)
    row, known, novel = (ROW_SITE, ROW_MSG), (KNOWN_SITE, KNOWN_MSG), ("crates/x/tests/y.rs:1:1", "novel defect zzz")
    pass_note = r"^\[known-reds\] PASS-WITH-NOTE: %d known-red panic[(]s[)], 0 novel, 1 collateral [(]ignored[)][.]$"
    return [
        # The shrink of a draw-dependent row timed out after 540 re-panics of it.
        ("timeout-after-540-panics-of-one-row", timeout_log(STABLE_ID_UNIT, [cycle] * 540), 0, pass_note % 540),
        ("timeout-of-a-keystone-shrink-on-its-row", timeout_log(SHRINK_UNIT, [shrink] * 4) + SAMPLE_OK, 0, pass_note % 4),
        ("timeout-without-a-panic", timeout_log(STABLE_ID_UNIT, []), 1, r"^\[known-reds\] FAIL: 1 novel panic[(]s[)], 0 known-red"),
        ("timeout-beside-an-unmatched-panic", timeout_log(STABLE_ID_UNIT, [cycle, novel]), 1, r"^\[known-reds\] FAIL: 2 novel panic[(]s[)], 1 known-red"),
        ("timeout-beside-panics-of-two-rows", timeout_log(STABLE_ID_UNIT, [cycle, known]), 1, r"^\[known-reds\] FAIL: 1 novel panic[(]s[)], 2 known-red"),
        # One run has one binary: the shrink row names the keystone's unit, so the keystone comes first.
        ("timeout-beside-another-tests-row-panic", render_captured((SHRINK_UNIT, "FAIL", [shrink]), (STABLE_ID_UNIT, "TIMEOUT", [])), 1,
         r"^\[known-reds\] FAIL: 1 novel panic[(]s[)], 1 known-red"),
        # A row of its own for the timeout line keeps its verdict; the panics beside it are matched as usual.
        ("timeout-with-a-row-of-its-own-beside-another-rows-panics",
         timeout_log(OWN_ROW_TIMEOUT_UNIT, [(ROW_SITE, ROW_MSG)] * 2), 0,
         r"^\[known-reds\] PASS-WITH-NOTE: 3 known-red panic[(]s[)], 0 novel, 0 collateral [(]ignored[)][.]$"),
        ("signal-beside-panics-of-one-row", timeout_log(STABLE_ID_UNIT, [cycle] * 3).replace("TIMEOUT", "SIGSEGV"), 1,
         r"^\[known-reds\] FAIL: 1 novel panic[(]s[)], 3 known-red"),
    ]


def examples():
    """(name, log text, want exit, a regex one output line must match), in grep's and Python's common syntax."""
    gate = GATE
    nested, mistyped = "hand_authored_regressions::nested_unknown_wiring_field_is_loud", "hand_authored_regressions::mistyped_initial_state_key_is_loud"
    twin = W183.replace("running 19 tests", "running 20 tests").replace(W183_OK, W183_OK + W183_OK.replace("_loud - should panic", "_loudok")).replace("19 passed", "20 passed")
    compaction = compaction_instance()
    pinned, pinned_key = pinned_test()
    other = "holon-x::main a::case_b"
    green = r"^\[known-reds\] PASS: 1 green run[(]s[)], nothing to classify[.]$"
    return [
        # A flow job log of four hand-authored cases that name a known red; its lines carry the job's timestamps.
        ("job-log-crash-restore-cases", JOB_LOG_EXCERPT.read_text(), 0,
         r"^WARN known-red \[crash-restore-window-not-disclosed\] x4$"),
        # A test that reproduces a deterministic known red passes: the row is stale, which a report says and the
        # verdict ignores.
        ("deterministic-row-test-passes", green_run(other, pinned), 0,
         rf"^\[known-reds\] STALE: {pinned_key}: its test {pinned} passed at .*:3[.]"),
        ("deterministic-row-test-passes-verdict", green_run(other, pinned), 0, green),
        ("deterministic-row-test-passes-beside-a-known-red", compaction + status_line("PASS", 2, 2, pinned) + "\n", 0,
         rf"^\[known-reds\] STALE: {pinned_key}: its test {pinned} passed at .*:[0-9][0-9]*[.]"),
        ("deterministic-row-test-passes-beside-a-known-red-verdict", compaction + status_line("PASS", 2, 2, pinned) + "\n", 0,
         r"^\[known-reds\] PASS-WITH-NOTE: 1 known-red panic[(]s[)], 0 novel, 30 collateral [(]ignored[)][.]$"),
        # The test of a draw-dependent row (`loro-move-false-cycle-duplicate-id`) is not in the table.
        ("rate-based-row-test-passes", green_run(other, "holon-loro::stable_id_index_pbt stable_id_index_matches_the_full_scan"), 0, green),
        ("deterministic-row-test-not-run", green_run(other, "holon-x::main a::case_c"), 0, green),
        # The row's collateral pairs count only inside the instance whose primary matched the row.
        ("compaction-collateral-beside-its-primary", compaction, 0,
         r"^\[known-reds\] PASS-WITH-NOTE: 1 known-red panic[(]s[)], 0 novel, 30 collateral [(]ignored[)][.]$"),
        ("compaction-collateral-without-its-primary", compaction_without_primary(compaction), 1,
         r"^\[known-reds\] FAIL: 30 novel panic[(]s[)]"),
        ("compaction-collateral-beside-another-rows-primary", compaction_beside_another_rows_primary(compaction), 1,
         r"^\[known-reds\] FAIL: 30 novel panic[(]s[)], 1 known-red"),
        ("compaction-collateral-beside-a-novel-panic", compaction.replace(
            "  stderr ───\n", "  stderr ───\n\n    thread 'tokio-rt-worker' (9) panicked at crates/x/src/y.rs:1:1:\n    novel defect zzz\n", 1), 1,
         r"^\[known-reds\] FAIL: 31 novel panic[(]s[)], 1 known-red"),
        ("compaction-collateral-in-another-instance", compaction + compaction_without_primary(compaction).replace(
            COMPACTION_UNIT, COMPACTION_UNIT + "_twin"), 1,
         r"^\[known-reds\] FAIL: 30 novel panic[(]s[)], 1 known-red"),
        # A passing should_panic test's head over four lines, its location cut after the file.
        ("w183-split-location", W183, 0, NOTE_ONE.replace("1 panic", "4 panic") + r".*" + nested),
        ("w183-split-location-failed", failed_instead(W183, W183_OK, nested, 19), 1, W183_MSG),
        ("w183-split-location-failed-site", failed_instead(W183, W183_OK, nested, 19), 1, r"^PRIMARY: \[novel\] [^ ]* @ " + HA + r":1486:5: assertion"),
        # Without its ok line nothing proves the test passed.
        ("w183-split-location-unpaired", W183.replace(W183_OK, ""), 1, W183_MSG),
        # The glued `ok` makes the head's text end in two test names.
        ("w183-split-location-two-candidates", twin, 1, W183_MSG),
        # A name behind a replay line's `case "`.
        ("w169-glued-quote-name", W169, 0, NOTE_ONE + mistyped + "$"),
        ("w169-glued-quote-name-failed", failed_instead(W169, W973_OK, mistyped, 2), 1, W973_MSG),
        # The name on a later line than `thread '`, `panicked at` on a third.
        ("w973-split-ok-header", W973, 0, NOTE_ONE + mistyped + "$"),
        ("w973-split-ok-header-failed", failed_instead(W973, W973_OK, mistyped, 19), 1, W973_MSG),
        ("w973-split-ok-header-two-open-heads", W973.replace("running 19 tests\n", "running 19 tests\nthread 'hand_authored_regressions::empty_locks_are_refused\n"), 1, W973_MSG),
        # Another test's verdict line glued behind an open head's name.
        ("w188-verdict-line-glued-behind-a-head", W188, 0,
         r"^\[known-reds\] NOTE: 2 panic[(]s[)] inside passing tests [(]ignored[)]: .*" + mistyped + "$"),
        ("w188-verdict-line-glued-behind-a-head-failed", failed_instead(W188, W973_OK, mistyped, 19), 1, W973_MSG),
        # A head whose next line is another head has no message line.
        ("head-after-head-beside-a-red", HEAD_AFTER_HEAD, 1, r"^\[known-reds\] FAIL: 1 novel panic[(]s[)], 1 known-red"),
        ("head-after-head-failing-panic-printed", HEAD_AFTER_HEAD, 1, r"^ *1 real failure$"),
        ("two-heads-on-one-line", TWO_HEADS_ONE_LINE, 1, r"^ *1 real failure$"),
        ("two-open-heads-name-neither", TWO_OPEN_HEADS_NAME_NEITHER, 1, r"^ *1 real failure$"),
        ("head-after-two-open-heads", HEAD_AFTER_TWO_OPEN, 1, NOTE_ONE + "refusals::refuses$"),
        ("thread-that-starts-with-a-test-name", THREAD_HOLDS_A_TEST_NAME, 1, r"^ *1 worker died$"),
        ("thread-that-ends-with-a-test-name", THREAD_HOLDS_A_TEST_NAME, 1, r"^ *1 pool died$"),
        ("log-ends-on-a-head", ENDS_ON_A_HEAD, 1, r"^ *1 [(]no message line: another panic head follows[)]$"),
        ("twin-glued-before-a-verdict-line", TWIN_GLUED_BEFORE_A_VERDICT_LINE, 1, r"^ *1 real failure$"),
        ("two-verdict-lines-behind-a-head", TWO_VERDICT_LINES_BEHIND_A_HEAD, 0, NOTE_ONE + "refusals::refuses$"),
        ("should-panic-split-ok-line", SPLIT_OK_LINE, 0, NOTE_ONE + "refusals::refuses$"),
        ("should-panic-split-ok-line-failed", failed_instead(SPLIT_OK_LINE, "test refusals::refuses - should panic ... ok\n", "refusals::refuses", 2), 1, r"^ *1 expected refusal$"),
        # The hand-authored step's shards: every should_panic test passes, one
        # head spliced after its `' (`; the listed red alone is left.
        ("hand-authored-shards", HAND_AUTHORED_SHARDS, 0, r"^\[known-reds\] PASS-WITH-NOTE: 1 known-red panic"),
        ("hand-authored-shards-spliced-head-named", HAND_AUTHORED_SHARDS, 0,
         r"^\[known-reds\] NOTE: 9 panic[(]s[)] inside passing tests [(]ignored[)]: .*hand_authored_regressions::mistyped_initial_state_key_is_loud"),
        # A caught panic of a passing test is dropped; a test whose name only
        # starts with that name keeps its own.
        ("caught-panic-in-a-passing-libtest-test", CAUGHT_IN_LIBTEST, 1, r"^\[known-reds\] FAIL: 1 novel panic[(]s[)], 1 known-red"),
        ("spliced-verdict-then-pushed-verdict", SPLICED_VERDICTS, 0,
         r"^\[known-reds\] NOTE: 2 panic[(]s[)] inside passing tests [(]ignored[)]: hand_authored_regressions::a_lock_skipped_at_every_checkpoint_is_refused, hand_authored_regressions::also_check_after_the_last_transition_is_refused$"),
        ("caught-panic-in-a-passing-libtest-test-named", CAUGHT_IN_LIBTEST, 1,
         r"^\[known-reds\] NOTE: 1 panic[(]s[)] inside passing tests [(]ignored[)]: refusals::empty_locks_are_refused$"),
        ("hidden-verdicts-failing-panic-stays", HIDDEN_VERDICTS, 1, r"^ *1 REAL PRODUCT BUG$"),
        ("hidden-verdicts-passing-panic-dropped", HIDDEN_VERDICTS, 1, r"^\[known-reds\] NOTE: 1 panic[(]s[)] inside passing tests [(]ignored[)]: refusals::refuses_twice$"),
        # Two binaries of one unmarked run share a test name: the failing one keeps its panic.
        ("same-name-in-two-binaries-of-one-run", "\n".join([
            "    Starting 2 tests across 2 binaries",
            status_line("START", 1, 2, "holon-a::main tests::refuses"), status_line("START", 2, 2, "holon-b::main tests::refuses"),
            "", "running 1 test", "test tests::refuses - should panic ... ok",
            "", "running 1 test", "thread 'tests::refuses' (2) panicked at crates/y/tests/b.rs:12:5:",
            "REAL PRODUCT BUG: the refusal was never raised", "test tests::refuses ... FAILED",
            status_line("PASS", 1, 2, "holon-a::main tests::refuses"), status_line("FAIL", 2, 2, "holon-b::main tests::refuses"),
            "     Summary [   1.000s] 2 tests run: 1 passed, 1 failed, 0 skipped",
            status_line("FAIL", 2, 2, "holon-b::main tests::refuses"), "error: test run failed",
        ]) + "\n", 1, r"^ *1 REAL PRODUCT BUG: the refusal was never raised$"),
        # A head split after the name, with one open head in its section.
        ("w123-split-after-name", W123, 0, r"^\[known-reds\] PASS: 1 green run"),
        # A second open head makes the split panic's name unknown: novel.
        ("w123-two-open-heads", W123.replace(SPLIT_HEAD, SPLIT_HEAD + "thread 'hand_authored_regressions::empty_locks_are_refused\n"), 1,
         r"^ *1 assertion .left == right. failed: hand-authored regression .*does not round-trip"),
        # Foreign text before the name on the head's own line, and an `ok` glued behind `thread '`.
        ("gate-overwritten-head", gate, 0, r"^\[known-reds\] PASS: 1 green run"),
        ("gate-overwritten-head-failed", gate.replace("mistyped_initial_state_key_is_loud - should panic ... ok", "mistyped_initial_state_key_is_loud - should panic ... FAILED")
         .replace("test result: ok. 19 passed; 0 failed", failures_list(["hand_authored_regressions::mistyped_initial_state_key_is_loud"]) + "test result: FAILED. 18 passed; 1 failed"), 1,
         r"^ *1 hand-authored regression .*unknown top-level key .initail_state."),
        # The passing should_panic test's message beside one listed red is no novel panic.
        ("should-panic-split-beside-a-red", also_check_split("ok"), 0, r"^\[known-reds\] PASS-WITH-NOTE: 1 known-red panic"),
        # A failing test's panic on no list stays novel.
        ("should-panic-split-beside-a-red-failed", also_check_split("FAILED"), 1, r"^\[known-reds\] FAIL: 1 novel panic"),
        # Under the serial marker a worker panic between a passing test's START and status is that test's.
        ("serial-worker-panic-in-a-passing-test", no_capture_run(CRASH_HEAD, CRASH_MSG, "PASS"), 0, NOTE_ONE),
        ("serial-worker-panic-in-a-passing-test-beside-a-red", no_capture_run(CRASH_HEAD, CRASH_MSG, "PASS"), 0,
         r"^\[known-reds\] PASS-WITH-NOTE: 1 known-red panic"),
        ("serial-worker-panic-in-a-failing-test", no_capture_run(CRASH_HEAD, CRASH_MSG, "FAIL"), 1, r"^\[known-reds\] FAIL: 1 novel panic"),
        # Without the marker tests may overlap, so the START does not prove the owner.
        ("unmarked-worker-panic-in-a-passing-test", no_capture_run(CRASH_HEAD, CRASH_MSG, "PASS", marker=False), 1,
         r"^\[known-reds\] FAIL: 1 novel panic"),
        # The marker holds until its run's Summary.
        ("worker-panic-after-a-serial-run", GREEN_SERIAL_RUN + no_capture_run(CRASH_HEAD, CRASH_MSG, "PASS", marker=False), 1,
         r"^\[known-reds\] FAIL: 1 novel panic"),
        # A panic a passing test catches, as the latency gate's serial run prints it.
        ("caught-panic-in-a-passing-test", no_capture_run(CAUGHT_HEAD, CAUGHT_MSG, "PASS"), 0, NOTE_ONE),
        ("caught-panic-in-a-failing-test", no_capture_run(CAUGHT_HEAD, CAUGHT_MSG, "FAIL"), 1,
         r"^\[known-reds\] FAIL: 1 novel panic"),
        # A test that fails and passes in a later run of the same log is still red.
        ("failed-test-that-passes-in-a-later-run", r'''    Starting 2 tests across 1 binary
        FAIL [   0.010s] (1/2) holon-x::main a::case_b
  stderr ───

    running 1 test
    thread 'a::case_b' (7) panicked at crates/x/tests/y.rs:1:1:
    novel defect zzz
        FAIL [   0.010s] (2/2) holon-x::main c::case_d
  stderr ───

    running 1 test
    thread 'c::case_d' (8) panicked at crates/holon-integration-tests/src/pbt/composed/harness.rs:1574:13:
    reconciled composed sequence diverged from the oracle: [("inv-blocks-match-ref/org", "[inv-blocks-match-ref/org] fields diverge from reference\n  field deltas (1):\n    block:a: content: sut=\"x\" ref=\"y\"\n")]
     Summary [   1.000s] 2 tests run: 0 passed, 2 failed, 0 skipped
        FAIL [   0.010s] (1/2) holon-x::main a::case_b
        FAIL [   0.010s] (2/2) holon-x::main c::case_d
error: test run failed
    Starting 1 tests across 1 binary
        PASS [   0.010s] (1/1) holon-x::main a::case_b
     Summary [   1.000s] 1 tests run: 1 passed, 0 failed, 0 skipped
''', 1,
         r"^\[known-reds\] FAIL: 1 novel panic"),
        # A serial run cut off after a panic is red, though a later run of the same log passes the test.
        ("serial-panic-cut-off-then-passing-in-a-later-run", "\n".join([
            SERIAL_MARKER, "    Starting 2 tests across 1 binary",
            status_line("START", 1, 2, "holon-x::main a::case_b"), "", "running 1 test",
            "thread 'a::case_b' (7) panicked at crates/x/tests/y.rs:1:1:", "novel defect zzz",
        ]) + "\n" + no_capture_run(CAUGHT_HEAD, CAUGHT_MSG, "PASS").replace(
            "holon-filesystem::crash a_controller_dies", "holon-x::main a::case_b"), 1,
         r"^\[known-reds\] FAIL: 1 novel panic"),
        # The marker of a run cut off before its Summary does not hold for the next run.
        ("unmarked-worker-panic-after-a-cut-serial-run", "\n".join([
            SERIAL_MARKER, "    Starting 1 test across 1 binary",
            status_line("START", 1, 1, "holon-x::main a::case_b"), "", "running 1 test",
            "thread 'a::case_b' (7) panicked at crates/x/tests/y.rs:1:1:", "novel defect zzz",
        ]) + "\n" + no_capture_run(CRASH_HEAD, CRASH_MSG, "PASS", marker=False), 1,
         r"^\[known-reds\] FAIL: 2 novel panic"),
        # A test failing without a panic is red, though it panics while passing in a later run.
        ("failed-without-panic-then-passing-with-one-in-a-later-run", "\n".join([
            "    Starting 1 test across 1 binary", status_line("FL+LK", 1, 1, "holon-x::main a::case_b"),
            "     Summary [   1.000s] 1 test run: 0 passed, 1 failed, 0 skipped", status_line("FL+LK", 1, 1, "holon-x::main a::case_b"),
            "error: test run failed",
            SERIAL_MARKER, "    Starting 1 test across 1 binary",
            status_line("START", 1, 1, "holon-x::main a::case_b"), "", "running 1 test",
            "thread 'a::case_b' (7) panicked at crates/x/tests/y.rs:1:1:", "novel defect zzz",
            "test a::case_b ... ok", status_line("PASS", 1, 1, "holon-x::main a::case_b"),
            "     Summary [   1.000s] 1 test run: 1 passed, 0 skipped",
        ]) + "\n", 1, r"^ *1 FAIL [+] LEAK: holon-x::main a::case_b$"),
    ] + timeout_examples() + watchdog_examples() + retry_examples()


TWIN_PATTERN = "^twin defect [a-z ]+$"
REGISTRY_HEADER = ("| Key | Status | Match pattern | Site | Signature | Evidence | Task | Owner | Companions |\n"
                   "| --- | --- | --- | --- | --- | --- | --- | --- | --- |\n")


def twin_case(rng):
    """(name, rows, log text, want exit, a regex one output line must match) for a panic that two registry rows match.

    A row is (key, site ERE or "" for no site anchor). The verdict names the first row that accepts the panic's site
    in registry order; when none does, the first row, as a cross-family match.
    """
    used = set()
    crate, other, stem = word(rng, used), word(rng, used), word(rng, used)
    site, at = f"crates/{crate}/src/{stem}.rs", f"{rng.randint(1, 900)}:{rng.randint(1, 40)}"
    accepting = rf"^crates/{crate}/src/{stem}\.rs:[0-9]+:[0-9]+$"
    missing = rf"^crates/{other}/src/{stem}\.rs:[0-9]+:[0-9]+$"
    first, second = f"twin-{word(rng, used)}", f"twin-{word(rng, used)}"
    name, sites, owed = rng.choice([
        ("twin", (missing, accepting), second),
        ("twin-no-site-first", ("", missing), first),
        ("twin-accepting-both", (accepting, accepting), first),
        ("twin-both-wrong-site", (missing, missing), None),
    ])
    unit = f"holon-{crate}::main {stem}::case"
    log = "\n".join([
        SERIAL_MARKER, "    Starting 1 test across 1 binary", status_line("START", 1, 1, unit), "", "running 1 test",
        f"thread '{stem}::case' (12) panicked at {site}:{at}:", "twin defect " + word(rng, used),
        f"test {stem}::case ... FAILED", status_line("FAIL", 1, 1, unit),
        "     Summary [   1.000s] 1 test run: 0 passed, 1 failed, 0 skipped", status_line("FAIL", 1, 1, unit), "error: test run failed",
    ]) + "\n"
    rows = [(first, sites[0]), (second, sites[1])]
    if owed:
        return name, rows, log, 0, rf"^WARN known-red \[{owed}\] x1$"
    return name, rows, log, 1, rf"^\[known-reds\] FAIL: cross-family match: {first} at {site}:{at}$"


def twin_examples():
    """One fixed case of each `twin_case` name, as (name, rows, log, exit, line)."""
    rng = random.Random(0)
    cases = {}
    while len(cases) < 4:
        case = twin_case(rng)
        cases.setdefault(case[0], case)
    return [cases[k] for k in sorted(cases)]


def registry_with(registry_text, rows):
    """`registry_text` with the known-red `rows` ahead of the first row of its first Key table."""
    assert REGISTRY_HEADER in registry_text
    dash = "—"
    added = "".join(f"| `{k}` | known-red | `{TWIN_PATTERN}` | {f'`{s}`' if s else dash} | twin | twin | #0 | #0 | {dash} |\n" for k, s in rows)
    return registry_text.replace(REGISTRY_HEADER, REGISTRY_HEADER + added, 1)


COLLATERAL_ROW = (
    "| `self-test-row-with-collateral-pairs` | known-red "
    r"| `peer [0-9]+ trimmed below VersionVector\(.*\), which peer [0-9]+ at VersionVector\(.*\) lacks` "
    r"| `^crates/holon-loro/tests/compacted_peer_receives_concurrent_edits\.rs:789:5$` | self-test | self-test | #0 | #0 "
    r"| —; collateral `^called .Result::unwrap\(\). on an .Err. value: \(\)$` at `/crates/loro-internal/src/oplog/pending_changes\.rs:338:62$`"
    r"; collateral `^poisoned LoroMutex$` at `/crates/loro-internal/src/sync\.rs:34:31$` |" "\n")


def classifier_with_collateral_row(classifier, tree):
    """`classifier` in the new folder `tree`, whose registry also holds COLLATERAL_ROW, which no real row stands for."""
    repo = classifier.resolve().parent.parent
    registry = (repo / "docs/Testing/KeystoneKnownReds.md").read_text()
    assert REGISTRY_HEADER in registry
    (tree / "docs/Testing").mkdir(parents=True)
    (tree / "scripts").symlink_to(repo / "scripts")
    (tree / "docs/Testing/known-red-evidence").symlink_to(repo / "docs/Testing/known-red-evidence")
    (tree / "docs/Testing/KeystoneKnownReds.md").write_text(registry.replace(REGISTRY_HEADER, REGISTRY_HEADER + COLLATERAL_ROW, 1))
    return tree / "scripts" / classifier.name


def main(argv):
    if len(argv) == 4 and argv[1] == "classifier-with-collateral-row":
        print(classifier_with_collateral_row(Path(argv[2]), Path(argv[3])))
        return
    assert len(argv) == 3 and argv[1] == "write-examples", "usage: known_reds_logs.py write-examples <dir> | classifier-with-collateral-row <classifier> <new dir>"
    out = Path(argv[2])
    for name, text, want_exit, line in examples():
        (out / f"{name}.log").write_text(text)
        print(f"{name}\t{want_exit}\t{line}")


if __name__ == "__main__":
    main(sys.argv)
