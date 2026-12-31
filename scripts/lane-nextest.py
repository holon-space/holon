#!/usr/bin/env python3
"""A lane's nextest run that runs to its end and judges its reds against the known-reds list, and the rerun of its reds.

    scripts/lane-nextest.py run <nextest args>      `cargo nextest run --no-fail-fast <args>`, then the reds of the
                                                    whole run judged by scripts/keystone-known-reds.sh
    scripts/lane-nextest.py rerun <nextest args>    the same args, `-E` narrowed to the tests of the red list

Both runs pass the nextest output through to stdout. A line counts as nextest's own (a status line, the closing
summary, a cancel line) only at the column nextest prints it; a test's captured output, which nextest indents,
cannot add a red or end the run. `run` writes the red list to $LANE_NEXTEST_DIR/reds.txt
(default target/lane-nextest/), one `<binary id> <test name>` line per red test, known reds included, and prints
its path. It exits 0 when nextest passed or every red is on the known-reds list, else 1 with one `[lane-nextest]
novel:` line per novel signature of the classifier's verdict. A nextest failure that is not only its reds (no test
selected, a build error, a killed or cancelled nextest) exits with nextest's code. A classifier error is an error of
`run` too. `run` prints the classifier's `--stale` reports of the whole run and, when it judges reds, the classifier's
verdict verbatim (it is also in $LANE_NEXTEST_DIR/verdict.log). `rerun` refuses an empty or missing red
list. Both refuse args that do not pass `--no-tests=fail` exactly once, as the printed `nextest:` line does: it beats
a NEXTEST_NO_TESTS=pass in the environment.
"""
import os
import re
import subprocess
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
CLASSIFIER = REPO / "scripts" / "keystone-known-reds.sh"
# `cargo` under the shape env of scripts/cargo-shape-env.sh, so a run and its rerun build one shape.
CARGO = ["bash", "-c", 'source "$0" lane && exec cargo "$@"', str(REPO / "scripts" / "cargo-shape-env.sh")]
# nextest right-aligns its status label in 12 columns: `        FAIL [   0.004s] (2/5) crate::bin some::test`.
# A line whose label sits elsewhere is output a test printed (nextest indents that by 4 columns), see `at_column`.
STATUS = re.compile(r"^( *)([A-Z][A-Z0-9 +/-]*?) \[[^]]*\] (?:\[[0-9]+/[0-9]+\] )?(?:\([^)]*\) )?(\S+) (\S+)$")
# nextest's labels of a test that is not red. A number in a label stands for any number: `FLAKY 2/3` is `FLAKY n/m`.
PASSING_LABELS = ["START", "SLOW", "TRMNTG", "TERMINATING", "PASS", "LEAK", "TMPASS", "TIMEOUT-PASS", "SLOW + LEAK",
                  "SLOW+TMPASS", "SKIP", "FLAKY 2/3", "SETUP", "SETUP SLOW", "SETUP PASS", "SETUP LEAK", "SETUP TMPASS"]
# The prefix of a retried test's label, before any label.
RETRY_PREFIX = "TRY 2 "
# The words of nextest's own lines that end the run, each with the column nextest prints it at.
SUMMARY_WORD = ("Summary", 5)
CANCEL_WORDS = [("Cancelling", 2), ("Canceling", 3)]


def label_pattern(label):
    return re.sub(r"[0-9]+", "[0-9]+", re.escape(label))


def at_column_start(words):
    return re.compile("^(?:" + "|".join(f" {{{column}}}{re.escape(word)}" for word, column in words) + ") ")


NOT_RED = re.compile(f"^(?:{label_pattern(RETRY_PREFIX)})?(?:{'|'.join(map(label_pattern, PASSING_LABELS))})$")
END_OF_RUN = at_column_start([SUMMARY_WORD, *CANCEL_WORDS])
CANCELLED = at_column_start(CANCEL_WORDS)
# The classifier's line of a signature that no known-reds row covers: the run's first signature, or a later one.
NOVEL = re.compile(r"^(?:PRIMARY: |  )(\[(?:novel|cross-family:|known-text-other-test:).*)")
# nextest's exit code when some tests failed; a cancelled run exits with it too, so `run` also reads the cancel line.
TEST_RUN_FAILED = 100


