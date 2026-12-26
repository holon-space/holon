#!/usr/bin/env python3
"""Property check for scripts/lane-nextest.py: a real nextest run over a generated fixture crate.

Run: `python3 scripts/test-lane-nextest.py [cases]`. Builds a one-crate workspace in a temp dir (cargo), then exits
non-zero on the first violation.
The crate's tests t00..t07 run one at a time in name order; the env var PLAN gives each test's outcome:
`P` passes, `K` panics with the wording of a known-red row of docs/Testing/KeystoneKnownReds.md, `U` panics with a
wording no row lists, `C` prints the captured block and then fails like `K`, `D` prints it and passes.
Generators: the plan (each test P, K, U, C or D), the run filter (a random subset of the tests excluded by `-E`), the
captured block (1-3 lines of the pool of lines that imitate nextest's own, each indented 0-14 columns) and whether
passing tests' output reaches the stream (`--success-output immediate`). The pool is built from the runner's own
pattern data (scripts/nextest_fixture.py): every passing label, the closing summary, both cancel spellings and a red
label; a check asserts each of its lines matches its runner pattern at nextest's column.
A red or end-of-run line that sits at the column nextest's own line of that label has (after nextest's own 4-column
indent of captured output) is excluded by construction: the runner reads it as nextest's and this test does not claim
otherwise. A passing line is drawn there too when only passing tests print the block: read as nextest's own, it is
still no red (inside a red test's output the classifier would take it as nextest's own, so no red test prints it).
Everything a test prints must change neither the red list nor where the run ends.
The nextest calls of each case see NEXTEST_NO_TESTS=pass, so a run that selects no test fails only through `--no-tests=fail`.
Properties, per case: the run completes every filtered test with its planned outcome, exits non-zero iff a `U` ran
and names a novel signature iff it did, its red list names exactly its red tests, and the rerun from that list runs
exactly the listed tests with the same filter.
Fixed plans run first through the same properties: the orders of red kinds a run can end in (a novel red last, a
novel red before a known one, no red) and earlier finds. Before them, nextest's own status lines as a loaded host
labels them (a bare `LEAK` pass, a `FAIL + LEAK` red) run through the outcome reader.
A run that reads a red prints the classifier's verdict file whole, as one block, so a step log holds it; a run with
no red writes no verdict file and prints no verdict line.
A `nextest:` step line of scripts/flow-checks/run-step.sh runs through scripts/lane-nextest.py, and runs on past a
novel red whose later tests take seconds each. Its step log holds the verdict block below `TREE:`, and the classifier
judges that step log as it judges the run's own stream log, for a novel red and for known reds only.
Live stream, first: a fake nextest (`fake_cargo` of scripts/nextest_fixture.py) prints drawn lines whose output up to
a drawn line k is under, or over, the 8 KB buffer, then blocks on a fifo this test holds. While it blocks, the run's
stdout and stream.log hold lines 1..k byte-equal; after the release both hold every line, byte-equal and in order.
Release and end of the run share one limit; planted fakes that never get there are red at the step they stop.
"""
import contextlib
import errno
import os
import random
import re
import select
import signal
import string
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from nextest_fixture import (CAPTURE_INDENT, N, POOL, REPO, TESTS, UNLISTED, captured_line, drawable, fake_cargo,
                             fixture, known_red_wording, load_runner, ran_tests)

SCRIPT = REPO / "scripts" / "lane-nextest.py"
LOADED_HOST_LINES = [("        LEAK [   0.216s] (3/8) fixture::main t02", [("t02", "PASS")]),
                     (" FAIL + LEAK [   0.216s] (3/8) fixture::main t02", [("t02", "FAIL")])]
CLASSIFIER = REPO / "scripts" / "keystone-known-reds.sh"
PLAIN = [("PPPUPPPP", set()), ("PKPPPKPP", set()), ("PPPPPPPP", set()), ("UPPPPPPP", {"t00"}),
         ("KPKPUPPP", {"t02"}), ("PKKPKUPP", {"t01", "t02"}), ("KKKPPPPP", set()),
         ("PKUUPUPU", {"t07"}), ("PKPKPPPU", set()), ("PPPPPPPU", set()), ("PPUPKPPP", set()),
         ("PPPPPPPP", set(TESTS))]
ALL_POOL = range(len(POOL))
CAPTURE_COLUMNS = [0, 1, 4, 5, 8, 12]
CAPTURE_PLANS = ["PCPUPPPP", "PCUPCPCP", "PDPUPDPP"]
# Blocks of captured lines: a `    Summary` closing line, then every pool line at each static column.
CARD_BLOCK = ["    Summary [ 0.1s] 1 test run: 1 passed"]


def static_block(plan, k):
    return [captured_line(p, k) for p in ALL_POOL if drawable(p, k, "C" in plan)]


# Single captured lines, as the test prints them: both cancel spellings and a label too long to forge, then a passing
# label at the column where it forges nextest's own (4 + 4 + len("PASS") == 12), which only a passing test prints.
ARM_LINES = ["Canceling due to test failure", "Cancelling due to test failure",
             "  TIMEOUT-PASS [ 0.001s] (1/1) other::bin ghost"]
FORGED_PASS = "    PASS [ 0.001s] (1/1) other::bin ghost"
# Case: (plan, excluded tests, captured block, passing tests' output on the stream).
EXAMPLES = [(plan, excluded, [], False) for plan, excluded in PLAIN]
EXAMPLES += [("PCPUPPPP", set(), CARD_BLOCK, False), ("PDPUPPPP", set(), CARD_BLOCK, True),
             ("PDPUPPPP", set(), CARD_BLOCK, False)]
EXAMPLES += [(plan, set(), static_block(plan, k), True) for k in CAPTURE_COLUMNS for plan in CAPTURE_PLANS]
EXAMPLES += [("CCCCCCCC", {"t00", "t07"}, static_block("C", 0), False)]
EXAMPLES += [("PCPUPPPP", set(), [line], False) for line in ARM_LINES]
EXAMPLES += [("PDPUPPPP", set(), [line], True) for line in ARM_LINES + [FORGED_PASS]]
NO_TESTS = "--no-tests=fail"
SUMMARY = re.compile(r"^ {5}Summary \[.*\] (\d+) tests? run: ")


def nextest(root, out, mode, plan, excluded, block=(), immediate=False):
    expr = " | ".join(f"test(={t})" for t in sorted(excluded))
    args = ["--test-threads", "1", NO_TESTS, "-E", f"not ({expr})" if expr else "all()"]
    if immediate:
        args += ["--success-output", "immediate"]
    env = {**os.environ, "PLAN": plan, "CAPTURE": "\n".join(block), "LANE_NEXTEST_DIR": str(out),
           "NEXTEST_NO_TESTS": "pass"}
    r = subprocess.run([sys.executable, str(SCRIPT), mode, *args], cwd=root, env=env, capture_output=True, text=True)
    return r, ran_tests(r.stdout)


def block_at(lines, block):
    """The index where `block` starts as a contiguous run of `lines`, else None."""
    return next((i for i in range(len(lines) - len(block) + 1) if lines[i:i + len(block)] == block), None)


def check_verdict_printed(out, stdout, reds, log):
    verdict = out / "verdict.log"
    if reds:
        block = verdict.read_text().splitlines()
        assert block and block_at(stdout.splitlines(), block) is not None, \
            f"{log}\nthe verdict file is not one block of stdout:\n{verdict.read_text()}"
    else:
        assert not verdict.exists(), f"{log}\na run with no red wrote {verdict}"
        printed = [l for l in stdout.splitlines() if l.startswith("[known-reds]")]
        assert all(l.startswith("[known-reds] STALE: ") for l in printed), f"{log}\nverdict lines of a green run {printed}"


def judged(log):
    """(exit, verdict word) of the classifier on `log`: the word of its last line."""
    r = subprocess.run([str(CLASSIFIER), str(log)], capture_output=True, text=True)
    return r.returncode, r.stdout.splitlines()[-1].removeprefix("[known-reds] ").split(":")[0]