def out_dir():
    return Path(os.environ.get("LANE_NEXTEST_DIR", "target/lane-nextest"))


def at_column(indent, label):
    """Whether `label` after `indent` spaces is where nextest puts it: its right edge at column 12 (longer labels at 0)."""
    return len(indent) == max(12 - len(label), 0)


def red_of(line):
    """`(binary id, test name)` when `line` is a nextest status line of a red test, else None."""
    m = STATUS.match(line)
    if m is None or not at_column(m.group(1), m.group(2)) or NOT_RED.match(m.group(2)):
        return None
    return m.group(3), m.group(4)


def run(args):
    d = out_dir()
    d.mkdir(parents=True, exist_ok=True)
    reds_file, stream_log, verdict_log = d / "reds.txt", d / "stream.log", d / "verdict.log"
    reds_file.unlink(missing_ok=True)
    verdict_log.unlink(missing_ok=True)
    proc = subprocess.Popen([*CARGO, "nextest", "run", "--no-fail-fast", *args], stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT, text=True, bufsize=1)
    reds, summary, cancelled = [], False, False
    with open(stream_log, "w") as log:
        # Each line reaches stream.log, then stdout, before the next read: a quiet job log means a quiet nextest.
        for line in proc.stdout:
            log.write(line)
            log.flush()
            sys.stdout.write(line)
            sys.stdout.flush()
            text = line.rstrip("\n")
            summary = summary or bool(END_OF_RUN.match(text))
            cancelled = cancelled or bool(CANCELLED.match(text))
            red = None if summary else red_of(text)
            if red:
                reds.append(red)
    rc = proc.wait()
    reds = list(dict.fromkeys(reds))
    reds_file.write_text("".join(f"{b} {t}\n" for b, t in reds))
    print(f"[lane-nextest] red list: {reds_file} ({len(reds)} tests)", flush=True)
    sys.stdout.write(subprocess.run([str(CLASSIFIER), "--stale", str(stream_log)], stdout=subprocess.PIPE, text=True,
                                    check=True).stdout)
    if rc == 0 or not reds:
        return rc
    with open(verdict_log, "w") as f:
        verdict = subprocess.run([str(CLASSIFIER), str(stream_log)], stdout=f, stderr=subprocess.STDOUT).returncode
    sys.stdout.write(verdict_log.read_text())
    if verdict not in (0, 1):
        raise SystemExit(f"run: {CLASSIFIER.name} exited {verdict}, the reds are not judged ({verdict_log})")
    if verdict == 1:
        for line in verdict_log.read_text().splitlines():
            if m := NOVEL.match(line):
                print(f"[lane-nextest] novel: {m.group(1)}")
        print(f"[lane-nextest] a red outside the known-reds list: {verdict_log}", flush=True)
    if rc != TEST_RUN_FAILED or cancelled:
        print(f"[lane-nextest] nextest exited {rc}, not only through its reds: {stream_log}", flush=True)
        return rc
    return verdict


def rerun(args):
    reds_file = out_dir() / "reds.txt"
    reds = [l.split(" ") for l in reds_file.read_text().splitlines()] if reds_file.exists() else []
    if not reds:
        raise SystemExit(f"rerun: no red tests in {reds_file}; run `scripts/lane-nextest.py run` first")
    only = " | ".join(f"(binary_id({b}) & test(={t}))" for b, t in reds)
    args = list(args)
    if "-E" in args:
        i = args.index("-E") + 1
        args[i] = f"({args[i]}) & ({only})"
    else:
        args += ["-E", only]
    return subprocess.run([*CARGO, "nextest", "run", "--no-fail-fast", *args],
                          stderr=subprocess.STDOUT).returncode


if __name__ == "__main__":
    if len(sys.argv) < 2 or sys.argv[1] not in ("run", "rerun"):
        raise SystemExit(__doc__)
    if [a for a in sys.argv[2:] if a.startswith("--no-tests")] != ["--no-tests=fail"]:
        raise SystemExit(f"lane-nextest: the args {sys.argv[2:]} do not pass --no-tests=fail exactly once")
    sys.exit((run if sys.argv[1] == "run" else rerun)(sys.argv[2:]))