def check(root, out, case, show):
    plan, excluded, block, immediate = case
    label = f"plan={plan} excluded={sorted(excluded)} block={block} immediate={immediate}"
    selected = [i for i, t in enumerate(TESTS) if t not in excluded]
    novel = any(plan[i] == "U" for i in selected)
    failed = novel or not selected
    r, done = nextest(root, out, "run", plan, excluded, block, immediate)
    log = f"{label}\n{r.stdout}\n{r.stderr}"
    if show:
        print(f"run {label}\n{r.stdout}{(out / 'reds.txt').read_text()}")
    printed = any(plan[i] == "C" or (plan[i] == "D" and immediate) for i in selected)
    stream = r.stdout.splitlines()
    assert not printed or all(" " * CAPTURE_INDENT + line in stream for line in block), \
        f"{log}\nthe captured block is not on the stream {CAPTURE_INDENT} columns further right"
    want = [(TESTS[i], "PASS" if plan[i] in "PD" else "FAIL") for i in selected]
    assert done == want, f"{log}\nran {done}, want {want}"
    assert (r.returncode != 0) == failed, f"{log}\nexit {r.returncode}"
    assert selected or r.returncode == 4, f"{log}\nexit {r.returncode} for a run that selects no test, not 4"
    named = [l for l in r.stdout.splitlines() if l.startswith("[lane-nextest] novel: ")]
    assert bool(named) == novel and all(UNLISTED in l for l in named), f"{log}\nnovel lines {named}"
    reds = [TESTS[i] for i in selected if plan[i] in "KUC"]
    listed = [l.split(" ") for l in (out / "reds.txt").read_text().splitlines()]
    assert ["other::bin", "ghost"] not in listed, f"{log}\nred list {listed} holds a test that never ran"
    assert listed == [["fixture::main", t] for t in reds], f"{log}\nred list {listed}, want {reds}"
    check_verdict_printed(out, r.stdout, reds, log)
    if not reds:
        rr = subprocess.run([sys.executable, str(SCRIPT), "rerun", NO_TESTS], cwd=root, capture_output=True, text=True,
                            env={**os.environ, "LANE_NEXTEST_DIR": str(out)})
        assert rr.returncode != 0 and "no red tests" in rr.stderr, f"{log}\nrerun of an empty list: {rr}"
        return
    r, ran = nextest(root, out, "rerun", plan, excluded, block, immediate)
    if show:
        print(f"rerun {label}\n{r.stdout}")
    summary = [m.group(1) for m in map(SUMMARY.match, r.stdout.splitlines()) if m]
    assert sorted(t for t, _ in ran) == sorted(reds), f"{log}\nrerun ran {ran}, want {reds}\n{r.stdout}\n{r.stderr}"
    assert summary == [str(len(reds))], f"{log}\nrerun summary {summary}\n{r.stdout}"


def draw_block(rng, plan):
    """1-3 captured lines of the pool, each at a column where `drawable` allows it for `plan`."""
    block, size = [], rng.randint(1, 3)
    while len(block) < size:
        p, k = rng.choice(ALL_POOL), rng.randrange(15)
        if drawable(p, k, "C" in plan):
            block.append(captured_line(p, k))
    return block


def draw_excluded(rng):
    """A run filter: a random subset of the tests excluded, the whole set included."""
    return set(rng.sample(TESTS, rng.choice([0, 0, 1, 2, N])))


def draw_killed_plan(rng):
    """A run whose nextest dies at test `i` (`X`, a SIGKILL of nextest) after passes and known reds only."""
    i = rng.randrange(1, N)
    return "".join(rng.choice("PK") for _ in range(i)) + "X" + "P" * (N - i - 1)


def draw_cancelled_plan(rng):
    """A run that nextest cancels at test `i` (`S`, a SIGINT to nextest that the test itself survives and passes)."""
    i = rng.randrange(0, N - 1)
    return "".join(rng.choice("PK") for _ in range(i)) + "S" + "P" * (N - i - 1)


PASSING_LABELS = ["START", "SLOW", "TRMNTG", "TERMINATING", "PASS", "LEAK", "TMPASS", "TIMEOUT-PASS", "SLOW + LEAK",
                  "SLOW+TMPASS", "SKIP", "FLAKY 2/3", "TRY 2 PASS", "SETUP", "SETUP SLOW", "SETUP PASS"]
RED_LABELS = ["FAIL", "TIMEOUT", "SIGSEGV", "ABORT", "EXECFAIL", "LEAK-FAIL", "FAIL + LEAK", "TRY 2 FAIL",
              "TRY 1 TIMEOUT", "SETUP FAIL", "LONG-FAIL-LABEL"]


def check_labels(rng):
    """A status line is read at nextest's column only, for every label, short or longer than the 12 columns."""
    runner = load_runner()
    for label in PASSING_LABELS + RED_LABELS:
        want = ("other::bin", "t00") if label in RED_LABELS else None
        right = 0 if len(label) >= 12 else 12 - len(label)
        for indent in sorted({right, *(rng.randrange(0, 20) for _ in range(6)), 0, 1, 4, 5, 8, 12}):
            line = f"{' ' * indent}{label} [   0.004s] (2/5) other::bin t00"
            got = runner.red_of(line)
            assert got == (want if indent == right else None), f"{line!r}: red_of {got}, want {want} at column {right}"


def check_pool_covers_runner():
    """Every passing label, end-of-run word and the red label of the runner has a pool line its pattern matches at
    nextest's own column."""
    runner = load_runner()
    by_label = {label: line for label, line, _ in POOL}
    for label in [*runner.PASSING_LABELS, runner.RETRY_PREFIX + "PASS"]:
        line = " " * max(12 - len(label), 0) + by_label[label]
        m = runner.STATUS.match(line)
        assert m and runner.at_column(m.group(1), m.group(2)) and runner.NOT_RED.match(m.group(2)), \
            f"{line!r}: no passing status line at nextest's column"
    for word, column in [runner.SUMMARY_WORD, *runner.CANCEL_WORDS]:
        line = " " * column + by_label[word]
        assert runner.END_OF_RUN.match(line), f"{line!r}: END_OF_RUN"
        assert bool(runner.CANCELLED.match(line)) == (word != runner.SUMMARY_WORD[0]), f"{line!r}: CANCELLED"
    line = " " * 8 + by_label["FAIL"]
    assert runner.red_of(line) == ("other::bin", "ghost"), f"{line!r}: red_of"


def check_end_of_run(rng):
    """The closing summary and the cancel line count at nextest's column only."""
    runner = load_runner()
    for word, indent in [("Summary", 5), ("Cancelling", 2), ("Canceling", 3)]:
        for k in sorted({indent, *(rng.randrange(0, 16) for _ in range(6)), 0, 1, 4, 5, 8, 12}):
            line = f"{' ' * k}{word} due to test failure"
            assert bool(runner.END_OF_RUN.match(line)) == (k == indent), f"{line!r}: END_OF_RUN"
            assert bool(runner.CANCELLED.match(line)) == (k == indent and word != "Summary"), f"{line!r}: CANCELLED"


def check_killed(root, out, plan):
    r, _ = nextest(root, out, "run", plan, set())
    assert r.returncode != 0, f"plan={plan}\n{r.stdout}\n{r.stderr}\nexit {r.returncode} for a run whose nextest died"


# Python's stdout and file buffers hold this many bytes before they write on their own.
BUFFER = 8192
# A hang guard only: the run reaches the block in seconds, so a live line never waits this long.
LIVE_DEADLINE = 120
# Live-stream cases: (nextest's lines, the line after which it blocks).
LIVE_EXAMPLES = [(["first line"], 1), (["a", "", "c d"], 2), ([f"line {i}" for i in range(5)], 5)]
OPEN, WRITE, END = "a reader opens the fifo", "the fifo takes the byte", "the run ends"
# Fakes that stand still: (name, code before the first line, code in place of the read, the step the test names).
PLANTED = [("never opens the fifo", "", "time.sleep(600)", OPEN),
           ("opens the fifo and never reads on",
            'fd = os.open(os.path.join(d, "release"), os.O_RDONLY | os.O_NONBLOCK)', "time.sleep(600)", END),
           ("ends early", "", "sys.exit(0)", OPEN)]
PLANTED_LIMIT = 0.5


def read_until(fd, size, deadline):
    """The bytes read from `fd` until `size` arrived, EOF, or `deadline` passed."""
    got = b""
    while len(got) < size and (wait := deadline - time.monotonic()) > 0:
        if not select.select([fd], [], [], wait)[0]:
            break
        chunk = os.read(fd, size - len(got))
        if not chunk:
            break
        got += chunk
    return got


def open_writer(fifo, deadline):
    """A write end of `fifo`, once a reader has opened it; TimeoutError when none has at `deadline`."""
    while True:
        try:
            return os.open(fifo, os.O_WRONLY | os.O_NONBLOCK)
        except OSError as e:
            if e.errno != errno.ENXIO:
                raise
        if time.monotonic() >= deadline:
            raise TimeoutError(f"no reader of {fifo}")
        time.sleep(0.005)


def end_group(proc):
    """Ends the process group that `proc` leads. `proc` is not reaped yet, so its id still names that group."""
    # A group of ended processes only: macOS answers EPERM.
    with contextlib.suppress(ProcessLookupError, PermissionError):
        os.killpg(proc.pid, signal.SIGKILL)
    proc.wait(LIVE_DEADLINE)


def release_and_finish(proc, fifo, limit, label):
    """Writes the byte that releases the fake nextest; the rest of the run's stdout and its stderr."""
    deadline = time.monotonic() + limit
    step, fd = OPEN, None
    try:
        fd = open_writer(fifo, deadline)
        step = WRITE
        os.write(fd, b"x")
        step = END
        # The write end stays open until here: macOS can lose the wake-up of a reader when it closes at once.
        return proc.communicate(timeout=max(0, deadline - time.monotonic()))
    except (TimeoutError, BrokenPipeError, subprocess.TimeoutExpired) as e:
        raise AssertionError(f"{label}\nlimit {limit} s, stood at the step: {step}") from e
    finally:
        if fd is not None:
            os.close(fd)


def check_live_stream(lines, k, limit=LIVE_DEADLINE, **planted):
    """While nextest blocks after line k, the run's stdout and stream.log hold lines 1..k byte-equal; at the end both
    hold every line byte-equal and in order."""
    before = "".join(f"{l}\n" for l in lines[:k]).encode()
    after = "".join(f"{l}\n" for l in lines[k:]).encode()
    label = f"live stream: {len(lines)} lines ({len(before)} bytes before the block at line {k})"
    with tempfile.TemporaryDirectory() as tmp:
        d = Path(tmp)
        out = d / "out"
        env = {**os.environ, "PATH": f"{fake_cargo(d, before, after, **planted)}:{os.environ['PATH']}", "FAKE_DIR": str(d),
               "LANE_NEXTEST_DIR": str(out), "HOLON_CARGO_RECORD": str(d / "calls.jsonl"),
               "CARGO_TARGET_DIR": str(d / "target")}
        proc = subprocess.Popen([sys.executable, str(SCRIPT), "run", NO_TESTS], cwd=d, env=env, stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE, start_new_session=True)
        try:
            at_block = read_until(proc.stdout.fileno(), len(before), time.monotonic() + LIVE_DEADLINE)
            log_at_block = (out / "stream.log").read_bytes()
            rest, err = release_and_finish(proc, d / "release", limit, label)
        finally:
            if proc.returncode is None:
                end_group(proc)
        log = (out / "stream.log").read_bytes()
    stdout = at_block + rest
    assert at_block == before, f"{label}\nstdout while nextest blocks: {len(at_block)} of {len(before)} bytes\n{err}"
    assert log_at_block == before, f"{label}\nstream.log while nextest blocks: {len(log_at_block)} of {len(before)} bytes"
    assert proc.returncode == 0, f"{label}\nexit {proc.returncode}\n{stdout}\n{err}"
    assert stdout.startswith(before + after), f"{label}\nstdout does not start with nextest's bytes\n{stdout}"
    assert log == before + after, f"{label}\nstream.log is not nextest's bytes"


def check_planted(name, first, block, step):
    try:
        check_live_stream(["first line", "last line"], 1, PLANTED_LIMIT, first=first, block=block)
    except AssertionError as e:
        assert str(e).endswith(f"stood at the step: {step}"), f"planted {name!r}: want the step {step!r}, got\n{e}"
    else:
        raise AssertionError(f"planted {name!r}: green")


def draw_live(rng, over):
    """Lines of printable ASCII and a block line whose output up to it is under, or `over`, the buffer size."""
    chars = string.ascii_letters + string.digits + string.punctuation + " "
    n, width, low = (rng.randint(40, 80), (300, 700), 30) if over else (rng.randint(1, 30), (0, 120), 1)
    lines = ["".join(rng.choice(chars) for _ in range(rng.randint(*width))) for _ in range(n)]
    k = rng.randint(low, n)
    assert (sum(len(l) + 1 for l in lines[:k]) > BUFFER) == over, (over, lines[:k])
    return lines, k


def main():
    cases = int(sys.argv[1]) if len(sys.argv) > 1 else 24
    seed = int(os.environ.get("SEED", random.randrange(1 << 30)))
    print(f"seed {seed}", flush=True)
    rng = random.Random(seed)
    for line, want in LOADED_HOST_LINES:
        assert ran_tests(line) == want, f"{line!r}: ran_tests {ran_tests(line)}, want {want}"
    live = [draw_live(rng, over) for over in (False, True) for _ in range(max(cases // 4, 2))]
    for lines, k in LIVE_EXAMPLES + live:
        check_live_stream(lines, k)
        print(f"ok live stream: {len(lines)} lines, block at {k}", flush=True)
    for planted in PLANTED:
        check_planted(*planted)
        print(f"ok planted, red as it must be: {planted[0]}", flush=True)
    plans =["".join(rng.choice("PPKUCD") for _ in TESTS) for _ in range(cases)]
    generated = [(plan, draw_excluded(rng), draw_block(rng, plan), rng.random() < 0.5) for plan in plans]
    with tempfile.TemporaryDirectory() as tmp:
        root, out = Path(tmp) / "fixture", Path(tmp) / "out"
        root.mkdir()
        fixture(root, known_red_wording())
        subprocess.run(["cargo", "build", "--tests", "--quiet"], cwd=root, check=True)
        for plan, exit_line in [("PPPUPPPP", "exit: 1"), ("KPKPPPPP", "exit: 0")]:
            step = subprocess.run([str(REPO / "scripts/flow-checks/run-step.sh"), "nextest: --test-threads 1 --no-tests=fail -E 'all()'"],
                                  cwd=root, capture_output=True, text=True,
                                  env={**os.environ, "BASE": "0" * 40, "PLAN": plan, "SLEEP_AFTER_U": "3",
                                       "LANE_NEXTEST_DIR": str(out)})
            print(step.stdout)
            ran = ran_tests(step.stdout)
            reds = [t for t, p in zip(TESTS, plan) if p != "P"]
            assert ran[:N] == [(t, "FAIL" if t in reds else "PASS") for t in TESTS], step
            assert (out / "reds.txt").read_text() == "".join(f"fixture::main {t}\n" for t in reds), step
            lines = step.stdout.splitlines()
            assert lines[-1] == exit_line, step
            at = block_at(lines, (out / "verdict.log").read_text().splitlines())
            tree = next(i for i, l in enumerate(lines) if l.startswith("TREE: "))
            assert at is not None and tree < at, f"{step}\nthe verdict block is not in the step log below TREE:"
            step_log = Path(tmp) / "step.log"
            step_log.write_text(step.stdout)
            assert judged(step_log) == judged(out / "stream.log"), \
                f"{step}\nthe classifier judges the step log {judged(step_log)}, the stream log {judged(out / 'stream.log')}"
        for args in [[], ["-E", "all()"], [NO_TESTS, NO_TESTS], ["--no-tests=pass"], ["--no-tests", "fail"]]:
            for mode in ("run", "rerun"):
                r = subprocess.run([sys.executable, str(SCRIPT), mode, *args], cwd=root, capture_output=True, text=True)
                assert r.returncode == 1 and "--no-tests=fail exactly once" in r.stderr, f"{mode} {args}: {r}"
        for k, case in enumerate(EXAMPLES + generated):
            check(root, out, case, k < len(EXAMPLES))
            print(f"ok {case}", flush=True)
        for plan in ["KXPPPPPP"] + [draw_killed_plan(rng) for _ in range(max(cases // 4, 2))]:
            check_killed(root, out, plan)
            print(f"ok killed plan={plan}", flush=True)
        for plan in ["KSPPPPPP"] + [draw_cancelled_plan(rng) for _ in range(max(cases // 4, 2))]:
            check_killed(root, out, plan)
            print(f"ok cancelled plan={plan}", flush=True)
    check_labels(rng)
    check_end_of_run(rng)
    check_pool_covers_runner()
    print("ok")


if __name__ == "__main__":
    main()
